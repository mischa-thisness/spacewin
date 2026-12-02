//! Zero-polling Win32 file watcher (`FindFirstChangeNotificationW`) for live `config.toml` reload.

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime};

use windows_sys::Win32::Foundation::{HWND, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::config;

pub const WM_CONFIG_CHANGED: u32 = WM_APP + 14;

/// Spawn a lightweight OS-blocked thread watching `config.toml`'s parent directory.
/// Zero CPU when idle: sleeps inside `WaitForSingleObject(..., INFINITE)` until a write occurs,
/// debounces 220 ms for atomic editor saves, skips SpaceWin's own self-writes, and notifies
/// `notify_hwnd` via `WM_CONFIG_CHANGED`.
pub fn spawn_config_watcher(notify_hwnd: HWND, config_file: PathBuf) {
    let hwnd_raw = notify_hwnd as isize;
    let Some(dir) = config_file.parent().map(PathBuf::from) else {
        return;
    };

    let _ = thread::Builder::new()
        .name("spacewin-config-watch".into())
        .spawn(move || {
            let _ = crate::win32::fs_guard::create_dir_all(&dir);
            let dir_w: Vec<u16> = dir
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();

            let handle = unsafe {
                FindFirstChangeNotificationW(
                    dir_w.as_ptr(),
                    0,
                    FILE_NOTIFY_CHANGE_LAST_WRITE
                        | FILE_NOTIFY_CHANGE_FILE_NAME
                        | FILE_NOTIFY_CHANGE_SIZE,
                )
            };
            if handle == INVALID_HANDLE_VALUE || handle.is_null() {
                return;
            }

            let mut last_mtime = file_stamp(&config_file);
            loop {
                let rc = unsafe { WaitForSingleObject(handle, INFINITE) };
                if rc != WAIT_OBJECT_0 {
                    break;
                }
                // Brief coalesce window for multi-step editor writes / rename-replace saves.
                thread::sleep(Duration::from_millis(220));
                let cur_mtime = file_stamp(&config_file);
                if cur_mtime != last_mtime {
                    last_mtime = cur_mtime;
                    if !config::was_recently_self_written(650) {
                        unsafe {
                            let _ = PostMessageW(hwnd_raw as HWND, WM_CONFIG_CHANGED, 0, 0);
                        }
                    }
                }
                if unsafe { FindNextChangeNotification(handle) } == 0 {
                    break;
                }
            }
            unsafe {
                let _ = FindCloseChangeNotification(handle);
            }
        });
}

fn file_stamp(path: &PathBuf) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}
