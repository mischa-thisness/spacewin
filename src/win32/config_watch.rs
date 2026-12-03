//! Zero-polling Win32 file watcher (`FindFirstChangeNotificationW`) for live `config.toml` reload.

use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::config;
use crate::sw_log;

pub const WM_CONFIG_CHANGED: u32 = WM_APP + 14;

/// Spawn a lightweight OS-blocked thread watching `config.toml`'s parent directory.
/// Zero CPU when idle: sleeps inside `WaitForSingleObject(..., INFINITE)` until a write occurs,
/// debounces 220 ms for atomic editor saves, skips SpaceWin's own self-writes (matched by file
/// stamp, see `config::is_own_write`), and notifies `notify_hwnd` via `WM_CONFIG_CHANGED`.
/// Every way the watcher can stop is logged, since auto-reload then silently ends.
pub fn spawn_config_watcher(notify_hwnd: HWND, config_file: PathBuf) {
    let hwnd_raw = notify_hwnd as isize;
    let config_file = std::path::absolute(&config_file).unwrap_or(config_file);
    let Some(dir) = config_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(PathBuf::from)
    else {
        sw_log!(
            "config watcher not started: {} has no parent folder; auto-reload is off",
            config::display_path(&config_file)
        );
        return;
    };

    let spawned = thread::Builder::new()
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
                sw_log!(
                    "config watcher not started: cannot watch {} ({}); auto-reload is off",
                    config::display_path(&dir),
                    std::io::Error::last_os_error()
                );
                return;
            }

            let mut last_stamp = config::file_stamp(&config_file);
            loop {
                let rc = unsafe { WaitForSingleObject(handle, INFINITE) };
                if rc != WAIT_OBJECT_0 {
                    sw_log!(
                        "config watcher stopped: wait failed (rc {rc}, {}); auto-reload is off",
                        std::io::Error::last_os_error()
                    );
                    break;
                }
                // Brief coalesce window for multi-step editor writes / rename-replace saves.
                thread::sleep(Duration::from_millis(220));
                let cur_stamp = config::file_stamp(&config_file);
                if cur_stamp != last_stamp {
                    let own = config::is_own_write(last_stamp, cur_stamp);
                    last_stamp = cur_stamp;
                    if !own {
                        unsafe {
                            let _ = PostMessageW(hwnd_raw as HWND, WM_CONFIG_CHANGED, 0, 0);
                        }
                    }
                }
                if unsafe { FindNextChangeNotification(handle) } == 0 {
                    sw_log!(
                        "config watcher stopped: cannot re-arm ({}); auto-reload is off",
                        std::io::Error::last_os_error()
                    );
                    break;
                }
            }
            unsafe {
                let _ = FindCloseChangeNotification(handle);
            }
        });
    if let Err(e) = spawned {
        sw_log!("config watcher not started: {e}; auto-reload is off");
    }
}
