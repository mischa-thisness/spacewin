//! Bounded rotating file logger (`~/.local/state/spacewin/spacewin.log`, max 2 MiB).

use std::backtrace::Backtrace;
use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Mutex, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::log_path;
use crate::win32::fs_guard;

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
/// About half a second of 10 ms retries before a panic report gives up on the log lock.
const PANIC_LOCK_ATTEMPTS: u32 = 50;
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log_line(msg: &str) {
    let Ok(_guard) = LOG_LOCK.lock() else {
        return;
    };
    write_line(msg);
}

/// Log every panic (message, location, thread and a forced backtrace) before the default
/// hook runs. The daemon is a GUI-subsystem process whose stderr goes nowhere, and a panic
/// that unwinds out of its `extern "system"` window procedure aborts the process, so
/// without this a crash leaves no trace.
pub fn install_panic_hook(process: &'static str) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        let location = info.location().map_or_else(
            || "<unknown location>".to_owned(),
            |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
        );
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>");
        let backtrace = Backtrace::force_capture();
        log_line_from_panic(&format!(
            "{process} panicked on thread '{thread_name}' at {location}: {message}\nbacktrace:\n{backtrace}"
        ));
        previous(info);
    }));
}

/// Like `log_line`, but never blocks forever: the panic may have been raised on a thread
/// that already holds the log lock, and a poisoned lock must not swallow the report.
fn log_line_from_panic(msg: &str) {
    for _ in 0..PANIC_LOCK_ATTEMPTS {
        let _guard = match LOG_LOCK.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
        };
        write_line(msg);
        return;
    }
}

fn write_line(msg: &str) {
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
    let Ok(mut f) = fs_guard::open_for_rewrite(path) else {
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
