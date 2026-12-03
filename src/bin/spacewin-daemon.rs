//! SpaceWin background GUI/tray daemon (Windows GUI subsystem — zero console window flash).

#![windows_subsystem = "windows"]

use std::io::Write;
use std::process::ExitCode;

use spacewin::agent_server;
use spacewin::config;
use spacewin::daemon;
use spacewin::sw_log;
use spacewin::win32::dpi::enable_per_monitor_v2;

fn main() -> ExitCode {
    spacewin::log::install_panic_hook("spacewin-daemon");
    enable_per_monitor_v2();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--mcp") {
        return match agent_server::run_stdio_mcp() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "spacewin-daemon --mcp error: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if let Some(pos) = args.iter().position(|a| a == "--mcp-config") {
        attach_parent_console();
        let client = args.get(pos + 1).map(String::as_str).unwrap_or("http");
        return match agent_server::format_mcp_config(client) {
            Ok(json) => {
                println!("{json}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "spacewin-daemon --mcp-config error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let start_paused = args.iter().any(|a| a == "--paused");
    let no_tray = args.iter().any(|a| a == "--no-tray");

    let path = config::config_path();
    let cfg = match config::load_or_create_config(&path) {
        Ok(c) => {
            for warning in &c.warnings {
                sw_log!("config warning: {warning}");
            }
            c
        }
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

/// This is a GUI-subsystem binary, so started from a terminal it has no stdout and
/// `--mcp-config` output would vanish. Borrow the parent's console in that case; leave
/// redirected handles (pipe or file) alone. `spacewin.exe --mcp-config` is the primary form:
/// a shell does not wait for a GUI program, so this output can land after the next prompt.
fn attach_parent_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    let stdout = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if stdout.is_null() || stdout == INVALID_HANDLE_VALUE {
        unsafe {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}
