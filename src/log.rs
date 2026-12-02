//! Bounded rotating file logger (`~/.local/state/spacewin/spacewin.log`, max 2 MiB).

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::log_path;
use crate::win32::fs_guard;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log_line(msg: &str) {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return;
    };
    let path = log_path();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    if fs_guard::active() {
        log_line_guarded(&path, &format!("[{ts}] {msg}"));
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() >= MAX_LOG_BYTES
    {
        let prev = path.with_extension("log.1");
        let _ = fs::remove_file(&prev);
        let _ = fs::rename(&path, &prev);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

/// Elevated: the log folder is user-writable, so never rotate by delete + rename (a planted
/// junction would redirect both). Append through a verified handle and truncate the file in
/// place once it reaches the size cap.
fn log_line_guarded(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs_guard::create_dir_all(parent);
    }
    let Ok(mut f) = fs_guard::open_guarded(path, OpenOptions::new().write(true).create(true))
    else {
        return;
    };
    if f.metadata().is_ok_and(|m| m.len() >= MAX_LOG_BYTES) {
        let _ = f.set_len(0);
    }
    if f.seek(SeekFrom::End(0)).is_ok() {
        let _ = writeln!(f, "{line}");
    }
}

#[macro_export]
macro_rules! sw_log {
    ($($arg:tt)*) => {{
        $crate::log::log_line(&format!($($arg)*));
    }};
}
