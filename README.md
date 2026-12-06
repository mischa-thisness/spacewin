<!-- oled-neon:hero:start -->
<p align="center">
  <img src="docs/assets/hero-banner.png" alt="SpaceWin — RUST TILING WINDOW REFRAMER" width="100%" />
</p>
<!-- oled-neon:hero:end -->

# SpaceWin (v0.5.0)

[![CI](https://github.com/mischa-thisness/spacewin/actions/workflows/ci.yml/badge.svg)](https://github.com/mischa-thisness/spacewin/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/mischa-thisness/spacewin?style=flat-square&color=38bdf8)](https://github.com/mischa-thisness/spacewin/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg?style=flat-square)](LICENSE)
[![Platform: Windows 11 x64](https://img.shields.io/badge/Platform-Windows%2011%20x64-0078D4.svg?style=flat-square)](#quick-start)
[![MCP](https://img.shields.io/badge/MCP-Streamable%20HTTP%20%26%20Stdio-6E56CF.svg?style=flat-square)](#ai-agent--mcp-integration)
[![Core](https://img.shields.io/badge/Core-Pure_Rust_Win32_%C2%B7_10_Desktops-8B5CFF?style=flat-square)](#highlights)

Lean, **AI-agent-native** Windows 11 automatic window reframer written in Rust — powered by vendored MIT layout core modules from [`anomalyco/spaceman`](https://github.com/anomalyco/spaceman) (Dwindle & Columns split tree, per-monitor overrides, 4K/ultrawide single-window centering, learned min-size arbitration, and drag-drop geometry) with a **native embedded Streamable HTTP MCP, local REST API v1, OpenAPI 3.1, and real-time SSE server**.

[Highlights](#highlights) · [What Your AI Agent Can Do](#what-your-ai-agent-can-do-example-prompts) · [AI Agent & MCP](#ai-agent--mcp-integration) · [Quick Start](#quick-start) · [Hotkeys](#default-hotkeys-alt-chords--spaceman-compatible) · [Configuration](#configuration) · [Security Model](#security-model) · [Documentation](#documentation)

---

<!-- oled-neon:showcase:start -->
## Visual Showcase

<p align="center">
  <img src="docs/assets/showcase-desktop.png" alt="SpaceWin Visual Showcase" width="100%" />
</p>

<details>
<summary><b>Animated Walkthrough — Workspaces 1–0, Hold-Alt+Shift Overlay &amp; Split Reflow (56 KB WebP)</b></summary>

<p align="center">
  <img src="docs/assets/demo-workspaces.webp" alt="SpaceWin v0.5.0 Workspaces & Hold-Alt+Shift Overlay Demo" width="100%" />
</p>
</details>

<!-- oled-neon:showcase:end -->

---

## Highlights

- **AI-Native / Full MCP Controllability (Zero Dependencies):**
  - **Embedded Streamable HTTP MCP (`http://127.0.0.1:18439/mcp`):** Built natively in Rust directly inside `spacewin-daemon.exe` — connect Antigravity, Cursor, Claude Code, Codex, VS Code, Windsurf, or OpenAI Agents with zero Python or Node install.
  - **Universal Stdio MCP:** Native zero-Python `spacewin.exe --mcp` on Windows + zero-dependency Python 3.9+ stdlib server (`mcp/spacewin_mcp.py`, supporting stdio, `--http`, `--print-config`, and isolated `--self-test`, with Named Pipe & offline `config.toml` fallback).
  - **10 Full Read & Write Tools + 4 Live Resources + 3 Built-In Prompts:** Inspect live displays, windows, and Dwindle/Columns split trees; focus, swap, rotate, promote, float, resize ratios, route across monitors, switch layout modes/gaps, force reframes, pause/resume, and edit `[[rules]]` or `config.toml` live.
  - **Local REST API v1 + OpenAPI 3.1 + Live SSE Events:** `/api/v1/*`, `/openapi.json`, `/.well-known/agent.json`, and `/api/v1/events` real-time state stream, plus repo-root [llms.txt](llms.txt) and portable [skills/spacewin/SKILL.md](skills/spacewin/SKILL.md).
  - **Built-In Security Guardrails:** Loopback-only (`127.0.0.1`) by default, strict browser `Origin:` CSRF/DNS-rebinding rejection (`403`), `Cache-Control: no-store`, optional constant-time Bearer token (`agent_remote_token` / `SPACEWIN_MCP_TOKEN`), master kill switch (`agent_mcp_enabled` -> `503`), and automatic secret redaction.
- **Automatic Reframing (unlike manual FancyZones):** New windows automatically split along the focused tile's longer side (`Dwindle`) or join as siblings (`Columns`), and closing, minimizing, or floating any window immediately reflows and re-orients survivors.
- **Safe Workspaces & Native Windows 11 Virtual Desktops (Zero Ghost Windows):** Built on 100% documented public Win32 + DWM + CCD + COM APIs (`SetWinEventHook`, `DWMWA_EXTENDED_FRAME_BOUNDS`, `BeginDeferWindowPos`, `QueryDisplayConfig`, `RegisterHotKey`, `IVirtualDesktopManager`, `RIDEV_INPUTSINK`). Switching Windows 11 Virtual Desktops (`Win+Ctrl+Left/Right`) preserves independent layout trees per desktop, while Spaceman-style numbered workspaces (`Alt+1..0`, `Alt+Shift+1..0`, `Alt+[`/`]`, `Alt+Shift+Backspace`) park inactive windows safely via `SW_SHOWMINNOACTIVE` (always visible in the taskbar, auto-switching on click, zero `SW_HIDE` ghost windows, zero `WH_KEYBOARD_LL` hooks).
- **Mouse + Keyboard Hybrid UX (Full Spaceman Parity):**
  - **Live-Layout Tray Icon:** Pure-SDF monochrome tray glyph mirroring the active monitor's live split geometry (`15:11` landscape / `11:15` portrait), solid fill in stacked Monocle mode, dimmed `||` bars when paused/game-suppressed, and automatic Windows dark/light taskbar adaptation.
  - **Hold-`Alt+Shift` Window Action Overlay (`[labs] window_overlay`):** Async zero-hook `RIDEV_INPUTSINK` detection (~180 ms hold) shows translucent quick-action cards over every visible window (workspace quick-send pills, Float, Pin, Fullscreen, Swap, Next Monitor) and immediately `SW_HIDE`s on release for OLED VRR purity.
  - **Cross-Relaunch Window Memory (`window-memory.json`):** Remembers per-`(exe, title)` preferred monitor, workspace, floating, and pin state across app restarts via 5-tier exact/fuzzy/frame matching.
  - Drag any tiled window to see a transient translucent drop preview (swap in center, nest along the outer 25% edge, full-height/row display edge dock, or drop onto another monitor).
  - Resize any window edge or corner and sibling tiles reconcile live (~35 Hz async) and commit cleanly on release.
  - Native Windows 11 dark tray flyout on left-click (`Ctrl+Alt+S`) with live workspace strip + transient Action HUD pill (`top`/`bottom` configurable, with live layout glyph) strictly `SW_HIDE` at rest for high-refresh VRR/OLED MPO purity.
  - Stacked **Monocle / Fullscreen**, **Scratchpad** (`Alt+\` / `Alt+Shift+\` via safe `SW_MINIMIZE`), **Pin Always-on-Top** (`Alt+Shift+T` / `action = "pin"`), **Focus Ring & Back-and-Forth** (`Alt+\`` / `Alt+Backspace`), **Recency-Aware Directional Focus**, **Smart `mouse_follows_focus`** (`off` / `display` / `window`), and **`pause_on_builtin_display`**.
- **0.0% Idle CPU & Multi-Monitor / Sleep Resilience:** Event-driven timer disarms completely when idle (0 wakeups/sec), persistent PID process cache, non-blocking cross-DPI settle passes, 1.4 s DisplayPort wake hysteresis + home-monitor auto-return, hardware-stable CCD `monitorDevicePath` tracking (survives virtual/streaming display hotplugs and GPU mode switches), live `config.toml` auto-reload, and crash-safe `session.json` tree/frame persistence.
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
Works with Antigravity, Cursor, Claude Code, Codex, Windsurf, and OpenAI Agents:
```json
{
  "mcpServers": {
    "spacewin": {
      "url": "http://127.0.0.1:18439/mcp"
    }
  }
}
```
For **VS Code** (`.vscode/mcp.json`):
```json
{
  "servers": {
    "spacewin": {
      "type": "http",
      "url": "http://127.0.0.1:18439/mcp"
    }
  }
}
```

**Option B — Stdio MCP (Claude Desktop / Zero-Python Native / Offline Config Fallback):**
- **Windows native (zero Python):**
  ```json
  { "mcpServers": { "spacewin": { "command": "C:\\path\\to\\spacewin.exe", "args": ["--mcp"] } } }
  ```
- **Universal Python 3.9+ stdlib** (proxies live `:18439/mcp`, bridges Named Pipe `\\.\pipe\SpaceWin_v1`, falls back to direct `config.toml` when closed):
  ```json
  { "mcpServers": { "spacewin": { "command": "python", "args": ["C:\\path\\to\\spacewin\\mcp\\spacewin_mcp.py"] } } }
  ```
- **CLI Config Generators:** Run `spacewin.exe --mcp-config [http|stdio|claude|cursor|antigravity|codex|vscode]` or `python mcp/spacewin_mcp.py --print-config <client>`.

### MCP Tools, Resources & Prompts

| Tool | Read-Only | Controls |
|---|---|---|
| `spacewin_status` | Yes | Daemon status, active monitors, layout mode per display, paused state, managed window count, gaps/padding, MCP guardrails |
| `spacewin_list_windows` | Yes | Managed, floating, and visible windows with HWND, title, process, monitor, geometry, tiled/floating state, matched rule |
| `spacewin_layout_tree` | Yes | Live Dwindle/Columns binary/n-ary split tree, weights, ratios, and fitted minimum-size overrides per monitor |
| `spacewin_focus_or_swap` | No | Focus or swap windows directionally (`left`/`right`/`up`/`down`/`next`/`prev`), by HWND/app, focus monitors, or rotate tiles |
| `spacewin_window_action` | No | `float`, `unfloat`, `toggle_float`, `move_to_monitor`, `resize_ratio`, `promote_master`, `toggle_fullscreen`, `close_excluded_check` |
| `spacewin_layout_mode` | No | Switch `dwindle`/`columns`/`toggle` globally or per monitor, `flip_axis`, `equalize` splits, adjust gaps & `single_window_max_width` |
| `spacewin_reframe` | No | Force immediate exact re-tile on `all`, `active`, or named `monitor` (or restore pre-tiling window frames) |
| `spacewin_pause_resume` | No | `pause`, `resume`, `toggle`, or query automatic window reframing |
| `spacewin_rules` | No | `list`, `add_ignore`, `remove_ignore`, `set_float_rule`, `add_rule`, `remove_rule` in `~/.config/spacewin/config.toml` |
| `spacewin_config` | No | `get` (tokens redacted), `set` settings (`single_window_max_width`, gaps, `show_hud`, `agent_mcp_enabled`, etc.), or `reload` |

- **4 Live Resources (`resources/read`):** `spacewin://status`, `spacewin://windows`, `spacewin://displays`, `spacewin://config` *(secrets automatically redacted)*.
- **3 Built-In Prompts (`prompts/get`):** `organize-coding-workspace`, `focus-single-window`, `diagnose-window-rules`.

### Local REST API v1, OpenAPI 3.1 & Real-Time SSE

All tools and live state snapshots are also exposed as standard JSON HTTP endpoints on `http://127.0.0.1:18439`:
- **Discovery & Live Stream:** `GET /.well-known/agent.json`, `GET /openapi.json` (OpenAPI 3.1.0), `GET /api/v1/status`, `GET /api/v1/windows`, `GET /api/v1/displays`, `GET /api/v1/config`, `GET /api/v1/events` (`text/event-stream` SSE).
- **Tool Control (`POST`):** `POST /api/v1/tool/<tool_name>` (e.g., `/api/v1/tool/spacewin_layout_mode`, `/api/v1/tool/spacewin_reframe`).

```bash
# Inspect live daemon & monitor state
curl -s http://127.0.0.1:18439/api/v1/status

# Switch to Columns with 8px inner/outer gaps
curl -s -X POST http://127.0.0.1:18439/api/v1/tool/spacewin_layout_mode \
  -H "Content-Type: application/json" \
  -d '{"mode":"columns","inner_gap":8,"outer_gap":8}'

# Subscribe to real-time layout & state updates (SSE)
curl -N http://127.0.0.1:18439/api/v1/events
```

See [mcp/README.md](mcp/README.md) for full schemas, Bearer token auth, and isolated self-testing (`python mcp/spacewin_mcp.py --self-test`).

---

<!-- oled-neon:arch:start -->
## Architecture & Signal Flow

<p align="center">
  <img src="docs/assets/architecture.png" alt="SpaceWin Architecture & Signal Flow" width="100%" />
</p>
<!-- oled-neon:arch:end -->

---

## Repository Layout

```text
spacewin/
├── src/
│   ├── main.rs                    # spacewin.exe CLI, Named Pipe client & native --mcp stdio runner
│   ├── bin/spacewin-daemon.rs     # spacewin-daemon.exe GUI tray daemon host
│   ├── agent_server.rs            # Embedded zero-dep Streamable HTTP MCP, REST v1, OpenAPI 3.1 & SSE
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
│   └── install-task.ps1           # Optional zero-UAC elevated logon task (\SpaceWin-Tray)
├── docs/                          # UI screenshots (tray-flyout.png, action-hud.png)
├── llms.txt                       # Machine-readable AI discovery index
├── AGENTS.md                      # Coding-agent & contributor orientation
├── SECURITY.md                    # Security architecture & disclosure policy
├── CONTRIBUTING.md                # Contributor build & PR verification guide
└── LICENSE                        # MIT License
```

---

## Quick Start

### Download Prebuilt Binary (Fastest)

1. Download the latest `spacewin-v*-x86_64-pc-windows-msvc.zip` (~1 MB) from [**GitHub Releases**](https://github.com/mischa-thisness/spacewin/releases/latest) (SHA-256 checksums included).
2. Extract `spacewin.exe` and `spacewin-daemon.exe` into the same folder (and optionally add that folder to your user `PATH`).
3. Check for FancyZones / Snap Assist conflicts and launch:

```powershell
.\spacewin.exe check-conflicts   # Recommended: disable FancyZones or Win11 Snap Assist if active
.\spacewin.exe --paused          # Start paused first (press Alt+Shift+P or click the tray icon to enable)
```

> **Note:** Prebuilt release binaries are currently unsigned, so Windows SmartScreen may prompt once on first run (`More info -> Run anyway`). Building locally from source below avoids SmartScreen entirely.

### Build from Source

**Requirements:** Windows 11 (x64) and [Rust 1.85+](https://rustup.rs/) (MSVC toolchain).

```powershell
git clone https://github.com/mischa-thisness/spacewin.git
cd spacewin

# Run tests, build release binaries, and stage publish\spacewin.exe + publish\spacewin-daemon.exe
.\scripts\deploy.ps1 -Launch

# Optional: register HKCU Run login startup
.\scripts\deploy.ps1 -InstallStartup -Launch

# Optional (from an elevated PowerShell): register a zero-UAC elevated logon task
# so SpaceWin can also tile Admin/elevated windows while accepting normal CLI IPC
.\scripts\install-task.ps1 -StartNow
```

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
| `Alt+1..9, Alt+0` | Switch numbered workspace (`1..5` Primary, `6..0` Secondary in Spaceman mode) |
| `Alt+Shift+1..9, 0` | Send focused window to workspace `1..10` |
| `Alt+[` / `Alt+]` | Step to previous / next workspace on active monitor |
| `Alt+Shift+Backspace` | **Workspace Back-and-Forth** on active monitor |
| `Hold Alt+Shift` | Show **Window Action Overlay** cards over visible windows (send WS, Float, Pin, Full, Swap, Mon) |
| `Alt+H / J / K / L` | Focus left / down / up / right (recency-aware, crosses displays, steps stack in Monocle) |
| ``Alt+` `` / ``Alt+Shift+` `` | Cycle focus **next / prev** through tiles & floating windows on active monitor |
| `Alt+Backspace` | **Focus Back-and-Forth** (jump back to previously focused window) |
| `Alt+Shift+H / J / K / L` | Swap/move tile left / down / up / right (crosses displays) |
| `Alt+Shift+Enter` | **Promote** focused tile to primary slot |
| `Alt+Shift+/` | **Rotate** tiles on active monitor |
| `Alt+Shift+N` | Focus next monitor |
| `Alt+Shift+Space` | Toggle float on focused window |
| `Alt+Ctrl+Space` | **Float & Remember** focused app into `config.toml` |
| `Alt+Shift+T` | **Pin / Unpin** floating window always-on-top (`HWND_TOPMOST`) |
| `Alt+\` / `Alt+Shift+\` | **Scratchpad** toggle (summon/stash) / mark focused window |
| `Alt+Shift+F` | Toggle stacked **Monocle / Fullscreen** layout on current monitor |
| `Alt+/` | Flip root split axis |
| `Alt+-` / `Alt+=` | Shrink / grow focused tile by 50 DIPs |
| `Alt+Shift+B` | Balance focused split |
| `Alt+Shift+R` | Retile all monitors |
| `Alt+Shift+P` | Pause / resume auto-reframing |
| `Alt+Shift+M` | Toggle Dwindle / Columns layout |
| `Ctrl+Alt+S` | Toggle SpaceWin tray control panel |

All hotkeys can be remapped or disabled (`"none"`) under `[hotkeys.bindings]` in `config.toml`.

---

## Configuration

SpaceWin creates a commented default config at `%USERPROFILE%\.config\spacewin\config.toml` on first launch and auto-reloads whenever you save edits:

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
# agent_remote_token = ""      # Optional Bearer token (or set SPACEWIN_MCP_TOKEN)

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

- **Config:** `%USERPROFILE%\.config\spacewin\config.toml` (override via `SPACEWIN_CONFIG`)
- **Session:** `%USERPROFILE%\.local\state\spacewin\session.json` (crash/restart-safe split ratios & pre-tiling frames)
- **Log:** `%USERPROFILE%\.local\state\spacewin\spacewin.log` (bounded 2 MiB rotating)
- **Named Pipe IPC:** `\\.\pipe\SpaceWin_v1`
- **Embedded HTTP MCP / REST / SSE:** `http://127.0.0.1:18439` (override via `SPACEWIN_MCP_PORT`, `SPACEWIN_MCP_TOKEN`, `SPACEWIN_MCP_HOST`)

```powershell
spacewin inspect [--json]    # Read-only display (CCD) & window classifier audit
spacewin check-conflicts     # Check FancyZones / Snap Assist conflicts
spacewin --mcp               # Run native zero-Python stdio MCP server
spacewin --mcp-config http   # Print MCP client JSON (http|stdio|claude|cursor|antigravity|codex|vscode)
spacewin                     # Launch background daemon + tray + embedded MCP (:18439)
spacewin --paused            # Launch daemon paused (toggle via Alt+Shift+P or tray)
spacewin status | windows | displays | tree
spacewin ui | show-ui | hide-ui
spacewin pause | resume | retile | restore | promote | rotate | quit
spacewin --help              # Show all CLI subcommands
```

---

## Security Model

- **Strict Loopback & Named-Pipe Boundary:** All Win32 management, Named Pipe IPC (`PIPE_REJECT_REMOTE_CLIENTS`), and MCP/REST/SSE traffic binds to loopback (`127.0.0.1:18439`) by default (or authenticated private LAN/Tailscale only when explicitly opted in).
- **Loopback-Only by Default:** `127.0.0.1:18439` refuses non-loopback bindings unless `agent_remote_token` (or `SPACEWIN_MCP_TOKEN`) is configured.
- **Browser CSRF & DNS-Rebinding Defense:** Every HTTP endpoint rejects requests carrying a browser `Origin:` header (`403 browser_origin_forbidden`) and returns `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
- **Constant-Time Auth, Kill Switch & Secret Redaction:** Optional Bearer tokens are verified in constant time, `agent_mcp_enabled = false` immediately disables `/mcp` and `/api/v1/*` (`503`), and `spacewin://config` / `GET /api/v1/config` automatically redact secrets.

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
- [CHANGELOG.md](CHANGELOG.md) — Release history and notable changes.
- [SECURITY.md](SECURITY.md) — Security model and vulnerability disclosure policy.
- [CONTRIBUTING.md](CONTRIBUTING.md) — Build, test, clippy, and contribution guide.

---

## Credits & License

Licensed under the [MIT License](LICENSE).

Portions of `src/core/` (`geometry`, `spacing`, `navigation`, `layout_tree`, `sizing`, `fitting`, `retain`) are vendored and adapted from [`anomalyco/spaceman`](https://github.com/anomalyco/spaceman) by Kit Langton (MIT License). See [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
