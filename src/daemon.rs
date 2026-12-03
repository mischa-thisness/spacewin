//! Win32 hidden top-level message window, true 0%-idle event-driven loop, tray menu & flyout,
//! transient OLED-safe Action HUD, live config watcher, power & hotkey host.

use std::cell::RefCell;
use std::mem::size_of;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::{
    POWERBROADCAST_SETTING, RegisterPowerSettingNotification, UnregisterPowerSettingNotification,
};
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, KillTimer, MSG, PBT_POWERSETTINGCHANGE, PostQuitMessage, RegisterClassExW,
    RegisterWindowMessageW, SW_SHOWNORMAL, SetTimer, TranslateMessage, WM_CONTEXTMENU, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ENDSESSION, WM_HOTKEY, WM_INPUT, WM_LBUTTONUP,
    WM_POWERBROADCAST, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSEXW,
    WS_POPUP,
};

use crate::agent_server::{
    AgentDaemonOp, DaemonAgentHandle, WM_AGENT_WAKE, spawn_daemon_agent_server,
};
use crate::config::{self, Config};
use crate::core::window_overlay::{HoldChange, HoldModifiers, OverlayHold};
use crate::engine::{CommandReply, Engine, FlyoutSnapshot, HudNotice, UiCommand};
use crate::sw_log;
use crate::win32::config_watch::{WM_CONFIG_CHANGED, spawn_config_watcher};
use crate::win32::events::{WM_WINEVENT_WAKE, WinEventHooks, drain_win_events};
use crate::win32::flyout::{FlyoutAction, FlyoutTab, FlyoutWindow, WM_FLYOUT_ACTION};
use crate::win32::hotkeys::HotkeyRegistry;
use crate::win32::hud::{ActionHud, HudTone};
use crate::win32::ipc::{IpcRequest, SingleInstanceGuard, WM_IPC_WAKE, spawn_ipc_server};
use crate::win32::overlay::{
    WM_OVERLAY_ACTION, WindowOverlayManager, drain_overlay_actions, is_alt_or_shift_vk,
    parse_raw_keyboard_input, register_raw_keyboard_sink, sample_hold_modifiers,
    unregister_raw_keyboard_sink,
};
use crate::win32::preview::PreviewOverlay;
use crate::win32::tray::{
    CMD_LAYOUT_COLUMNS, CMD_LAYOUT_DWINDLE, CMD_OPEN_CONFIG, CMD_OPEN_LOG, CMD_OPEN_PANEL,
    CMD_QUIT, CMD_RELOAD_CONFIG, CMD_RESTORE, CMD_RETILE, CMD_SCRATCHPAD_TOGGLE, CMD_TOGGLE_PAUSE,
    TrayIcon, WM_TRAY_ICON, allow_uipi_message, show_context_menu,
};

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID {
    data1: 0x6fe6_9556,
    data2: 0x704a,
    data3: 0x47a0,
    data4: [0x8f, 0x24, 0xc2, 0x8d, 0x93, 0x6f, 0xda, 0x47],
};

const TIMER_TICK_ID: usize = 1;
const NOTICE_TTL: Duration = Duration::from_secs(4);

struct DaemonState {
    hwnd: HWND,
    engine: Engine,
    preview: PreviewOverlay,
    flyout: FlyoutWindow,
    hud: ActionHud,
    overlay: WindowOverlayManager,
    overlay_hold: OverlayHold,
    raw_input_registered: bool,
    hotkeys: HotkeyRegistry,
    hotkey_count: usize,
    hotkey_conflicts: usize,
    hotkey_warnings: Vec<String>,
    config_error: Option<String>,
    tray: Option<TrayIcon>,
    ipc_rx: Receiver<IpcRequest>,
    agent: DaemonAgentHandle,
    taskbar_created_msg: u32,
    timer_armed: bool,
    flyout_notice: Option<(String, Instant)>,
}

thread_local! {
    static DAEMON: RefCell<Option<DaemonState>> = const { RefCell::new(None) };
}

pub fn run_daemon(config: Config, start_paused: bool, enable_tray: bool) -> Result<(), String> {
    let _guard = SingleInstanceGuard::acquire()?;

    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name: Vec<u16> = "SpaceWinDaemonHost\0".encode_utf16().collect();
    let taskbar_msg_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: 0,
        lpfnWndProc: Some(daemon_wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: std::ptr::null_mut(),
    };
    unsafe {
        let _ = RegisterClassExW(&wc);
    }

    // Hidden TOP-LEVEL window (NOT HWND_MESSAGE!) so WM_DISPLAYCHANGE, WM_DPICHANGED,
    // WM_SETTINGCHANGE, WM_POWERBROADCAST, TaskbarCreated, and WM_ENDSESSION are delivered.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err("failed to create SpaceWin hidden top-level host window".into());
    }

    // Allow Medium-IL Explorer shell broadcasts through UIPI when \SpaceWin-Tray runs elevated.
    allow_uipi_message(hwnd, taskbar_created_msg);
    allow_uipi_message(hwnd, WM_TRAY_ICON);

    let power_notify = unsafe {
        RegisterPowerSettingNotification(
            hwnd,
            &GUID_CONSOLE_DISPLAY_STATE,
            DEVICE_NOTIFY_WINDOW_HANDLE,
        )
    };

    let _hooks = WinEventHooks::install(hwnd)?;
    let preview = PreviewOverlay::new()?;
    let flyout = FlyoutWindow::new(hwnd)?;
    let hud = ActionHud::new()?;
    let overlay = WindowOverlayManager::new(hwnd)?;
    let raw_input_registered = config.labs.window_overlay && register_raw_keyboard_sink(hwnd);
    let mut hotkeys = HotkeyRegistry::default();
    let bindings = config.resolved_hotkeys();
    let (reg_ok, reg_errs) = hotkeys.register_all(hwnd, &bindings);
    let hotkey_conflicts = reg_errs.len();
    sw_log!(
        "registered {reg_ok} global hotkeys ({hotkey_conflicts} conflicts, overlay_sink={raw_input_registered})"
    );
    for err in &reg_errs {
        sw_log!("hotkey warning: {err}");
    }

    let layout = config.settings.layout;
    let tray = enable_tray.then(|| TrayIcon::new(hwnd, start_paused, layout));
    let ipc_rx = spawn_ipc_server(hwnd);
    let agent = spawn_daemon_agent_server(hwnd, &config);
    spawn_config_watcher(hwnd, config::config_path());
    let engine = Engine::new(config, start_paused);

    DAEMON.with(|slot| {
        let mut state = DaemonState {
            hwnd,
            engine,
            preview,
            flyout,
            hud,
            overlay,
            overlay_hold: OverlayHold::new(),
            raw_input_registered,
            hotkeys,
            hotkey_count: reg_ok,
            hotkey_conflicts,
            hotkey_warnings: reg_errs,
            config_error: None,
            tray,
            ipc_rx,
            agent,
            taskbar_created_msg,
            timer_armed: false,
            flyout_notice: None,
        };
        sync_timer_and_tray(&mut state);
        *slot.borrow_mut() = Some(state);
    });

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    while unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Clean teardown
    DAEMON.with(|slot| {
        if let Some(mut state) = slot.borrow_mut().take() {
            state.agent.shutdown();
            state.flyout.hide();
            state.hud.hide();
            state.overlay.hide();
            state.preview.hide();
            if state.raw_input_registered {
                unregister_raw_keyboard_sink();
            }
            state.hotkeys.unregister_all(state.hwnd);
            drop(state.tray);
            drop(state.flyout);
            drop(state.hud);
            drop(state.overlay);
        }
    });

    unsafe {
        let _ = KillTimer(hwnd, TIMER_TICK_ID);
        if power_notify != 0 {
            let _ = UnregisterPowerSettingNotification(power_notify);
        }
        let _ = DestroyWindow(hwnd);
    }
    sw_log!("SpaceWin daemon exited cleanly");
    Ok(())
}

unsafe extern "system" fn daemon_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // Handle right-click tray menu OUTSIDE the DAEMON RefCell borrow so the modal menu loop
    // never blocks incoming WinEvents, timers, or IPC calls.
    if msg == WM_TRAY_ICON {
        let ev = (lparam & 0xFFFF) as u32;
        if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
            let menu_args = DAEMON.with(|slot| {
                let Ok(mut guard) = slot.try_borrow_mut() else {
                    return None;
                };
                let state = guard.as_mut()?;
                state.flyout.hide();
                Some((
                    state.hwnd,
                    state.engine.paused,
                    state.engine.config.settings.layout,
                    state.engine.tiled_count(),
                    state.engine.scratchpad_count(),
                ))
            });
            if let Some((host_hwnd, paused, layout, tiled_count, scratchpad_count)) = menu_args {
                let cmd_id = show_context_menu(host_hwnd, paused, layout, tiled_count, scratchpad_count);
                if cmd_id != 0 {
                    DAEMON.with(|slot| {
                        if let Ok(mut guard) = slot.try_borrow_mut()
                            && let Some(state) = guard.as_mut()
                        {
                            handle_tray_menu_command(state, cmd_id);
                        }
                    });
                }
            }
            return 0;
        }
    }

    let handled = DAEMON.with(|slot| {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            return false;
        };
        let Some(state) = guard.as_mut() else {
            return false;
        };

        if msg == state.taskbar_created_msg && state.taskbar_created_msg != 0 {
            let visual = state.engine.tray_visual();
            if let Some(tray) = state.tray.as_mut() {
                tray.add_or_restore(&visual);
            }
            return true;
        }

        match msg {
            WM_WINEVENT_WAKE => {
                let events = drain_win_events();
                state.engine.handle_win_events(events, &mut state.preview);
                state.agent.bump_state();
                sync_timer_and_tray(state);
                true
            }
            WM_INPUT => {
                if state.engine.config.labs.window_overlay {
                    if let Some((vk, is_down)) = parse_raw_keyboard_input(lparam) {
                        if is_down && !is_alt_or_shift_vk(vk) {
                            if state.overlay_hold.interrupt() == Some(HoldChange::Hide) {
                                state.overlay.hide();
                            }
                        } else {
                            sample_overlay_hold(state);
                        }
                        sync_timer_and_tray(state);
                    }
                }
                true
            }
            WM_OVERLAY_ACTION => {
                for action in drain_overlay_actions() {
                    let reply = state.engine.execute_overlay_action(action);
                    handle_reply_side_effects(state, &reply, false);
                }
                if state.overlay_hold.is_shown() {
                    let cards = state.engine.overlay_cards_snapshot();
                    state.overlay.show(&cards);
                }
                sync_timer_and_tray(state);
                true
            }
            WM_TIMER if wparam == TIMER_TICK_ID => {
                let events = drain_win_events();
                state.engine.handle_win_events(events, &mut state.preview);
                state.engine.tick(&mut state.preview);
                state.hud.poll_expire();
                if !state.overlay_hold.is_idle() {
                    sample_overlay_hold(state);
                }
                if state.flyout.is_visible() {
                    let expired = state
                        .flyout_notice
                        .as_ref()
                        .is_some_and(|(_, at)| at.elapsed() >= NOTICE_TTL);
                    if expired {
                        state.flyout_notice = None;
                        refresh_visible_flyout(state);
                    }
                }
                sync_timer_and_tray(state);
                true
            }
            WM_HOTKEY => {
                if state.overlay_hold.interrupt() == Some(HoldChange::Hide) {
                    state.overlay.hide();
                }
                let id = wparam as i32;
                if let Some(cmd) = state.hotkeys.command_for(id).map(str::to_owned) {
                    let reply = state.engine.execute_command(&cmd, &mut state.preview);
                    handle_reply_side_effects(state, &reply, true);
                }
                true
            }
            WM_IPC_WAKE => {
                while let Ok(req) = state.ipc_rx.try_recv() {
                    let trimmed = req.command.trim();
                    if trimmed.eq_ignore_ascii_case("hud-test") {
                        let (wa, dpi, mon) = state.engine.active_display_for_hud();
                        let glyph = state.engine.hud_layout_glyph();
                        state.hud.show(
                            wa,
                            dpi,
                            state.engine.config.settings.hud_position,
                            concat!("SpaceWin v", env!("CARGO_PKG_VERSION")),
                            Some(&format!("{} · {mon}", state.engine.config.settings.layout.as_str())),
                            HudTone::Sky,
                            &glyph,
                        );
                        sync_timer_and_tray(state);
                        let resp = serde_json::json!({
                            "ok": true,
                            "message": "hud shown",
                            "data": { "hud_hwnd": state.hud.hwnd_u32() }
                        })
                        .to_string();
                        let _ = req.reply.send(resp);
                        continue;
                    }

                    let mut reply = state.engine.execute_command(trimmed, &mut state.preview);
                    if trimmed.eq_ignore_ascii_case("status")
                        && let Some(serde_json::Value::Object(ref mut map)) = reply.data
                    {
                        map.insert(
                            "flyout_hwnd".into(),
                            serde_json::json!(state.flyout.hwnd_u32()),
                        );
                        map.insert(
                            "flyout_visible".into(),
                            serde_json::json!(state.flyout.is_visible()),
                        );
                        map.insert("hud_hwnd".into(), serde_json::json!(state.hud.hwnd_u32()));
                        map.insert(
                            "hud_visible".into(),
                            serde_json::json!(state.hud.is_visible()),
                        );
                        map.insert(
                            "overlay_visible".into(),
                            serde_json::json!(state.overlay.is_visible()),
                        );
                        map.insert(
                            "raw_input_overlay_sink".into(),
                            serde_json::json!(state.raw_input_registered),
                        );
                        map.insert(
                            "timer_idle".into(),
                            serde_json::json!(!state.timer_armed),
                        );
                        map.insert(
                            "hotkey_conflicts".into(),
                            serde_json::json!(state.hotkey_conflicts),
                        );
                        map.insert(
                            "mcp_addr".into(),
                            serde_json::json!(state.agent.bound_addr().map(|a| a.to_string())),
                        );
                        let anchor = state.tray.as_ref().and_then(TrayIcon::try_anchor_point);
                        map.insert("tray_anchor".into(), serde_json::json!(anchor));
                    }
                    let json = serde_json::to_string(&reply)
                        .unwrap_or_else(|_| "{\"ok\":false,\"message\":\"serialize error\"}".into());
                    let _ = req.reply.send(json);
                    handle_reply_side_effects(state, &reply, true);
                }
                true
            }
            WM_AGENT_WAKE => {
                while let Ok(req) = state.agent.rx.try_recv() {
                    let (ok, payload, reload_hotkeys) = match req.op {
                        AgentDaemonOp::Tool { name, args } => {
                            let (ok, val, reload_hk) =
                                state.engine.execute_agent_tool(&name, &args, &mut state.preview);
                            if matches!(
                                name.as_str(),
                                "spacewin_config" | "spacewin_rules" | "spacewin_layout_mode"
                            ) {
                                state.agent.update_guardrails(&state.engine.config);
                            } else {
                                state.agent.bump_state();
                            }
                            (ok, val, reload_hk)
                        }
                        AgentDaemonOp::Resource { uri } => match uri.as_str() {
                            "spacewin://status" => (true, state.engine.agent_status_json(), false),
                            "spacewin://windows" => (
                                true,
                                state.engine.agent_windows_json(None, None, None, false),
                                false,
                            ),
                            "spacewin://displays" => {
                                (true, state.engine.agent_displays_json(), false)
                            }
                            "spacewin://config" => {
                                (true, state.engine.config.redacted_json(), false)
                            }
                            other => (
                                false,
                                serde_json::json!({ "ok": false, "error": format!("unknown resource {other:?}") }),
                                false,
                            ),
                        },
                        AgentDaemonOp::StatusSnapshot => {
                            (true, state.engine.agent_status_json(), false)
                        }
                    };
                    let _ = req.reply.send((ok, payload));
                    if reload_hotkeys {
                        reload_hotkeys_and_overlay_sink(state);
                    }
                    refresh_visible_flyout(state);
                    sync_timer_and_tray(state);
                }
                true
            }
            WM_CONFIG_CHANGED => {
                sw_log!("config.toml modified externally; auto-reloading");
                let reply = state.engine.execute_command("reload", &mut state.preview);
                if reply.ok {
                    state.config_error = None;
                    state.agent.update_guardrails(&state.engine.config);
                    set_flyout_notice(state, "Auto-reloaded config.toml");
                } else {
                    sw_log!("config.toml auto-reload failed (kept previous valid config): {}", reply.message);
                    state.config_error = Some(reply.message.clone());
                    set_flyout_notice(state, "Config error (kept last valid)");
                }
                handle_reply_side_effects(state, &reply, true);
                true
            }
            WM_FLYOUT_ACTION => {
                let actions = state.flyout.drain_actions();
                for action in actions {
                    handle_flyout_action(state, action);
                }
                sync_timer_and_tray(state);
                true
            }
            WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE => {
                if msg == WM_SETTINGCHANGE
                    && let Some(tray) = state.tray.as_mut()
                {
                    tray.refresh_theme();
                }
                state.engine.on_display_topology_change(&mut state.preview);
                refresh_visible_flyout(state);
                sync_timer_and_tray(state);
                true
            }
            WM_POWERBROADCAST if wparam as u32 == PBT_POWERSETTINGCHANGE => {
                if lparam != 0 {
                    let pbs = unsafe { &*(lparam as *const POWERBROADCAST_SETTING) };
                    if guid_eq(&pbs.PowerSetting, &GUID_CONSOLE_DISPLAY_STATE)
                        && pbs.DataLength >= 4
                    {
                        // SAFETY: Win32 guarantees `DataLength` bytes follow `POWERBROADCAST_SETTING.Data`.
                        let val =
                            unsafe { std::ptr::read_unaligned(pbs.Data.as_ptr().cast::<u32>()) };
                        if val == 0 {
                            state.flyout.hide();
                            state.hud.hide();
                        }
                        state
                            .engine
                            .on_display_sleep_state(val == 0, &mut state.preview);
                        sync_timer_and_tray(state);
                    }
                }
                true
            }
            WM_TRAY_ICON => {
                let ev = (lparam & 0xFFFF) as u32;
                if ev == WM_LBUTTONUP {
                    let anchor = state.tray.as_ref().and_then(TrayIcon::try_anchor_point);
                    let snap = make_flyout_snapshot(state);
                    state.flyout.toggle(anchor, snap);
                    sync_timer_and_tray(state);
                }
                true
            }
            WM_QUERYENDSESSION => {
                state.flyout.hide();
                state.hud.hide();
                state.preview.hide();
                true
            }
            WM_ENDSESSION => {
                if wparam != 0 {
                    state.flyout.hide();
                    state.hud.hide();
                    if state.engine.config.settings.restore_on_quit {
                        let _ = state.engine.restore_original_frames();
                    } else {
                        state.engine.flush_session();
                    }
                    unsafe {
                        PostQuitMessage(0);
                    }
                }
                true
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                true
            }
            _ => false,
        }
    });

    if msg == WM_QUERYENDSESSION {
        return 1;
    }
    if handled {
        0
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

fn make_flyout_snapshot(state: &mut DaemonState) -> FlyoutSnapshot {
    let notice = state
        .flyout_notice
        .as_ref()
        .filter(|(_, at)| at.elapsed() < NOTICE_TTL)
        .map(|(msg, _)| msg.clone());
    state.engine.flyout_snapshot(
        state.hotkey_count,
        state.hotkey_conflicts,
        state.hotkey_warnings.clone(),
        state.config_error.clone(),
        notice,
    )
}

fn set_flyout_notice(state: &mut DaemonState, msg: impl Into<String>) {
    state.flyout_notice = Some((msg.into(), Instant::now()));
}

fn refresh_visible_flyout(state: &mut DaemonState) {
    if state.flyout.is_visible() {
        let snap = make_flyout_snapshot(state);
        state.flyout.update_snapshot(snap);
    }
}

fn show_hud_notice(state: &mut DaemonState, notice: &HudNotice) {
    if !state.engine.config.settings.show_hud {
        return;
    }
    let (wa, dpi, _) = state.engine.active_display_for_hud();
    state.hud.show(
        wa,
        dpi,
        state.engine.config.settings.hud_position,
        &notice.title,
        notice.subtitle.as_deref(),
        notice.tone,
        &notice.glyph,
    );
}

fn handle_flyout_action(state: &mut DaemonState, action: FlyoutAction) {
    match action {
        FlyoutAction::TogglePause => {
            let reply = state
                .engine
                .execute_command("toggle-pause", &mut state.preview);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::SetLayout(mode) => {
            let msg = state.engine.set_layout_and_persist(mode);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::AdjustInnerGap(delta) => {
            let msg = state.engine.adjust_inner_gap(delta);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::AdjustOuterGap(delta) => {
            let msg = state.engine.adjust_outer_gap(delta);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::SetSingleMaxWidth(width) => {
            let msg = state.engine.set_single_window_max_width(width);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleAutoPauseFullscreen => {
            let msg = state.engine.toggle_auto_pause_fullscreen();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleRestoreOnQuit => {
            let msg = state.engine.toggle_restore_on_quit();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleFocusFollowsMouse => {
            let msg = state.engine.toggle_focus_follows_mouse();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleShowHud => {
            let msg = state.engine.toggle_show_hud();
            if !state.engine.config.settings.show_hud {
                state.hud.hide();
            }
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleHudPosition => {
            let msg = state.engine.toggle_hud_position();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::SwitchWorkspace(ws) => {
            let reply = state.engine.cmd_workspace_switch(ws);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::CycleWorkspaceMode => {
            let (msg, reload_hk) = state.engine.cycle_workspace_mode();
            if reload_hk {
                reload_hotkeys_and_overlay_sink(state);
            }
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleWindowMemory => {
            let msg = state.engine.toggle_window_memory();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleWindowOverlay => {
            let (msg, _on) = state.engine.toggle_window_overlay();
            sync_overlay_sink(state);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleRecentFocus => {
            let msg = state.engine.toggle_recent_focus();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::CycleMouseFollowsFocus => {
            let msg = state.engine.cycle_mouse_follows_focus();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::TogglePauseOnBuiltin => {
            let msg = state.engine.toggle_pause_on_builtin();
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ScratchpadToggle => {
            let reply = state.engine.cmd_scratchpad_toggle();
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::TogglePinWindow(hwnd) => {
            let reply = state.engine.toggle_pin_hwnd(hwnd);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::CycleMonitorLayout(match_key, cur) => {
            let msg = state.engine.cycle_monitor_layout(&match_key, cur);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::ToggleMonitorIgnore(match_key, currently_ignored) => {
            let msg = state
                .engine
                .toggle_monitor_ignore(&match_key, currently_ignored);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::RemoveUserRule(idx) => {
            let msg = state.engine.remove_user_rule(idx);
            set_flyout_notice(state, msg);
            refresh_visible_flyout(state);
        }
        FlyoutAction::Retile => {
            let reply = state.engine.execute_command("retile", &mut state.preview);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::Restore => {
            let reply = state.engine.execute_command("restore", &mut state.preview);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::Balance => {
            let reply = state.engine.execute_command("balance", &mut state.preview);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::FlipAxis => {
            let reply = state
                .engine
                .execute_command("flip-axis", &mut state.preview);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::FocusWindow(hwnd) => {
            let _ = state.engine.focus_specific_hwnd(hwnd);
        }
        FlyoutAction::ToggleFloatWindow(hwnd) => {
            let reply = state.engine.toggle_float_hwnd(hwnd);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::FloatRememberWindow(hwnd) => {
            let reply = state.engine.float_and_remember_hwnd(hwnd);
            set_flyout_notice(state, reply.message.clone());
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::Refresh => {
            set_flyout_notice(state, "Refreshed");
            refresh_visible_flyout(state);
        }
        FlyoutAction::OpenConfig => {
            let p = config::config_path();
            let _ = config::ensure_default_config(&p);
            open_shell_path(&p.to_string_lossy());
        }
        FlyoutAction::ReloadConfig => {
            let reply = state.engine.execute_command("reload", &mut state.preview);
            if reply.ok {
                state.config_error = None;
                set_flyout_notice(state, "Reloaded config.toml");
            } else {
                state.config_error = Some(reply.message.clone());
                set_flyout_notice(state, "Config error");
            }
            handle_reply_side_effects(state, &reply, false);
        }
        FlyoutAction::OpenLog => {
            let p = config::log_path();
            open_shell_path(&p.to_string_lossy());
        }
        FlyoutAction::Quit => {
            let reply = state.engine.execute_command("quit", &mut state.preview);
            handle_reply_side_effects(state, &reply, false);
        }
    }
}

fn handle_tray_menu_command(state: &mut DaemonState, cmd_id: u32) {
    match cmd_id {
        CMD_OPEN_PANEL => {
            let anchor = state.tray.as_ref().and_then(TrayIcon::try_anchor_point);
            let snap = make_flyout_snapshot(state);
            state.flyout.show(anchor, snap);
            sync_timer_and_tray(state);
            return;
        }
        CMD_LAYOUT_DWINDLE => {
            let msg = state
                .engine
                .set_layout_and_persist(crate::core::LayoutMode::Dwindle);
            set_flyout_notice(state, msg);
            sync_timer_and_tray(state);
            return;
        }
        CMD_LAYOUT_COLUMNS => {
            let msg = state
                .engine
                .set_layout_and_persist(crate::core::LayoutMode::Columns);
            set_flyout_notice(state, msg);
            sync_timer_and_tray(state);
            return;
        }
        _ => {}
    }

    let cmd = match cmd_id {
        CMD_TOGGLE_PAUSE => Some("toggle-pause"),
        CMD_SCRATCHPAD_TOGGLE => Some("scratchpad toggle"),
        CMD_RETILE => Some("retile"),
        CMD_RESTORE => Some("restore"),
        CMD_RELOAD_CONFIG => Some("reload"),
        CMD_QUIT => Some("quit"),
        CMD_OPEN_CONFIG => {
            let p = config::config_path();
            let _ = config::ensure_default_config(&p);
            open_shell_path(&p.to_string_lossy());
            None
        }
        CMD_OPEN_LOG => {
            let p = config::log_path();
            open_shell_path(&p.to_string_lossy());
            None
        }
        _ => None,
    };
    if let Some(c) = cmd {
        let reply = state.engine.execute_command(c, &mut state.preview);
        handle_reply_side_effects(state, &reply, true);
    }
}

fn handle_reply_side_effects(state: &mut DaemonState, reply: &CommandReply, allow_hud: bool) {
    if reply.reload_hotkeys {
        reload_hotkeys_and_overlay_sink(state);
        state.agent.update_guardrails(&state.engine.config);
        sw_log!("reloaded {} hotkeys ({} conflicts)", state.hotkey_count, state.hotkey_conflicts);
    } else {
        state.agent.bump_state();
    }

    if allow_hud
        && let Some(hud_notice) = reply.hud.as_ref()
    {
        show_hud_notice(state, hud_notice);
    }

    if let Some(ui_cmd) = reply.ui_command {
        let anchor = state.tray.as_ref().and_then(TrayIcon::try_anchor_point);
        match ui_cmd {
            UiCommand::Toggle => {
                let snap = make_flyout_snapshot(state);
                state.flyout.toggle(anchor, snap);
            }
            UiCommand::Show(tab) => {
                if let Some(t) = tab {
                    state.flyout.set_tab(match t {
                        1 => FlyoutTab::Windows,
                        2 => FlyoutTab::Keys,
                        _ => FlyoutTab::Control,
                    });
                }
                let snap = make_flyout_snapshot(state);
                state.flyout.show(anchor, snap);
            }
            UiCommand::Hide => {
                state.flyout.hide();
            }
        }
    } else {
        refresh_visible_flyout(state);
    }

    sync_timer_and_tray(state);

    if reply.request_quit {
        state.flyout.hide();
        state.hud.hide();
        state.overlay.hide();
        unsafe {
            PostQuitMessage(0);
        }
    }
}

fn reload_hotkeys_and_overlay_sink(state: &mut DaemonState) {
    let bindings = state.engine.config.resolved_hotkeys();
    let (n, errs) = state.hotkeys.register_all(state.hwnd, &bindings);
    state.hotkey_count = n;
    state.hotkey_conflicts = errs.len();
    state.hotkey_warnings = errs;
    sync_overlay_sink(state);
}

fn sync_overlay_sink(state: &mut DaemonState) {
    let want = state.engine.config.labs.window_overlay;
    if want && !state.raw_input_registered {
        state.raw_input_registered = register_raw_keyboard_sink(state.hwnd);
    } else if !want && state.raw_input_registered {
        unregister_raw_keyboard_sink();
        state.raw_input_registered = false;
        if state.overlay_hold.reset() == Some(HoldChange::Hide) {
            state.overlay.hide();
        }
    }
}

fn sample_overlay_hold(state: &mut DaemonState) {
    let enabled = state.engine.config.labs.window_overlay
        && !state.engine.paused
        && !state.engine.displays_asleep
        && !state.engine.is_dragging();
    let (mods, mouse_down) = sample_hold_modifiers();
    match state.overlay_hold.sample(
        Instant::now(),
        enabled,
        HoldModifiers::ALT_SHIFT,
        mods,
        mouse_down,
    ) {
        Some(HoldChange::Show) => {
            let cards = state.engine.overlay_cards_snapshot();
            if !cards.is_empty() {
                state.overlay.show(&cards);
            }
        }
        Some(HoldChange::Hide) => {
            state.overlay.hide();
        }
        None => {}
    }
}

/// Pure event-driven timer scheduler: arms exact one-shot deadlines (or 16 ms during active drags),
/// and kills the timer completely when idle for 0.0% idle CPU & 0 wakeups/sec.
fn sync_timer_and_tray(state: &mut DaemonState) {
    let visual = state.engine.tray_visual();
    if let Some(tray) = state.tray.as_mut() {
        tray.update(&visual);
    }

    let mut earliest: Option<Instant> = state.engine.next_timer_deadline();
    if let Some(ov_due) = state.overlay_hold.next_deadline() {
        earliest = Some(match earliest {
            Some(prev) if prev <= ov_due => prev,
            _ => ov_due,
        });
    } else if state.overlay_hold.is_shown() {
        // Lightweight release watchdog ONLY while Alt+Shift overlay is actively visible (0 wakeups at rest).
        let check_due = Instant::now() + Duration::from_millis(55);
        earliest = Some(match earliest {
            Some(prev) if prev <= check_due => prev,
            _ => check_due,
        });
    }
    if let Some(hud_due) = state.hud.hide_deadline() {
        earliest = Some(match earliest {
            Some(prev) if prev <= hud_due => prev,
            _ => hud_due,
        });
    }
    if state.flyout.is_visible()
        && let Some((_, set_at)) = state.flyout_notice.as_ref()
    {
        let notice_due = *set_at + NOTICE_TTL;
        earliest = Some(match earliest {
            Some(prev) if prev <= notice_due => prev,
            _ => notice_due,
        });
    }

    match earliest {
        Some(deadline) => {
            let now = Instant::now();
            let wait_ms = if deadline <= now {
                16
            } else {
                deadline
                    .duration_since(now)
                    .as_millis()
                    .clamp(16, 60_000) as u32
            };
            unsafe {
                SetTimer(state.hwnd, TIMER_TICK_ID, wait_ms, None);
            }
            state.timer_armed = true;
        }
        None => {
            if state.timer_armed {
                unsafe {
                    let _ = KillTimer(state.hwnd, TIMER_TICK_ID);
                }
                state.timer_armed = false;
            }
        }
    }
}

fn open_shell_path(path: &str) {
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}
