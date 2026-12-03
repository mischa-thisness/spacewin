//! SpaceWin CLI (`spacewin.exe` — console subsystem for crisp terminal, Raycast, and script I/O).

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use spacewin::agent_server;
use spacewin::config;
use spacewin::win32::displays::enumerate_displays;
use spacewin::win32::dpi::enable_per_monitor_v2;
use spacewin::win32::ipc;
use spacewin::win32::window::{detect_conflicts, snapshot_windows};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
/// How long `spacewin start` waits for the new daemon to take its single-instance mutex.
const DAEMON_START_WAIT: Duration = Duration::from_secs(5);

fn main() -> ExitCode {
    spacewin::log::install_panic_hook("spacewin");
    enable_per_monitor_v2();
    let args: Vec<String> = std::env::args().skip(1).collect();

    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "spacewin error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: &[String]) -> Result<(), String> {
    if args.is_empty()
        || args[0].eq_ignore_ascii_case("start")
        || args[0].eq_ignore_ascii_case("daemon")
        || args[0].eq_ignore_ascii_case("--paused")
        || args[0].eq_ignore_ascii_case("--no-tray")
    {
        return spawn_daemon(args);
    }

    let cmd = args[0].to_ascii_lowercase();
    match cmd.as_str() {
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        "-v" | "--version" | "version" => {
            println!("spacewin {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "inspect" => {
            let as_json = args.iter().any(|a| a == "--json");
            run_inspect(as_json)
        }
        "check-conflicts" => run_check_conflicts(),
        "config" => run_config_cmd(&args[1..]),
        "--mcp" | "mcp" => agent_server::run_stdio_mcp(),
        "--mcp-config" | "mcp-config" => {
            let client = args.get(1).map(String::as_str).unwrap_or("http");
            let json = agent_server::format_mcp_config(client)?;
            println!("{json}");
            Ok(())
        }
        "--new-token" | "new-token" => {
            println!("{}", spacewin::agent_token::generate_token()?);
            Ok(())
        }
        "status" | "windows" | "displays" | "tree" | "pause" | "resume" | "toggle-pause"
        | "retile" | "restore" | "layout" | "focus" | "move" | "resize" | "balance" | "promote"
        | "rotate" | "focus-monitor" | "float" | "float-remember" | "fullscreen" | "flip-axis"
        | "reload" | "ui" | "toggle-ui" | "show-ui" | "hide-ui" | "hud-test" | "quit" => {
            let joined = args.join(" ");
            let reply = ipc::send_command(&joined)?;
            println!("{reply}");
            Ok(())
        }
        other => Err(format!("unknown subcommand {other:?} (try `spacewin help`)")),
    }
}

fn spawn_daemon(args: &[String]) -> Result<(), String> {
    let daemon_exe = resolve_daemon_exe()?;
    let pass_args: Vec<&str> = args
        .iter()
        .filter(|a| a.starts_with("--"))
        .map(String::as_str)
        .collect();

    // A second daemon would only exit on the single-instance mutex, so say so up front.
    if ipc::daemon_running() {
        println!("SpaceWin daemon is already running; nothing started (`spacewin quit` stops it).");
        return Ok(());
    }

    // Ensure config exists before launching daemon.
    let cfg_path = config::config_path();
    let _ = config::ensure_default_config(&cfg_path)?;

    let mut child = Command::new(&daemon_exe)
        .args(&pass_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map_err(|e| format!("failed to launch {}: {e}", daemon_exe.display()))?;

    let launched = format!(
        "{}{}",
        daemon_exe.display(),
        if pass_args.is_empty() {
            String::new()
        } else {
            format!(" {}", pass_args.join(" "))
        }
    );
    // The daemon takes the single-instance mutex once config.toml has loaded. Wait for that,
    // or for the child to exit, so a daemon that quits at once is not reported as started.
    let deadline = Instant::now() + DAEMON_START_WAIT;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("failed to watch the daemon process: {e}"))?
        {
            if ipc::daemon_running() {
                println!("SpaceWin daemon is already running (another instance started first).");
                return Ok(());
            }
            return Err(format!(
                "the daemon exited during startup ({status}); see {}",
                config::log_path().display()
            ));
        }
        if ipc::daemon_running() {
            println!("SpaceWin daemon started ({launched}).");
            return Ok(());
        }
        if Instant::now() >= deadline {
            println!(
                "SpaceWin daemon launched ({launched}) but not confirmed yet; check `spacewin status`."
            );
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn resolve_daemon_exe() -> Result<PathBuf, String> {
    let cur = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let sibling = cur
        .parent()
        .map(|dir| dir.join("spacewin-daemon.exe"))
        .ok_or("unable to resolve executable directory")?;
    if sibling.exists() {
        return Ok(sibling);
    }
    Err(format!(
        "spacewin-daemon.exe not found next to {}",
        cur.display()
    ))
}

fn run_inspect(as_json: bool) -> Result<(), String> {
    let path = config::config_path();
    let cfg = if path.exists() {
        config::load_config(&path)?
    } else {
        config::Config::default()
    };
    let displays = enumerate_displays();
    let windows = snapshot_windows(&cfg, &displays);
    let conflicts = detect_conflicts();

    if as_json {
        let payload = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "config_path": path,
            "config_warnings": cfg.warnings,
            "displays": displays,
            "windows": windows,
            "conflicts": conflicts,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    println!(
        "=== SpaceWin v{} Read-Only Hardware & Window Inspection ===",
        env!("CARGO_PKG_VERSION")
    );
    println!("Config: {} (exists={})", path.display(), path.exists());
    for warning in &cfg.warnings {
        println!("Config warning: {warning}");
    }
    println!("\nDisplays ({}):", displays.len());
    for d in &displays {
        let flags = [
            d.is_primary.then_some("PRIMARY"),
            d.is_builtin.then_some("BUILTIN"),
            d.is_virtual.then_some("VIRTUAL"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(",");
        println!(
            "  - {} [{}] ({}) DPI={} ({:.0}%) | Bounds={}x{}@{},{} | WorkArea={}x{}@{},{} | ID={}",
            d.friendly_name,
            d.gdi_name,
            if flags.is_empty() { "EXTERNAL" } else { &flags },
            d.dpi,
            d.scale() * 100.0,
            d.bounds.width,
            d.bounds.height,
            d.bounds.x,
            d.bounds.y,
            d.work_area.width,
            d.work_area.height,
            d.work_area.x,
            d.work_area.y,
            d.id
        );
    }

    println!("\nWindows ({}):", windows.len());
    for w in &windows {
        println!(
            "  - {:#010x} | {:24} | {:?} | vis={}x{}@{},{} | pad=({},{},{},{}) | {}",
            w.hwnd,
            w.exe,
            w.eligibility,
            w.visible_rect.width,
            w.visible_rect.height,
            w.visible_rect.x,
            w.visible_rect.y,
            w.border_insets.left,
            w.border_insets.top,
            w.border_insets.right,
            w.border_insets.bottom,
            truncate(&w.title, 48),
        );
    }

    println!("\nConflicts:");
    println!("  - Running WMs: {:?}", conflicts.running_wms);
    println!("  - Win11 Snap Assist: {:?}", conflicts.win11_snap_assist);
    println!("  - Win11 Snap Bar: {:?}", conflicts.win11_snap_bar);
    println!(
        "  - Win11 WindowArrangementActive: {:?}",
        conflicts.win11_window_arrangement
    );
    Ok(())
}

fn run_check_conflicts() -> Result<(), String> {
    let report = detect_conflicts();
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn run_config_cmd(args: &[String]) -> Result<(), String> {
    let path = config::config_path();
    match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("path") | None => {
            println!("{}", path.display());
            Ok(())
        }
        Some("init") => {
            let created = config::ensure_default_config(&path)?;
            println!(
                "{} {}",
                if created { "created" } else { "already exists:" },
                path.display()
            );
            Ok(())
        }
        Some(other) => Err(format!(
            "unknown config subcommand {other:?} (expected path|init)"
        )),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

fn print_help() {
    println!(
        r#"SpaceWin v{} — Native Windows 11 Automatic Window Reframer

USAGE:
  spacewin [start|daemon] [--paused] [--no-tray]  Launch background tray daemon + MCP (:18439);
                                                  does nothing if a daemon already runs
  spacewin inspect [--json]                       Read-only live display & window diagnostic
  spacewin check-conflicts                        Detect FancyZones / Snap Assist / other WMs
  spacewin config <path|init>                     Show or create config.toml
  spacewin --mcp                                  Run native zero-Python stdio MCP server
  spacewin --mcp-config [http|stdio|claude|cursor|antigravity|codex|vscode]
                                                  Print ready-to-paste MCP client JSON (HTTP variants
                                                  include your Bearer token: keep it private)
  spacewin --new-token                            Print a random 64-character token for
                                                  agent_remote_token (remote access)

LIVE DAEMON CONTROL (per-user Named Pipe \\.\pipe\SpaceWin_v1-<SID>-<session> & HTTP http://127.0.0.1:18439):
  spacewin status | windows | displays | tree     Show live daemon/window/display/tree JSON
  spacewin pause | resume | toggle-pause          Pause or resume automatic reframing
  spacewin retile                                 Force exact retile across all monitors
  spacewin restore                                Restore pre-tiling window frames and pause
  spacewin layout <dwindle|columns|toggle>        Switch tiling layout mode
  spacewin focus <left|down|up|right>             Directional focus (crosses displays)
  spacewin move <left|down|up|right>              Swap/move tile (crosses displays)
  spacewin resize <grow|shrink|width N|height N>  Resize focused tile
  spacewin balance                                Equalize focused split
  spacewin promote                                Promote focused tile to primary slot
  spacewin rotate                                 Rotate tiles on active monitor
  spacewin focus-monitor <next|prev>              Jump focus to next or previous monitor
  spacewin flip-axis                              Flip root split axis
  spacewin float                                  Toggle float on focused window
  spacewin float-remember                         Float focused window & save rule to config.toml
  spacewin fullscreen                             Toggle monocle fullscreen layout
  spacewin reload                                 Reload config.toml & re-register hotkeys
  spacewin ui | show-ui | hide-ui                 Toggle, open, or hide the tray control panel
  spacewin quit                                   Restore (if enabled) and exit cleanly"#,
        env!("CARGO_PKG_VERSION")
    );
}
