//! SpaceWin background GUI/tray daemon (Windows GUI subsystem — zero console window flash).

#![windows_subsystem = "windows"]

use std::process::ExitCode;

use spacewin::config;
use spacewin::daemon;
use spacewin::sw_log;
use spacewin::win32::dpi::enable_per_monitor_v2;

fn main() -> ExitCode {
    enable_per_monitor_v2();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let start_paused = args.iter().any(|a| a == "--paused");
    let no_tray = args.iter().any(|a| a == "--no-tray");

    let path = config::config_path();
    let cfg = match config::load_or_create_config(&path) {
        Ok(c) => c,
        Err(err) => {
            sw_log!("config load error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match daemon::run_daemon(cfg, start_paused, !no_tray) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            sw_log!("daemon fatal: {err}");
            ExitCode::FAILURE
        }
    }
}
