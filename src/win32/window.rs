//! Win32 window enumeration, UWP unwrapping, DWM extended bounds, and eligibility classification.

use std::collections::{HashMap, HashSet};
use std::mem::{size_of, zeroed};
use std::path::Path;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{
    BOOL, CloseHandle, ERROR_INSUFFICIENT_BUFFER, FALSE, FILETIME, HWND, LPARAM, MAX_PATH, RECT,
    TRUE,
};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows_sys::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor,
    GetClassNameW, GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed,
    WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_THICKFRAME,
};

use crate::config::{Config, RuleAction};
use crate::core::Rect;
use crate::win32::displays::{DisplayInfo, display_for_rect, wide_nul_to_string};

/// Sign-extend 32-bit Win32 USER handle back to 64-bit `HWND` per Microsoft's 32/64-bit IPC spec.
#[inline]
#[must_use]
pub fn hwnd_from_u32(id: u32) -> HWND {
    (id as i32 as isize) as HWND
}

/// Lossless 32-bit representation of a Win32 USER `HWND`.
#[inline]
#[must_use]
pub fn u32_from_hwnd(hwnd: HWND) -> u32 {
    (hwnd as isize) as u32
}

/// Returns true if `hwnd_id` belongs to the current SpaceWin daemon process.
#[must_use]
pub fn is_own_process_hwnd(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if hwnd.is_null() {
        return false;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid != 0 && pid == GetCurrentProcessId()
    }
}

/// True when `hwnd_id` is a live top-level window (its own `GA_ROOT`) owned by another process.
/// Child controls, destroyed handles and SpaceWin's own windows all return false.
#[must_use]
pub fn is_foreign_top_level_window(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
        return false;
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid != 0 && pid != GetCurrentProcessId()
    }
}

/// Returns true if `hwnd_id` is a Windows shell surface (taskbar, desktop, notification overflow).
#[must_use]
pub fn is_shell_hwnd(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if hwnd.is_null() {
        return true;
    }
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return false;
    }
    let cls = String::from_utf16_lossy(&buf[..len as usize]);
    matches!(
        cls.as_str(),
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "Progman"
            | "WorkerW"
            | "SpaceWinFlyout"
            | "SpaceWinDaemonHost"
            | "SpaceWinPreviewOverlay"
    )
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct BorderInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WindowEligibility {
    Tileable,
    RuleFloat,
    RuleIgnore,
    Fullscreen,
    StyleFiltered { reason: String },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowInfo {
    pub hwnd: u32,
    pub pid: u32,
    pub launched_at: u64,
    pub exe: String,
    pub aumid: Option<String>,
    pub class: String,
    pub title: String,
    pub outer_rect: Rect,
    pub visible_rect: Rect,
    pub border_insets: BorderInsets,
    pub is_resizable: bool,
    pub is_maximized: bool,
    pub is_minimized: bool,
    pub is_cloaked: bool,
    pub is_topmost: bool,
    pub is_fullscreen: bool,
    pub monitor_id: Option<String>,
    pub eligibility: WindowEligibility,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ConflictReport {
    pub running_wms: Vec<String>,
    pub win11_snap_assist: Option<bool>,
    pub win11_snap_bar: Option<bool>,
    pub win11_window_arrangement: Option<bool>,
}

/// Persistent PID-keyed `(exe, aumid, launched_at)` cache across reconciles.
/// Automatically pruned to live window PIDs after each snapshot to avoid stale PID reuse.
#[derive(Default)]
pub struct ProcessCache {
    entries: HashMap<u32, (String, Option<String>, u64)>,
}

impl ProcessCache {
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Enumerate all visible, non-cloaked top-level windows in exact Z-order (front-most first).
#[must_use]
pub fn snapshot_windows(config: &Config, displays: &[DisplayInfo]) -> Vec<WindowInfo> {
    let mut cache = ProcessCache::default();
    snapshot_windows_cached(config, displays, &mut cache)
}

/// Enumerate all visible, non-cloaked top-level windows reusing `proc_cache` across reconciles.
#[must_use]
pub fn snapshot_windows_cached(
    config: &Config,
    displays: &[DisplayInfo],
    proc_cache: &mut ProcessCache,
) -> Vec<WindowInfo> {
    let own_pid = unsafe { GetCurrentProcessId() };
    let mut hwnds: Vec<HWND> = Vec::with_capacity(64);

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let out = unsafe { &mut *(lparam as *mut Vec<HWND>) };
        if unsafe { IsWindowVisible(hwnd) } != 0 {
            out.push(hwnd);
        }
        TRUE
    }

    unsafe {
        let _ = EnumWindows(
            Some(enum_cb),
            (&mut hwnds as *mut Vec<HWND>) as LPARAM,
        );
    }

    let mut seen_pids: HashSet<u32> = HashSet::with_capacity(32);
    let mut results = Vec::with_capacity(hwnds.len());

    for hwnd in hwnds {
        if let Some(info) = inspect_hwnd(
            hwnd,
            own_pid,
            config,
            displays,
            &mut proc_cache.entries,
            Some(&mut seen_pids),
        ) {
            results.push(info);
        }
    }
    proc_cache.entries.retain(|pid, _| seen_pids.contains(pid));
    results
}

/// Inspect a single HWND on demand (used for hotkeys, float-remember, and drag start).
#[must_use]
pub fn inspect_single_window(
    hwnd_id: u32,
    config: &Config,
    displays: &[DisplayInfo],
) -> Option<WindowInfo> {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 {
        return None;
    }
    let own_pid = unsafe { GetCurrentProcessId() };
    let mut cache = HashMap::new();
    inspect_hwnd(hwnd, own_pid, config, displays, &mut cache, None)
}

fn inspect_hwnd(
    hwnd: HWND,
    own_pid: u32,
    config: &Config,
    displays: &[DisplayInfo],
    proc_cache: &mut HashMap<u32, (String, Option<String>, u64)>,
    mut seen_pids: Option<&mut HashSet<u32>>,
) -> Option<WindowInfo> {
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 || pid == own_pid {
        return None;
    }
    if let Some(seen) = seen_pids.as_deref_mut() {
        seen.insert(pid);
    }

    // Reject child/non-root windows immediately.
    if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
        return None;
    }

    let is_minimized = unsafe { IsIconic(hwnd) } != 0;
    let is_maximized = unsafe { IsZoomed(hwnd) } != 0;
    let is_cloaked = is_window_cloaked(hwnd);
    if is_cloaked {
        return None;
    }

    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let is_child = (style & WS_CHILD) != 0;
    if is_child {
        return None;
    }

    let class = window_class_name(hwnd);
    let title = window_title(hwnd);

    // Resolve process info, unwrapping UWP ApplicationFrameHost.exe -> child CoreWindow PID.
    let mut effective_pid = pid;
    let (mut exe, mut aumid, mut launched_at) = cached_process_info(pid, proc_cache);
    if exe.eq_ignore_ascii_case("applicationframehost.exe")
        && let Some(child_pid) = find_uwp_child_pid(hwnd, pid)
    {
        if let Some(seen) = seen_pids {
            seen.insert(child_pid);
        }
        effective_pid = child_pid;
        let resolved = cached_process_info(child_pid, proc_cache);
        if !resolved.0.is_empty() {
            exe = resolved.0;
            aumid = resolved.1;
            launched_at = resolved.2;
        }
    }

    let outer_rect = get_window_rect(hwnd)?;
    // Skip zero-area hidden helper windows.
    if !is_minimized && (outer_rect.width <= 0 || outer_rect.height <= 0) {
        return None;
    }
    let visible_rect = get_extended_frame_bounds(hwnd).unwrap_or(outer_rect);
    let border_insets = BorderInsets {
        left: (visible_rect.x - outer_rect.x).max(0),
        top: (visible_rect.y - outer_rect.y).max(0),
        right: (outer_rect.right() - visible_rect.right()).max(0),
        bottom: (outer_rect.bottom() - visible_rect.bottom()).max(0),
    };

    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    let has_owner = !owner.is_null();
    let is_app_window = (ex_style & WS_EX_APPWINDOW) != 0;
    let is_tool_window = (ex_style & WS_EX_TOOLWINDOW) != 0;
    let is_no_activate = (ex_style & WS_EX_NOACTIVATE) != 0;
    let is_topmost = (ex_style & WS_EX_TOPMOST) != 0;
    let is_resizable = (style & WS_THICKFRAME) != 0;

    let monitor = display_for_rect(displays, visible_rect);
    let monitor_id = monitor.map(|d| d.id.clone());

    let is_fullscreen = !is_minimized
        && monitor.is_some_and(|m| is_borderless_fullscreen(outer_rect, visible_rect, style, m.bounds));

    let rule = config.rule_for(&exe, &class, &title, aumid.as_deref());

    let eligibility = match rule {
        Some(RuleAction::Ignore) => WindowEligibility::RuleIgnore,
        Some(RuleAction::Float) => WindowEligibility::RuleFloat,
        Some(RuleAction::Tile) => {
            if is_fullscreen {
                WindowEligibility::Fullscreen
            } else if is_minimized {
                WindowEligibility::StyleFiltered {
                    reason: "minimized".into(),
                }
            } else {
                WindowEligibility::Tileable
            }
        }
        None => {
            if is_minimized {
                WindowEligibility::StyleFiltered {
                    reason: "minimized".into(),
                }
            } else if is_fullscreen {
                WindowEligibility::Fullscreen
            } else if is_tool_window {
                WindowEligibility::StyleFiltered {
                    reason: "WS_EX_TOOLWINDOW".into(),
                }
            } else if is_no_activate {
                WindowEligibility::StyleFiltered {
                    reason: "WS_EX_NOACTIVATE".into(),
                }
            } else if has_owner && !is_app_window {
                WindowEligibility::StyleFiltered {
                    reason: "owned-popup".into(),
                }
            } else if is_topmost && !is_app_window {
                WindowEligibility::StyleFiltered {
                    reason: "topmost-overlay".into(),
                }
            } else if !is_resizable {
                WindowEligibility::StyleFiltered {
                    reason: "non-resizable".into(),
                }
            } else if title.is_empty() && !is_app_window {
                WindowEligibility::StyleFiltered {
                    reason: "untitled-helper".into(),
                }
            } else {
                WindowEligibility::Tileable
            }
        }
    };

    Some(WindowInfo {
        hwnd: u32_from_hwnd(hwnd),
        pid: effective_pid,
        launched_at,
        exe,
        aumid,
        class,
        title,
        outer_rect,
        visible_rect,
        border_insets,
        is_resizable,
        is_maximized,
        is_minimized,
        is_cloaked,
        is_topmost,
        is_fullscreen,
        monitor_id,
        eligibility,
    })
}

/// Detect borderless/DX12 Flip-Model fullscreen OR F11 fullscreen windows covering a monitor.
#[must_use]
pub fn is_borderless_fullscreen(
    outer_rect: Rect,
    visible_rect: Rect,
    style: u32,
    monitor_bounds: Rect,
) -> bool {
    let no_caption = (style & WS_CAPTION) == 0 || (style & WS_THICKFRAME) == 0;
    let covers_outer = outer_rect.x <= monitor_bounds.x + 2
        && outer_rect.y <= monitor_bounds.y + 2
        && outer_rect.right() >= monitor_bounds.right() - 2
        && outer_rect.bottom() >= monitor_bounds.bottom() - 2;
    let covers_visible = visible_rect.x <= monitor_bounds.x + 2
        && visible_rect.y <= monitor_bounds.y + 2
        && visible_rect.right() >= monitor_bounds.right() - 2
        && visible_rect.bottom() >= monitor_bounds.bottom() - 2;
    no_caption && (covers_outer || covers_visible)
}

/// Returns true when Windows reports legacy D3D exclusive fullscreen OR the foreground window
/// covers its monitor without a caption bar (DX12 Flip-Model / borderless game / F11 video).
///
/// `is_own_placement(hwnd, visible_rect)` lets the engine exclude a tile that only covers the
/// monitor because SpaceWin placed it there (lone captionless tile, zero gaps, auto-hide
/// taskbar); otherwise that tile would suspend tiling whenever it has focus.
#[must_use]
pub fn is_any_fullscreen_active(
    displays: &[DisplayInfo],
    is_own_placement: impl Fn(u32, Rect) -> bool,
) -> bool {
    let mut state = 0;
    if unsafe { SHQueryUserNotificationState(&mut state) } == 0
        && state == QUNS_RUNNING_D3D_FULL_SCREEN
    {
        return true;
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_null() || unsafe { IsIconic(fg) } != 0 {
        return false;
    }
    let class = window_class_name(fg);
    if class == "Progman" || class == "WorkerW" || class == "Shell_TrayWnd" {
        return false;
    }
    let style = unsafe { GetWindowLongPtrW(fg, GWL_STYLE) } as u32;
    let Some(outer) = get_window_rect(fg) else {
        return false;
    };
    let visible = get_extended_frame_bounds(fg).unwrap_or(outer);
    display_for_rect(displays, visible)
        .is_some_and(|m| is_borderless_fullscreen(outer, visible, style, m.bounds))
        && !is_own_placement(u32_from_hwnd(fg), visible)
}

/// Is this window maximised right now?
#[must_use]
pub fn is_window_zoomed(hwnd: u32) -> bool {
    unsafe { IsZoomed(hwnd_from_u32(hwnd)) != 0 }
}

/// Is this window visible and not cloaked (for example on another virtual desktop)? Only such
/// a window may be shown or activated on restore without surprising the user.
#[must_use]
pub fn is_window_shown_uncloaked(hwnd: u32) -> bool {
    let h = hwnd_from_u32(hwnd);
    let visible = unsafe { IsWindowVisible(h) != 0 };
    visible && !is_window_cloaked(h)
}

#[must_use]
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr == 0 && cloaked != 0
}

#[must_use]
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn get_window_rect(hwnd: HWND) -> Option<Rect> {
    let mut r: RECT = unsafe { zeroed() };
    if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
        return None;
    }
    Some(Rect::from_ltrb(r.left, r.top, r.right, r.bottom))
}

#[must_use]
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn get_extended_frame_bounds(hwnd: HWND) -> Option<Rect> {
    let mut r: RECT = unsafe { zeroed() };
    let hr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut r as *mut RECT).cast(),
            size_of::<RECT>() as u32,
        )
    };
    if hr == 0 {
        Some(Rect::from_ltrb(r.left, r.top, r.right, r.bottom))
    } else {
        None
    }
}

#[must_use]
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

#[must_use]
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn find_uwp_child_pid(host_hwnd: HWND, host_pid: u32) -> Option<u32> {
    struct State {
        host_pid: u32,
        found: Option<u32>,
    }
    let mut state = State {
        host_pid,
        found: None,
    };

    unsafe extern "system" fn child_cb(child: HWND, lparam: LPARAM) -> BOOL {
        let state = unsafe { &mut *(lparam as *mut State) };
        let mut child_pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(child, &mut child_pid);
        }
        if child_pid != 0 && child_pid != state.host_pid {
            state.found = Some(child_pid);
            return FALSE;
        }
        TRUE
    }

    unsafe {
        let _ = EnumChildWindows(
            host_hwnd,
            Some(child_cb),
            (&mut state as *mut State) as LPARAM,
        );
    }
    state.found
}

fn cached_process_info(
    pid: u32,
    cache: &mut HashMap<u32, (String, Option<String>, u64)>,
) -> (String, Option<String>, u64) {
    if let Some(hit) = cache.get(&pid) {
        return hit.clone();
    }
    let info = query_process_info(pid);
    cache.insert(pid, info.clone());
    info
}

fn query_process_info(pid: u32) -> (String, Option<String>, u64) {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, FALSE, pid) };
    if handle.is_null() {
        return (String::new(), None, 0);
    }

    let mut path_buf = [0u16; (MAX_PATH as usize) * 4];
    let mut size = path_buf.len() as u32;
    let exe = if unsafe { QueryFullProcessImageNameW(handle, 0, path_buf.as_mut_ptr(), &mut size) }
        != 0
    {
        let full = String::from_utf16_lossy(&path_buf[..size as usize]);
        Path::new(&full)
            .file_name()
            .map(|f| f.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default()
    } else {
        String::new()
    };

    let mut aumid_len: u32 = 0;
    let aumid = {
        let rc = unsafe { GetApplicationUserModelId(handle, &mut aumid_len, std::ptr::null_mut()) };
        if rc == ERROR_INSUFFICIENT_BUFFER && aumid_len > 1 {
            let mut buf = vec![0u16; aumid_len as usize];
            if unsafe { GetApplicationUserModelId(handle, &mut aumid_len, buf.as_mut_ptr()) } == 0 {
                let s = wide_nul_to_string(&buf);
                (!s.is_empty()).then_some(s)
            } else {
                None
            }
        } else {
            None
        }
    };

    let mut create: FILETIME = unsafe { zeroed() };
    let mut exit: FILETIME = unsafe { zeroed() };
    let mut kernel: FILETIME = unsafe { zeroed() };
    let mut user: FILETIME = unsafe { zeroed() };
    let launched_at = if unsafe {
        GetProcessTimes(handle, &mut create, &mut exit, &mut kernel, &mut user)
    } != 0
    {
        (u64::from(create.dwHighDateTime) << 32) | u64::from(create.dwLowDateTime)
    } else {
        0
    };

    unsafe {
        CloseHandle(handle);
    }
    (exe, aumid, launched_at)
}

/// Inspect active conflicts (PowerToys FancyZones, other TWMs, Windows 11 Snap Assist).
#[must_use]
pub fn detect_conflicts() -> ConflictReport {
    let mut running_wms = Vec::new();
    let targets = [
        "powertoys.fancyzones.exe",
        "komorebi.exe",
        "glazewm.exe",
        "fancywm.exe",
        "seelen-ui.exe",
        "whim.exe",
    ];
    let mut seen_pids = HashMap::<u32, String>::new();

    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let map = unsafe { &mut *(lparam as *mut HashMap<u32, String>) };
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid != 0 && !map.contains_key(&pid) {
            let (exe, _, _) = query_process_info(pid);
            map.insert(pid, exe);
        }
        TRUE
    }
    unsafe {
        let _ = EnumWindows(Some(cb), (&mut seen_pids as *mut HashMap<u32, String>) as LPARAM);
    }
    for exe in seen_pids.values() {
        if targets.iter().any(|t| exe.eq_ignore_ascii_case(t)) && !running_wms.contains(exe) {
            running_wms.push(exe.clone());
        }
    }
    running_wms.sort();

    let adv = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced";
    let win11_snap_assist = read_hkcu_dword(adv, "SnapAssist").map(|v| v != 0);
    let win11_snap_bar = read_hkcu_dword(adv, "EnableSnapBar").map(|v| v != 0);
    let win11_window_arrangement =
        read_hkcu_sz_bool("Control Panel\\Desktop", "WindowArrangementActive");

    ConflictReport {
        running_wms,
        win11_snap_assist,
        win11_snap_bar,
        win11_window_arrangement,
    }
}

fn read_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return None;
    }
    let mut data: u32 = 0;
    let mut data_len = size_of::<u32>() as u32;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut data_len,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    (rc == 0).then_some(data)
}

fn read_hkcu_sz_bool(subkey: &str, value_name: &str) -> Option<bool> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return None;
    }
    let mut buf = [0u16; 16];
    let mut len = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }
    if rc != 0 {
        return None;
    }
    let s = wide_nul_to_string(&buf);
    Some(s.trim() == "1")
}
