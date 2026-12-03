# SpaceWin — Workspace & Coding-Agent Context

Read [README.md](README.md) and [mcp/README.md](mcp/README.md) for user-facing usage, hotkeys, and MCP/REST documentation.

## Quick Orientation
- **Public Repo (MIT):** `https://github.com/mischa-thisness/spacewin`
- **Language & Toolchain:** Rust 1.85+ (edition 2024, MSVC `x86_64-pc-windows-msvc`), zero runtime external dependencies beyond Win32/DWM/CCD (`windows-sys`), `serde`/`serde_json`, and `toml`/`toml_edit`.
- **Binaries:**
  - `spacewin.exe` (`src/main.rs`, console subsystem): CLI launcher, `inspect [--json]`, `check-conflicts`, Named Pipe client, native zero-Python stdio MCP (`--mcp`), and client config generator (`--mcp-config`).
  - `spacewin-daemon.exe` (`src/bin/spacewin-daemon.rs`, GUI subsystem): Background tray daemon hosting the Win32 message loop (`src/daemon.rs`), auto-reframing engine (`src/engine.rs`), per-user Named Pipe IPC (`\\.\pipe\SpaceWin_v1-<user SID>-<session id>`, `src/win32/ipc.rs`), and embedded Streamable HTTP MCP / REST / OpenAPI / SSE server (`src/agent_server.rs`, default `http://127.0.0.1:18439`).
- **Layout Core (`src/core/`):** Platform-agnostic Dwindle & Columns binary/n-ary split tree (`layout_tree.rs`, `sizing.rs`, `fitting.rs`, `retain.rs`), spacing/4K centering (`spacing.rs`), directional multi-monitor navigation (`navigation.rs`), and drag-drop geometry (`drag.rs`), vendored and adapted from `anomalyco/spaceman` (MIT).
- **Win32 Integration (`src/win32/`):** Documented public Win32 + DWM + CCD APIs only — `displays.rs`, `window.rs`, `apply.rs`, `events.rs`, `hotkeys.rs`, `tray.rs`, `flyout.rs`, `hud.rs`, `preview.rs`, `config_watch.rs`, `ipc.rs`, `identity.rs`. Never introduce undocumented COM virtual-desktop cloaking or `WH_KEYBOARD_LL`/`WH_MOUSE_LL` low-level hooks.
- **AI / MCP Layer:**
  - Embedded Rust server (`src/agent_server.rs`): pure `std::net::TcpListener`, zero new crates, wired via `WM_AGENT_WAKE` into the daemon thread. Exposes 10 tools, 4 resources, 3 prompts, OpenAPI 3.1 (`/openapi.json`), Agent Manifest (`/.well-known/agent.json`), REST v1 (`/api/v1/*`), and live SSE (`/api/v1/events`).
  - Universal Python 3.9+ stdlib MCP server (`mcp/spacewin_mcp.py`): stdio + `--http` + `--print-config` + isolated `--self-test` with HTTP proxy, Named Pipe bridge, and offline `config.toml` fallback.
  - Portable skill (`skills/spacewin/SKILL.md`) and machine index (`llms.txt`).
  - Window titles are untrusted third-party text: agent-facing window JSON omits them unless `agent_expose_titles = true`, and then only as sanitised `untrusted_title` (`agent_server::sanitize_untrusted_title`, mirrored in Python). Keep all three tool-surface copies (engine, Rust standalone, Python) in step.

## Runtime State & Config Paths (Never Commit Personal State)
- **Config:** `%USERPROFILE%\.config\spacewin\config.toml` (override via `SPACEWIN_CONFIG`; path overrides are ignored by an elevated process, and all profile file I/O goes through `src/win32/fs_guard.rs`, which refuses links and avoids rename/delete while elevated)
- **Session:** `%USERPROFILE%\.local\state\spacewin\session.json`
- **Log:** `%USERPROFILE%\.local\state\spacewin\spacewin.log`
- **Named Pipe IPC:** `\\.\pipe\SpaceWin_v1-<user SID>-<session id>` (`ipc::pipe_name()`; user-only DACL, clients must open with `ipc::PIPE_CLIENT_ACCESS`, never `GENERIC_WRITE`; identity helpers in `src/win32/identity.rs`)
- **HTTP MCP / REST / SSE:** `http://127.0.0.1:18439` (override via `SPACEWIN_MCP_PORT`, `SPACEWIN_MCP_TOKEN`, `SPACEWIN_MCP_HOST`)
- **HTTP Bearer Token (per-user, auto-generated):** `%USERPROFILE%\.local\state\spacewin\agent-token` (override via `SPACEWIN_MCP_TOKEN_FILE`; `src/agent_token.rs`)

## Verification Commands
```powershell
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
cargo build --release --locked
python -m py_compile mcp/spacewin_mcp.py
python mcp/spacewin_mcp.py --self-test
```
