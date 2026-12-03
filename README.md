<!-- sovereign-studio:hero:start -->
<p align="center">
  <img src="docs/assets/hero-banner.png" alt="SpaceWin — RUST TILING WINDOW REFRAMER" width="100%" />
</p>
<!-- sovereign-studio:hero:end -->

# SpaceWin (v0.3.0)

[![CI](https://github.com/mischa-thisness/spacewin/actions/workflows/ci.yml/badge.svg)](https://github.com/mischa-thisness/spacewin/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/mischa-thisness/spacewin?style=flat-square&color=38bdf8)](https://github.com/mischa-thisness/spacewin/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](LICENSE)
[![Platform: Windows 11 x64](https://img.shields.io/badge/Platform-Windows%2011%20x64-0078D4.svg?style=flat-square)](#quick-start)
[![MCP](https://img.shields.io/badge/MCP-Streamable%20HTTP%20%26%20Stdio-6E56CF.svg?style=flat-square)](#ai-agent--mcp-integration)
[![Zero Cloud](https://img.shields.io/badge/Cloud-Zero%20Cloud%20Local-16A34A.svg?style=flat-square)](#security-model)

Lean, **AI-agent-native** Windows 11 automatic window reframer written in Rust — powered by vendored MIT layout core modules from [`anomalyco/spaceman`](https://github.com/anomalyco/spaceman) (Dwindle & Columns split tree, per-monitor overrides, 4K/ultrawide single-window centering, learned min-size arbitration, and drag-drop geometry) with a **native embedded Streamable HTTP MCP, local REST API v1, OpenAPI 3.1, and real-time SSE server**.

[Highlights](#highlights) · [What Your AI Agent Can Do](#what-your-ai-agent-can-do-example-prompts) · [AI Agent & MCP](#ai-agent--mcp-integration) · [Quick Start](#quick-start) · [Hotkeys](#default-hotkeys-alt-chords--spaceman-compatible) · [Configuration](#configuration) · [Security Model](#security-model) · [Documentation](#documentation)

---

<!-- sovereign-studio:showcase:start -->
## Visual Showcase

<p align="center">
  <img src="docs/assets/showcase-desktop.png" alt="SpaceWin Visual Showcase" width="100%" />
</p>
<!-- sovereign-studio:showcase:end -->

---

## Highlights

- **AI-Native / Full MCP Controllability (Zero Dependencies):**
  - **Embedded Streamable HTTP MCP (`http://127.0.0.1:18439/mcp`):** Built natively in Rust directly inside `spacewin-daemon.exe` — connect Antigravity, Cursor, Claude Code, Codex, VS Code, Windsurf, or OpenAI Agents with zero Python or Node install.
  - **Universal Stdio MCP:** Native zero-Python `spacewin.exe --mcp` on Windows + zero-dependency Python 3.9+ stdlib server (`mcp/spacewin_mcp.py`, supporting stdio, `--http`, `--print-config`, and isolated `--self-test`, with Named Pipe & offline `config.toml` fallback).
  - **10 Full Read & Write Tools + 4 Live Resources + 3 Built-In Prompts:** Inspect live displays, windows, and Dwindle/Columns split trees; focus, swap, rotate, promote, float, resize ratios, route across monitors, switch layout modes/gaps, force reframes, pause/resume, and edit `[[rules]]` or `config.toml` live.
  - **Local REST API v1 + OpenAPI 3.1 + Live SSE Events:** `/api/v1/*`, `/openapi.json`, `/.well-known/agent.json`, and `/api/v1/events` real-time state stream, plus repo-root [llms.txt](llms.txt) and portable [skills/spacewin/SKILL.md](skills/spacewin/SKILL.md).
  - **Built-In Security Guardrails:** Loopback-only (`127.0.0.1`) by default, `Host` header allowlist plus browser `Origin:` / `Sec-Fetch-Site` rejection against CSRF and DNS rebinding (`403`), `Cache-Control: no-store`, a constant-time Bearer token required on every route, loopback included (auto-generated per-user token file, or your own `agent_remote_token` / `SPACEWIN_MCP_TOKEN`), master kill switch (`agent_mcp_enabled = false` closes the listening socket), and automatic secret redaction.
- **Automatic Reframing (unlike manual FancyZones):** New windows automatically split along the focused tile's longer side (`Dwindle`) or join as siblings (`Columns`), and closing, minimizing, or floating any window immediately reflows and re-orients survivors. Maximizing a tiled window (title bar, `Win+Up`, or the app itself) leaves it maximized and out of the layout until you restore it; other keyboard or app-initiated moves (`Win+Left/Right`, `Win+Shift+Arrow`) are reconciled at once, so the tile returns to its slot or joins the monitor it was moved to.
- **Zero Custom Virtual Workspaces = Zero Cloaking Bugs:** Built on 100% documented public Win32 + DWM + CCD APIs (`SetWinEventHook`, `DWMWA_EXTENDED_FRAME_BOUNDS`, `BeginDeferWindowPos`, `QueryDisplayConfig`, `RegisterHotKey`). No undocumented COM cloaking, no `SW_HIDE` ghost windows, and no `WH_KEYBOARD_LL` / `WH_MOUSE_LL` low-level hooks.
- **Mouse + Keyboard Hybrid UX:**
  - Drag any tiled window to see a transient translucent drop preview (swap in center, nest along the outer 25% edge, full-height/row display edge dock, or drop onto another monitor).
  - Resize any window edge or corner and sibling tiles reconcile live (~35 Hz async) and commit cleanly on release.
  - Native Windows 11 dark tray flyout on left-click (`Ctrl+Alt+S`) + transient Action HUD pill on keyboard chords (strictly `SW_HIDE` at rest for high-refresh VRR/OLED MPO purity).
- **0.0% Idle CPU & Multi-Monitor / Sleep Resilience:** Event-driven timer disarms completely when idle or paused, and the embedded agent server sleeps in a blocking `accept()` (no listener at all with `agent_mcp_enabled = false`), so an idle daemon takes 0 timer wakeups/sec (opt-in focus-follows-mouse polls the cursor every 220 ms), persistent PID process cache, non-blocking cross-DPI settle passes, 1.4 s DisplayPort wake hysteresis + home-monitor auto-return, hardware-stable CCD `monitorDevicePath` tracking (survives virtual/streaming display hotplugs and GPU mode switches), live `config.toml` auto-reload, and crash-safe `session.json` tree/frame persistence.
- **Per-Monitor & Per-App Control:** Respects each display's `MONITORINFO.rcWork` (taskbars and top bars), supports per-monitor `[[monitors]]` layout/gap/centering/ignore overrides, and supports `[[rules]]` float/tile/ignore and monitor-routing rules.

---

## What Your AI Agent Can Do (Example Prompts)

Once SpaceWin is connected to Claude Code, Cursor, Antigravity, Codex, or VS Code, you can ask your AI assistant in plain English:

- *"Organize my coding workspace: put VS Code in the primary slot at 65% width, tile Windows Terminal and Chrome on the right, and move Discord to my Built-in display."*
- *"Inspect my current split tree and equalize all tile widths on my primary monitor with 8 px inner gaps."*
- *"Why isn't Spotify tiling? Run a rule exclusion check and add a permanent float rule for it if needed."*
- *"Center my lone focused window at 2560 DIPs on my 4K display, or toggle monocle mode for distraction-free reading."*
- *"Pause SpaceWin while I screen-share, then reframe all monitors when I'm done."*

---

## AI Agent & MCP Integration

Whenever `spacewin-daemon.exe` is running, your Windows 11 desktop layout engine is immediately inspectable and controllable over **Streamable HTTP MCP**, **stdio MCP**, or **REST + SSE** on `http://127.0.0.1:18439`.

### 1-Step MCP Connection

**Option A — Embedded Streamable HTTP MCP (Recommended · Zero Dependencies):**
Works with Antigravity, Cursor, Claude Code, Codex, Windsurf, and OpenAI Agents. Every HTTP request needs an `Authorization: Bearer <token>` header, loopback included; run `spacewin.exe --mcp-config http` to print this block with your token filled in:
```json
{
  "mcpServers": {
    "spacewin": {
      "url": "http://127.0.0.1:18439/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```
For **VS Code** (`.vscode/mcp.json`, printed by `spacewin.exe --mcp-config vscode`):
```json
{
  "servers": {
    "spacewin": {
      "type": "http",
      "url": "http://127.0.0.1:18439/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```
The token is your own `agent_remote_token` / `SPACEWIN_MCP_TOKEN` when set; otherwise SpaceWin generates a random 256-bit token on first run and stores it in `%USERPROFILE%\.local\state\spacewin\agent-token`, readable only by your account. The stdio servers in Option B read it automatically, so they need no header.

> **Upgrading from an earlier 0.3.0 build:** HTTP clients configured with only a `url` now get `401 unauthorized`. Re-run `spacewin.exe --mcp-config <client>` and paste the new block (or add the `headers` entry by hand). Stdio clients keep working unchanged.

**Option B — Stdio MCP (Claude Desktop / Zero-Python Native / Offline Config Fallback):**
- **Windows native (zero Python):**
  ```json
  { "mcpServers": { "spacewin": { "command": "C:\\path\\to\\spacewin.exe", "args": ["--mcp"] } } }
  ```
- **Universal Python 3.9+ stdlib** (proxies live `:18439/mcp`, bridges your per-user Named Pipe `\\.\pipe\SpaceWin_v1-<user SID>-<session id>`, falls back to direct `config.toml` when closed):
  ```json
  { "mcpServers": { "spacewin": { "command": "python", "args": ["C:\\path\\to\\spacewin\\mcp\\spacewin_mcp.py"] } } }
  ```
- **CLI Config Generators:** Run `spacewin.exe --mcp-config [http|stdio|claude|cursor|antigravity|codex|vscode]` or `python mcp/spacewin_mcp.py --print-config <client>`. The HTTP variants embed your Bearer token, so treat their output as a secret; the Python stdio variant names the full path of the interpreter that ran it. Use `spacewin.exe` for this, not `spacewin-daemon.exe`: the daemon is a GUI program, so a shell does not wait for it and its output can land after the next prompt.

### MCP Tools, Resources & Prompts

| Tool | Read-Only | Controls |
|---|---|---|
| `spacewin_status` | Yes | Daemon status, active monitors, layout mode per display, paused state, managed window count, gaps/padding, MCP guardrails |
| `spacewin_list_windows` | Yes | Managed, floating, and visible windows with HWND, process, monitor, geometry, tiled/floating state, matched rule (titles only with `agent_expose_titles = true`, as `untrusted_title`) |
| `spacewin_layout_tree` | Yes | Live Dwindle/Columns binary/n-ary split tree, weights, ratios, and fitted minimum-size overrides per monitor |
| `spacewin_focus_or_swap` | No | Focus or swap windows directionally (`left`/`right`/`up`/`down`/`next`/`prev`), by HWND/app, focus monitors, or rotate tiles |
| `spacewin_window_action` | No | `float`, `unfloat`, `toggle_float`, `move_to_monitor`, `resize_ratio`, `promote_master`, `toggle_fullscreen`, `close_excluded_check` |
| `spacewin_layout_mode` | No | Switch `dwindle`/`columns`/`toggle` globally or per monitor, `flip_axis`, `equalize` splits, adjust gaps & `single_window_max_width` |
| `spacewin_reframe` | No | Force immediate exact re-tile on `all`, `active`, or named `monitor` (or restore pre-tiling window frames) |
| `spacewin_pause_resume` | No | `pause`, `resume`, `toggle`, or query automatic window reframing |
| `spacewin_rules` | No | `list`, `add_ignore`, `remove_ignore`, `set_float_rule`, `add_rule`, `remove_rule` in `~/.config/spacewin/config.toml` |
| `spacewin_config` | No | `get` (tokens redacted), `set` settings (`single_window_max_width`, gaps, `show_hud`, etc.; the `agent_*` access settings are refused), or `reload` |

- **4 Live Resources (`resources/read`):** `spacewin://status`, `spacewin://windows`, `spacewin://displays`, `spacewin://config` *(secrets automatically redacted)*.
- **3 Built-In Prompts (`prompts/get`):** `organize-coding-workspace`, `focus-single-window`, `diagnose-window-rules`.

### Local REST API v1, OpenAPI 3.1 & Real-Time SSE

All tools and live state snapshots are also exposed as standard JSON HTTP endpoints on `http://127.0.0.1:18439`:
- **Discovery & Live Stream:** `GET /.well-known/agent.json`, `GET /openapi.json` (OpenAPI 3.1.0), `GET /api/v1/status`, `GET /api/v1/windows`, `GET /api/v1/displays`, `GET /api/v1/config`, `GET /api/v1/events` (`text/event-stream` SSE).
- **Tool Control (`POST`):** `POST /api/v1/tool/<tool_name>` (e.g., `/api/v1/tool/spacewin_layout_mode`, `/api/v1/tool/spacewin_reframe`).

```bash
# Every route except the two discovery documents needs the Bearer token
TOKEN=$(cat ~/.local/state/spacewin/agent-token)   # PowerShell: $TOKEN = Get-Content "$env:USERPROFILE\.local\state\spacewin\agent-token"

# Inspect live daemon & monitor state
curl -s -H "Authorization: Bearer $TOKEN" http://127.0.0.1:18439/api/v1/status

# Switch to Columns with 8px inner/outer gaps
curl -s -X POST http://127.0.0.1:18439/api/v1/tool/spacewin_layout_mode \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"mode":"columns","inner_gap":8,"outer_gap":8}'

# Subscribe to real-time layout & state updates (SSE)
curl -N -H "Authorization: Bearer $TOKEN" http://127.0.0.1:18439/api/v1/events
```

See [mcp/README.md](mcp/README.md) for full schemas, Bearer token auth, and isolated self-testing (`python mcp/spacewin_mcp.py --self-test`).

---

<!-- sovereign-studio:arch:start -->
## Architecture & Signal Flow

<p align="center">
  <img src="docs/assets/architecture.png" alt="SpaceWin Architecture & Signal Flow" width="100%" />
</p>
<!-- sovereign-studio:arch:end -->

---

## Repository Layout

```text
spacewin/
├── src/
│   ├── main.rs                    # spacewin.exe CLI, Named Pipe client & native --mcp stdio runner
│   ├── bin/spacewin-daemon.rs     # spacewin-daemon.exe GUI tray daemon host
│   ├── agent_server.rs            # Embedded zero-dep Streamable HTTP MCP, REST v1, OpenAPI 3.1 & SSE
│   ├── agent_token.rs             # Per-user Bearer token file (random 256-bit, user-only ACL)
│   ├── daemon.rs                  # 0%-idle Win32 message loop, tray, HUD, hotkeys & agent dispatch
│   ├── engine.rs                  # Auto-reframing engine, drag-drop, min-size learning & MCP tools
│   ├── config.rs                  # TOML config, per-monitor overrides, rules & secret redaction
│   ├── defaults.rs                # Curated Windows 11 float/ignore defaults
│   ├── session.rs                 # Crash-safe session.json tree & original frame persistence
│   ├── core/                      # Vendored MIT Spaceman Dwindle/Columns split-tree core
│   └── win32/                     # Documented Win32/DWM/CCD display, window, tray, HUD & IPC helpers
├── mcp/
│   ├── spacewin_mcp.py            # Universal zero-dependency Python 3.9+ stdio & --http MCP server
│   └── README.md                  # Client setup (Claude, Cursor, Antigravity, Codex, VS Code)
├── skills/
│   └── spacewin/SKILL.md          # Portable cross-agent skill definition
├── scripts/
│   ├── deploy.ps1                 # Test, release build, publish staging & optional startup
│   ├── install-task.ps1           # Optional logon task (\SpaceWin-Tray); -Elevated for admin windows
│   └── uninstall-task.ps1         # Remove the logon task and the HKCU Run entry
├── docs/                          # UI screenshots (tray-flyout.png, action-hud.png); assets/ holds README art & icon
├── llms.txt                       # Machine-readable AI discovery index
├── AGENTS.md                      # Coding-agent & contributor orientation
├── SECURITY.md                    # Security architecture & disclosure policy
├── CONTRIBUTING.md                # Contributor build & PR verification guide
└── LICENSE                        # MIT License
```

---

## Quick Start

### Download Prebuilt Binary (Fastest)

1. Download the latest `spacewin-v*-x86_64-pc-windows-msvc.zip` (~1 MB) and `SHA256SUMS` from [**GitHub Releases**](https://github.com/mischa-thisness/spacewin/releases/latest), and verify the zip before extracting it (see *Verifying a release* below).
2. Extract `spacewin.exe` and `spacewin-daemon.exe` into the same folder (and optionally add that folder to your user `PATH`).
3. Check for FancyZones / Snap Assist conflicts and launch:

```powershell
.\spacewin.exe check-conflicts   # Recommended: disable FancyZones or Win11 Snap Assist if active
.\spacewin.exe --paused          # Start paused first (press Alt+Shift+P or click the tray icon to enable)
```

#### Verifying a release

Releases after v0.3.0 are built only by the [Release workflow](.github/workflows/release.yml) on GitHub Actions, from a version tag on `main`, never on a developer machine. Each release carries `SHA256SUMS` and a signed build-provenance attestation that ties the zip and both executables to the exact commit and workflow run (v0.3.0 and earlier predate the workflow and have no attestation):

```powershell
Get-FileHash -Algorithm SHA256 .\spacewin-vX.Y.Z-x86_64-pc-windows-msvc.zip   # must equal the zip's line in SHA256SUMS
gh attestation verify .\spacewin-vX.Y.Z-x86_64-pc-windows-msvc.zip --repo mischa-thisness/spacewin `
    --signer-workflow mischa-thisness/spacewin/.github/workflows/release.yml --source-ref refs/tags/vX.Y.Z
```

> **Code signing:** the release notes say whether the executables are Authenticode-signed (when they are, *Properties -> Digital Signatures* shows the signer). An unsigned build makes Windows SmartScreen warn on first run. Do not click past that warning for a file you did not download from the Releases page above, or whose checksum or attestation does not verify; build from source instead. This matters most before registering SpaceWin as an elevated logon task.

### Build from Source

**Requirements:** Windows 11 (x64) and [Rust 1.88+](https://rustup.rs/) (MSVC toolchain).

```powershell
git clone https://github.com/mischa-thisness/spacewin.git
cd spacewin

# Run tests, build release binaries, and stage publish\spacewin.exe + publish\spacewin-daemon.exe
.\scripts\deploy.ps1 -Launch

# Optional: register HKCU Run login startup
.\scripts\deploy.ps1 -InstallStartup -Launch

# Optional: skip the debug test run when the tests already passed
.\scripts\deploy.ps1 -SkipTests

# Optional: start at logon through a scheduled task (\SpaceWin-Tray), normal privileges
.\scripts\install-task.ps1 -StartNow

# Optional (from an elevated PowerShell): run elevated so SpaceWin can also tile Admin windows.
# Copies publish\*.exe to %ProgramFiles%\SpaceWin (admin-only) and registers that copy;
# rerun after every rebuild. Remove either kind of autostart with .\scripts\uninstall-task.ps1
.\scripts\install-task.ps1 -Elevated -StartNow
```

> **Elevated mode:** an elevated task runs with your full admin token without a UAC prompt, so `install-task.ps1 -Elevated` refuses any executable that a non-admin process could replace, rename or plant a DLL next to. The elevated daemon also ignores `SPACEWIN_CONFIG` / `SPACEWIN_MCP_TOKEN_FILE`, refuses junctioned or symlinked config and state paths, and opens config.toml and the log in Notepad rather than through file associations. Without `-Elevated`, windows of apps running as administrator are not tiled. Upgrading from an older elevated `\SpaceWin-Tray` task: rerun `install-task.ps1` (with or without `-Elevated`) from an elevated PowerShell to replace it. See [SECURITY.md](SECURITY.md).

Or build directly with Cargo:
```powershell
cargo build --release --locked
.\target\release\spacewin.exe inspect          # Read-only display & window audit
.\target\release\spacewin.exe --paused         # Start daemon paused (toggle with Alt+Shift+P)
```

---

## Default Hotkeys (`Alt` Chords — Spaceman-Compatible)

| Chord | Action |
|---|---|
| `Alt+H / J / K / L` | Focus left / down / up / right (crosses displays) |
| `Alt+Shift+H / J / K / L` | Swap/move tile left / down / up / right (crosses displays) |
| `Alt+Shift+Enter` | **Promote** focused tile to primary slot |
| `Alt+Shift+/` | **Rotate** tiles on active monitor |
| `Alt+Shift+N` | Focus next monitor |
| `Alt+Shift+Space` | Toggle float on focused window |
| `Alt+Ctrl+Space` | **Float & Remember** focused app into `config.toml` |
| `Alt+Shift+F` | Toggle Fullscreen / Monocle layout on current monitor |
| `Alt+/` | Flip root split axis |
| `Alt+-` / `Alt+=` | Shrink / grow focused tile by 50 DIPs |
| `Alt+Shift+B` | Balance focused split |
| `Alt+Shift+R` | Retile all monitors |
| `Alt+Shift+P` | Pause / resume auto-reframing |
| `Alt+Shift+M` | Toggle Dwindle / Columns layout |
| `Ctrl+Alt+S` | Toggle SpaceWin tray control panel |

All hotkeys can be remapped or disabled (`"none"`) under `[hotkeys.bindings]` in `config.toml`. Modifier order and spaces do not matter: `"shift+alt+p" = "none"` disables `Alt+Shift+P`. Two bindings for the same chord are reported as a duplicate binding.

---

## Configuration

SpaceWin creates a commented default config at `%USERPROFILE%\.config\spacewin\config.toml` on first launch and auto-reloads whenever you save edits. A file that does not parse, or has an invalid value, is rejected and the last valid config stays active (shown as a coral banner in the flyout). Keys SpaceWin does not know, such as a misspelt `layuot`, and values outside their range are not errors: they are listed under `warnings` in `spacewin_config get` / `GET /api/v1/config`, as `config_warnings` in status and `spacewin inspect`, in the log, and as an amber banner in the flyout.

Example:

```toml
version = 1

[settings]
layout = "dwindle"             # "dwindle" or "columns"
single_window_max_width = 0    # e.g. 2560 to center a lone window on 4K/ultrawide
auto_pause_fullscreen = true
restore_on_quit = true
show_hud = true

# Embedded AI Agent / MCP / REST / SSE server (loopback-only by default):
agent_mcp_enabled = true
agent_mcp_port = 18439
agent_bind_host = "127.0.0.1"
# agent_remote_token = ""      # Your own Bearer token (or set SPACEWIN_MCP_TOKEN); unset = auto-generated per-user token file
agent_expose_titles = false    # true = agents see window titles (sanitised, as untrusted_title)
# agent_allow_plaintext_remote = false  # true = allow non-Tailscale remote binds (plain HTTP: token readable on the wire)
# The agent_* settings above can only be changed here by hand, never through spacewin_config.

[settings.gaps]
inner = 0
outer = 0

# Optional per-monitor overrides (match friendly name, CCD path, or "Built-in"):
# [[monitors]]
# match = "Built-in"
# layout = "columns"

# Optional window rules (first match wins; overrides built-in defaults):
# [[rules]]
# exe = "spotify.exe"
# action = "float"
#
# [[rules]]
# exe = "discord.exe"
# monitor = "Built-in"
```

---

## CLI & State Paths

- **Config:** `%USERPROFILE%\.config\spacewin\config.toml` (override via `SPACEWIN_CONFIG`; a relative path is taken from the folder SpaceWin starts in)
- **Session:** `%USERPROFILE%\.local\state\spacewin\session.json` (crash/restart-safe split ratios & pre-tiling frames; a saved monitor layout that fails validation is logged and that monitor starts fresh)
- **Log:** `%USERPROFILE%\.local\state\spacewin\spacewin.log` (bounded 2 MiB rotating; panics in either binary are logged here with location and backtrace)
- **Named Pipe IPC:** `\\.\pipe\SpaceWin_v1-<user SID>-<session id>` (one per user and session; only that user in that session can connect, and `spacewin status` prints the exact name as `pipe_name`)
- **Embedded HTTP MCP / REST / SSE:** `http://127.0.0.1:18439` (override via `SPACEWIN_MCP_PORT`, `SPACEWIN_MCP_TOKEN`, `SPACEWIN_MCP_HOST`)
- **HTTP Bearer Token:** `%USERPROFILE%\.local\state\spacewin\agent-token` (auto-generated, user-only ACL; override via `SPACEWIN_MCP_TOKEN_FILE`; not used when `agent_remote_token` / `SPACEWIN_MCP_TOKEN` is set)

```powershell
spacewin inspect [--json]    # Read-only display (CCD) & window classifier audit
spacewin check-conflicts     # Check FancyZones / Snap Assist conflicts
spacewin --mcp               # Run native zero-Python stdio MCP server
spacewin --mcp-config http   # Print MCP client JSON incl. Bearer header (http|stdio|claude|cursor|antigravity|codex|vscode)
spacewin --new-token         # Print a random 64-character token for agent_remote_token (remote access)
spacewin                     # Launch background daemon + tray + embedded MCP (:18439); says so if one already runs
spacewin --paused            # Launch daemon paused (toggle via Alt+Shift+P or tray)
spacewin status | windows | displays | tree
spacewin ui | show-ui | hide-ui
spacewin pause | resume | retile | restore | promote | rotate | quit
spacewin --help              # Show all CLI subcommands
```

---

## Security Model

- **Zero Cloud:** All Win32 management, Named Pipe IPC (`PIPE_REJECT_REMOTE_CLIENTS`), and MCP/REST/SSE traffic stays strictly local on your machine (or reaches your Tailscale tailnet if you opt in; see below).
- **Per-User Named Pipe:** The CLI pipe is named after your user SID and session, grants connect/read/write to your account only (no other account, no extra server instances), and the daemon re-checks each client's user and session before running a command. Clients verify that the pipe is owned by you before sending anything. See [SECURITY.md](SECURITY.md).
- **Loopback-Only by Default:** `127.0.0.1:18439` refuses non-loopback bindings unless `agent_remote_token` (or `SPACEWIN_MCP_TOKEN`) is configured with at least 32 varied characters (`spacewin --new-token` prints one). The server speaks plain HTTP, so a remote bind must also be a Tailscale address (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`), whose traffic WireGuard encrypts; any other address (LAN IP, `0.0.0.0`) needs `agent_allow_plaintext_remote = true`, and the daemon logs a warning that the token then crosses the network readable. A refused bind falls back to `127.0.0.1` and logs why.
- **Remote Brute-Force Backoff:** After 3 wrong Bearer tokens from one non-loopback address, that address is refused with `429 too_many_auth_failures` (and `Retry-After`) for 0.5 s, doubling per further failure up to 5 minutes; a correct token clears it. Loopback peers are not throttled, so one local account cannot lock out another.
- **Audit Trail:** Every agent, REST or pipe command that can change windows, rules or config logs one `audit:` line to `spacewin.log` (transport, client PID and whether it runs as you, tool or verb, and the names of changed settings; never values, titles or tokens). See [SECURITY.md](SECURITY.md).
- **Access Settings Are Hand-Edit Only:** `spacewin_config set` refuses `agent_mcp_enabled`, `agent_mcp_port`, `agent_bind_host`, `agent_remote_token`, `agent_allow_plaintext_remote` and `agent_expose_titles` (`setting_not_agent_writable`), so an agent cannot widen its own exposure or turn the kill switch back on.
- **Authenticated Loopback:** Loopback is shared by every account, session and sandboxed process on the machine, so every route except `GET /.well-known/agent.json` and `GET /openapi.json` requires `Authorization: Bearer <token>`. Without a configured token, SpaceWin generates a random 256-bit per-user token in `%USERPROFILE%\.local\state\spacewin\agent-token` (protected ACL: your account, SYSTEM and Administrators; Medium integrity label with no-read-up). Delete the file and run `spacewin reload` to rotate it.
- **Browser CSRF & DNS-Rebinding Defense:** Every HTTP endpoint requires the `Host` header to name the listener itself (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`, the listener's own IP, or the configured `agent_bind_host`; otherwise `403 host_not_allowed`), rejects requests carrying a browser `Origin:` or `Sec-Fetch-Site:` header (`403 browser_origin_forbidden` / `browser_request_forbidden`), and returns `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
- **Constant-Time Auth, Kill Switch & Secret Redaction:** Bearer tokens are verified in constant time, `agent_mcp_enabled = false` closes the HTTP listening socket entirely (no restart needed; the stdio MCP servers and their Named Pipe / config fallback refuse requests too, and no agent tool can switch it back on; the user's own `spacewin` CLI keeps working), and `spacewin://config` / `GET /api/v1/config` automatically redact secrets.

- **Data Minimisation:** Agent responses carry no window titles (unless `agent_expose_titles = true`), no process IDs and no absolute profile paths; `session.json` is deleted on quit and on Windows logoff when `restore_on_quit = true`. No telemetry.

See [SECURITY.md](SECURITY.md) for the complete security policy.

---

## AI Authorship & Provenance

SpaceWin — including its native Rust Win32 daemon, tray/HUD shell, Named Pipe IPC, embedded Rust MCP/REST/OpenAPI/SSE server, Python MCP bridge, test suite, and documentation — was generated and built by **Gemini 4 Neon (Extra High / XHigh reasoning effort)** in **Google Antigravity**, under the direction, testing, and architectural review of Mischa. Its tiling layout engine adapts the upstream MIT-licensed Dwindle/Columns core from [Spaceman](THIRD_PARTY_LICENSES.md).

---

## Documentation

- [mcp/README.md](mcp/README.md) — Streamable HTTP & stdio MCP setup, 10 tools, 4 resources, 3 prompts, REST/SSE examples, and safety guardrails.
- [skills/spacewin/SKILL.md](skills/spacewin/SKILL.md) — Drop-in portable AI agent skill.
- [llms.txt](llms.txt) — Concise machine-readable index for LLMs and autonomous coding agents.
- [AGENTS.md](AGENTS.md) — Workspace architecture and coding-agent reference.
- [SECURITY.md](SECURITY.md) — Security model and vulnerability disclosure policy.
- [CONTRIBUTING.md](CONTRIBUTING.md) — Build, test, clippy, and contribution guide.

---

## Credits & License

Licensed under the [MIT License](LICENSE).

Portions of `src/core/` (`geometry`, `spacing`, `navigation`, `layout_tree`, `sizing`, `fitting`, `retain`) are vendored and adapted from [`anomalyco/spaceman`](https://github.com/anomalyco/spaceman) by Kit Langton (MIT License). See [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
