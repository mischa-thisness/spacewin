# SpaceWin

[![CI](https://github.com/mischa-thisness/spacewin/actions/workflows/ci.yml/badge.svg)](https://github.com/mischa-thisness/spacewin/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/mischa-thisness/spacewin?style=flat&color=38bdf8)](https://github.com/mischa-thisness/spacewin/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform: Windows 11 x64](https://img.shields.io/badge/Platform-Windows%2011%20x64-0078D4.svg)](#install)

Lean native Windows 11 automatic window reframer written in Rust, powered by vendored MIT layout core modules from [`anomalyco/spaceman`](https://github.com/anomalyco/spaceman) (Dwindle & Columns split tree, per-monitor overrides, 4K/ultrawide single-window centering, learned min-size arbitration, and drag-drop geometry).

<p align="center">
  <img src="docs/tray-flyout.png" alt="SpaceWin native Windows 11 dark tray flyout" width="360" />
</p>
<p align="center">
  <img src="docs/action-hud.png" alt="SpaceWin transient Action HUD pill" width="290" /><br/>
  <sub>Native dark tray control panel (<code>Ctrl+Alt+S</code>) and transient OLED-safe Action HUD pill</sub>
</p>

## Why SpaceWin?

- **Automatic Reframing (unlike manual FancyZones):** New windows automatically split along the focused tile's longer side (`Dwindle`) or join as siblings (`Columns`), and closing, minimizing, or floating any window immediately reflows and re-orients survivors.
- **Zero Custom Virtual Workspaces = Zero Cloaking Bugs:** Built on 100% documented public Win32 + DWM + CCD APIs (`SetWinEventHook`, `DWMWA_EXTENDED_FRAME_BOUNDS`, `BeginDeferWindowPos`, `QueryDisplayConfig`, `RegisterHotKey`). No undocumented COM cloaking, no `SW_HIDE` ghost windows, and no `WH_KEYBOARD_LL` / `WH_MOUSE_LL` low-level hooks.
- **Mouse + Keyboard Hybrid UX:**
  - Drag any tiled window to see a transient translucent drop preview (swap in center, nest along the outer 25% edge, full-height/row display edge dock, or drop onto another monitor).
  - Resize any window edge or corner and sibling tiles reconcile live (~35 Hz async) and commit cleanly on release.
  - Native Windows 11 dark tray flyout on left-click (`Ctrl+Alt+S`) + transient Action HUD pill on keyboard chords (strictly `SW_HIDE` at rest for high-refresh VRR/OLED MPO purity).
- **0.0% Idle CPU & Multi-Monitor / Sleep Resilience:** Event-driven timer disarms completely when idle (0 wakeups/sec), persistent PID process cache, non-blocking cross-DPI settle passes, 1.4 s DisplayPort wake hysteresis + home-monitor auto-return, hardware-stable CCD `monitorDevicePath` tracking (survives virtual/streaming display hotplugs and GPU mode switches), live `config.toml` auto-reload, and crash-safe `session.json` tree/frame persistence.
- **Per-Monitor & Per-App Control:** Respects each display's `MONITORINFO.rcWork` (taskbars and top bars), supports per-monitor `[[monitors]]` layout/gap/centering/ignore overrides, and supports `[[rules]]` float/tile/ignore and monitor-routing rules.

## Install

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
cargo build --release
.\target\release\spacewin.exe inspect          # Read-only display & window audit
.\target\release\spacewin.exe --paused         # Start daemon paused (toggle with Alt+Shift+P)
```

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

All hotkeys can be remapped or disabled (`"none"`) under `[hotkeys.bindings]` in `config.toml`.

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

## CLI & State Paths

- **Config:** `%USERPROFILE%\.config\spacewin\config.toml` (override via `SPACEWIN_CONFIG`)
- **Session:** `%USERPROFILE%\.local\state\spacewin\session.json` (crash/restart-safe split ratios & pre-tiling frames)
- **Log:** `%USERPROFILE%\.local\state\spacewin\spacewin.log` (bounded 2 MiB rotating)
- **IPC:** `\\.\pipe\SpaceWin_v1`

```powershell
spacewin inspect             # Read-only display (CCD) & window classifier audit
spacewin check-conflicts     # Check FancyZones / Snap Assist conflicts
spacewin                     # Launch background daemon + system tray icon
spacewin --paused            # Launch daemon paused (toggle via Alt+Shift+P or tray)
spacewin ui | show-ui | hide-ui
spacewin status | pause | resume | retile | restore | promote | rotate | quit
spacewin --help              # Show all CLI subcommands
```

## Credits & License

Licensed under the [MIT License](LICENSE).

Portions of `src/core/` (`geometry`, `spacing`, `navigation`, `layout_tree`, `sizing`, `fitting`, `retain`) are vendored and adapted from [`anomalyco/spaceman`](https://github.com/anomalyco/spaceman) by Kit Langton (MIT License). See [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
