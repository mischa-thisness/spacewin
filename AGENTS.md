# SpaceWin — Workspace & Coding-Agent Context (v0.5.0)

Read [README.md](README.md), [SECURITY.md](SECURITY.md), and [mcp/README.md](mcp/README.md) for user-facing usage, hotkeys, security guardrails, and MCP/REST documentation.

## Quick Orientation
- **Public Repo (MIT):** `https://github.com/mischa-thisness/spacewin`
- **Language & Toolchain:** Rust 1.85+ (edition 2024, MSVC `x86_64-pc-windows-msvc`), zero runtime external dependencies beyond Win32/DWM/CCD (`windows-sys`), `serde`/`serde_json`, and `toml`/`toml_edit`.
- **Binaries:**
  - `spacewin.exe` (`src/main.rs`, console subsystem): CLI launcher, `inspect [--json]`, `check-conflicts`, Named Pipe client, native zero-Python stdio MCP (`--mcp`), and client config generator (`--mcp-config`).
  - `spacewin-daemon.exe` (`src/bin/spacewin-daemon.rs`, GUI subsystem): Background tray daemon hosting the Win32 message loop (`src/daemon.rs`), auto-reframing & workspace engine (`src/engine.rs`, `src/window_memory.rs`), Named Pipe IPC (`\\.\pipe\SpaceWin_v1`), and embedded Streamable HTTP MCP / REST / OpenAPI / SSE server (`src/agent_server.rs`, default `http://127.0.0.1:18439`).
- **Layout & Workspace Core (`src/core/`):** Platform-agnostic Dwindle & Columns binary/n-ary split tree (`layout_tree.rs`, `sizing.rs`, `fitting.rs`, `retain.rs`), spacing/4K centering (`spacing.rs`), directional multi-monitor navigation (`navigation.rs`), drag-drop geometry (`drag.rs`), numbered workspaces (`workspaces.rs`), and overlay layout model (`window_overlay.rs`), adapted from `anomalyco/spaceman` (MIT).
- **Win32 Integration (`src/win32/`):** Documented public Win32, DWM, CCD, Raw Input, and COM APIs — `displays.rs`, `dpi.rs`, `window.rs`, `apply.rs`, `events.rs`, `hotkeys.rs` (`RegisterHotKey`), `virtual_desktop.rs` (native Windows 11 Virtual Desktops via documented public `IVirtualDesktopManager` COM + per-workspace window memory in `src/window_memory.rs`), `overlay.rs` (`Hold-Alt+Shift` workspace overlay via asynchronous read-only `RIDEV_INPUTSINK`), `tray.rs` (Spaceman live-layout tray icon), `flyout.rs`, `hud.rs`, `preview.rs`, `config_watch.rs`, `ipc.rs`. Never introduce undocumented internal COM interfaces or `WH_KEYBOARD_LL`/`WH_MOUSE_LL` low-level hooks.
- **AI / MCP Layer:**
  - Embedded Rust server (`src/agent_server.rs`): pure `std::net::TcpListener`, zero new crates, wired via `WM_AGENT_WAKE` into the daemon thread. Exposes 10 tools, 4 resources, 3 prompts, OpenAPI 3.1 (`/openapi.json`), Agent Manifest (`/.well-known/agent.json`), REST v1 (`/api/v1/*`), and live SSE (`/api/v1/events`).
  - Universal Python 3.9+ stdlib MCP server (`mcp/spacewin_mcp.py`, `v0.5.0`): stdio + `--http` + `--print-config` + isolated `--self-test` with HTTP proxy, Named Pipe bridge, and offline `config.toml` fallback.
  - Portable skill (`skills/spacewin/SKILL.md`) and machine index (`llms.txt`).

## Runtime State & Config Paths (Never Commit Personal State)
- **Config:** `%USERPROFILE%\.config\spacewin\config.toml` (override via `SPACEWIN_CONFIG`)
- **Session:** `%USERPROFILE%\.local\state\spacewin\session.json`
- **Log:** `%USERPROFILE%\.local\state\spacewin\spacewin.log`
- **Named Pipe IPC:** `\\.\pipe\SpaceWin_v1`
- **HTTP MCP / REST / SSE:** `http://127.0.0.1:18439` (override via `SPACEWIN_MCP_PORT`, `SPACEWIN_MCP_TOKEN`, `SPACEWIN_MCP_HOST`)

## Verification Commands
```powershell
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo build --release --locked
python -m py_compile mcp/spacewin_mcp.py
python mcp/spacewin_mcp.py --self-test
```
