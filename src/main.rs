use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{
    AsHandle, AsRawHandle, BorrowedHandle, HandleOrInvalid, HandleOrNull, OwnedHandle,
};
use std::{io, path, sync::mpsc, thread, time};
use windows_sys::Win32::Foundation::{
    FALSE, GetLastError, HANDLE, TRUE, WAIT_EVENT, WAIT_FAILED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
    FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_CREATION,
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_ACCESS,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_INFORMATION,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIo, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows_sys::core::BOOL;

#[derive(Debug, PartialEq, Hash, Eq, Clone, Copy)]
enum DirChangeEventKind {
    Added,
    Modified,
    Removed,
    RenamedNewName,
    RenamedOldName,
    Unexpected,
}

#[derive(Debug, PartialEq, Hash, Eq, Clone)]
struct DirChangeEvent {
    filename: Vec<u16>,
    action_kind: DirChangeEventKind,
}

#[allow(dead_code)]
#[derive(Debug)]
enum WatchFileError<T> {
    IO(io::Error),
    Send(mpsc::SendError<T>),
}

impl<T> From<mpsc::SendError<T>> for WatchFileError<T> {
    fn from(value: mpsc::SendError<T>) -> Self {
        Self::Send(value)
    }
}

impl<T> From<io::Error> for WatchFileError<T> {
    fn from(value: io::Error) -> Self {
        Self::IO(value)
    }
}

unsafe fn watch_file(
    dir_path: &path::Path,
    stop_event: BorrowedHandle<'_>,
    sender: mpsc::Sender<Vec<DirChangeEvent>>,
    watch_subtree: bool
) -> Result<(), WatchFileError<Vec<DirChangeEvent>>> {
    let dir_path = dir_path.canonicalize()?;
    if !dir_path.is_dir() {
        return Err(io::Error::new(io::ErrorKind::NotADirectory, "path to non-directory").into());
    }

    let dir_wide = {
        let mut dirname_wide: Vec<u16> = dir_path.as_os_str().encode_wide().collect();
        dirname_wide.push(0);
        dirname_wide
    };

    unsafe {
        let h_dir: HandleOrInvalid = HandleOrInvalid::from_raw_handle(CreateFileW(
            dir_wide.as_ptr().cast(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            core::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            core::ptr::null_mut(),
        ));
        let h_dir: OwnedHandle = h_dir.try_into().map_err(|_| {
            let last_error = GetLastError();
            io::Error::from_raw_os_error(last_error as i32)
        })?;

        let mut buffer: Vec<u64> = vec![0; 0x1000];

        let mut overlapped: OVERLAPPED = core::mem::zeroed();
        let overlapped_event: HandleOrNull = HandleOrNull::from_raw_handle(CreateEventW(
            core::ptr::null(),
            TRUE,
            FALSE,
            core::ptr::null(),
        ));
        let overlapped_event: OwnedHandle = overlapped_event.try_into().map_err(|_| {
            let last_error = GetLastError();
            io::Error::from_raw_os_error(last_error as i32)
        })?;
        overlapped.hEvent = overlapped_event.as_raw_handle();

        loop {
            let reset_event_result: BOOL = ResetEvent(overlapped.hEvent);
            if reset_event_result == 0 {
                let last_error = GetLastError();
                return Err(io::Error::from_raw_os_error(last_error as i32).into());
            }

            let read_directory_changes_result: BOOL = ReadDirectoryChangesW(
                h_dir.as_raw_handle(),
                buffer.as_mut_ptr().cast(),
                buffer.len() as u32,
                if watch_subtree { TRUE } else { FALSE },
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_LAST_ACCESS
                    | FILE_NOTIFY_CHANGE_CREATION,
                core::ptr::null_mut(),
                &mut overlapped,
                None,
            );
            if read_directory_changes_result == 0 {
                let last_error = GetLastError();
                return Err(io::Error::from_raw_os_error(last_error as i32).into());
            }

            let handles: [HANDLE; 2] = [overlapped.hEvent, stop_event.as_raw_handle()];
            let wait_result: WAIT_EVENT =
                WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), FALSE, INFINITE);
            if wait_result == WAIT_FAILED {
                let last_error = GetLastError();
                return Err(io::Error::from_raw_os_error(last_error as i32).into());
            }

            if wait_result == WAIT_OBJECT_0 {
                let mut bytes_returned = 0;

                let overlapped_result = GetOverlappedResult(
                    h_dir.as_raw_handle(),
                    &overlapped,
                    &mut bytes_returned,
                    FALSE,
                );
                if overlapped_result == 0 {
                    let last_error = GetLastError();
                    return Err(io::Error::from_raw_os_error(last_error as i32).into());
                }

                if bytes_returned == 0 {
                    unimplemented!("TODO");
                }

                let mut info: *const FILE_NOTIFY_INFORMATION = buffer.as_ptr().cast();
                let mut info_vec = Vec::new();

                loop {
                    let next_entry_offset = {
                        assert!(info.is_aligned());

                        let info: &FILE_NOTIFY_INFORMATION = &*info;
                        let fname = core::slice::from_raw_parts(
                            info.FileName.as_ptr(),
                            info.FileNameLength as usize / core::mem::size_of::<u16>(),
                        );

                        let kind = match info.Action {
                            FILE_ACTION_ADDED => DirChangeEventKind::Added,
                            FILE_ACTION_REMOVED => DirChangeEventKind::Removed,
                            FILE_ACTION_MODIFIED => DirChangeEventKind::Modified,
                            FILE_ACTION_RENAMED_NEW_NAME => DirChangeEventKind::RenamedNewName,
                            FILE_ACTION_RENAMED_OLD_NAME => DirChangeEventKind::RenamedOldName,
                            _ => DirChangeEventKind::Unexpected,
                        };

                        info_vec.push(DirChangeEvent {
                            filename: fname.to_vec(),
                            action_kind: kind,
                        });

                        info.NextEntryOffset
                    };

                    if next_entry_offset == 0 {
                        break;
                    }

                    let info_as_bytes: *const u8 = info.cast();
                    info = info_as_bytes.add(next_entry_offset as usize).cast();
                }
                sender.send(info_vec)?;
            } else {
                break;
            }
        }

        if CancelIo(h_dir.as_raw_handle()) == 0 {
            let last_error = GetLastError();
            return Err(io::Error::from_raw_os_error(last_error as i32).into());
        }
    }

    Ok(())
}

fn main() {
    // 監視対象ディレクトリー
    let path = path::Path::new(".");

    // 更新情報連絡チャンネル
    let (sender, receiver) = mpsc::channel();

    unsafe {
        // ディレクトリー監視ループ停止イベント
        let stop_event: HandleOrNull = HandleOrNull::from_raw_handle(CreateEventW(
            core::ptr::null(),
            TRUE,
            FALSE,
            core::ptr::null(),
        ));
        let stop_event: OwnedHandle = stop_event.try_into().unwrap();

        thread::scope(|s| {
            // 別のスレッドでディレクトリー監視ループを開始
            let t = {
                let stop_event: BorrowedHandle = stop_event.as_handle();
                s.spawn(move || watch_file(path, stop_event, sender, false))
            };

            let start_time = time::Instant::now();

            // 20秒経つまで繰り返す
            while start_time.elapsed().as_millis() < 20000 {
                // ディレクトリー監視スレッドが死んでいる場合はループ終了
                if t.is_finished() {
                    break;
                }

                // ファイル更新情報を受け取る
                match receiver.try_recv() {
                    Ok(data_vec) => {
                        for data in data_vec {
                            match String::from_utf16(&data.filename) {
                                Ok(filename) => println!("{}: {:?}", filename, data.action_kind),
                                Err(_) => println!("{:?}: {:?}", &data.filename, data.action_kind),
                            }
                        }
                    }
                    Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => (),
                }
            }

            // ディレクトリー監視ループ終了イベントを発火
            SetEvent(stop_event.as_raw_handle());

            // ディレクトリー監視スレッドが終わるまで待機
            println!("{:?}", t.join().unwrap());
        });
    }
}
