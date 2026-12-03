//! Native Windows 11 dark Fluent tray flyout (`SpaceWinFlyout`).
//!
//! High-refresh OLED VRR/MPO invariants:
//! - Strictly `SW_HIDE` at rest (zero topmost composition window or background timers while hidden).
//! - `DWMWA_TRANSITIONS_FORCEDISABLED = 1` for 1-frame instant show/hide with zero MPO linger.
//! - Native Win11 rounded corners + drop shadow via `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_ROUND`
//!   and `DWMWA_BORDER_COLOR`, paired with double-buffered antialiased SDF rendering + ClearType
//!   `Segoe UI Variable Text` typography scaled via PerMonitorV2 DPI.

use std::cell::RefCell;
use std::mem::{size_of, zeroed};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWCP_ROUND, DWMWA_BORDER_COLOR, DWMWA_TRANSITIONS_FORCEDISABLED,
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FW_BOLD, FW_NORMAL, FW_SEMIBOLD,
    GetMonitorInfoW, HDC, HFONT, IntersectClipRect, InvalidateRect, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, OUT_DEFAULT_PRECIS, PAINTSTRUCT, RestoreDC, SRCCOPY, SaveDC,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DBLCLKS, CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, LoadCursorW, PostMessageW, RegisterClassExW, SW_HIDE, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow, WA_INACTIVE,
    WM_ACTIVATE, WM_APP, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_SETCURSOR, WNDCLASSEXW, WS_CLIPCHILDREN,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows_sys::Win32::Graphics::Gdi::UpdateWindow;

use crate::config::{HudPosition, MouseFollowsFocus};
use crate::core::workspaces::{WorkspaceMode, workspace_key_label};
use crate::core::LayoutMode;
use crate::engine::FlyoutSnapshot;
use crate::win32::tray::NormalizedTile;

pub const WM_FLYOUT_ACTION: u32 = WM_APP + 13;
const WM_MOUSELEAVE: u32 = 0x02A3;

const FLYOUT_WIDTH_DIP: f32 = 408.0;
const HEADER_HEIGHT_DIP: f32 = 64.0;
const TAB_BAR_HEIGHT_DIP: f32 = 36.0;
const FOOTER_HEIGHT_DIP: f32 = 46.0;
const PAD_DIP: f32 = 14.0;
const MAX_BODY_HEIGHT_DIP: f32 = 472.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlyoutTab {
    Control = 0,
    Windows = 1,
    Keys = 2,
}

#[derive(Clone, Debug)]
pub enum FlyoutAction {
    TogglePause,
    SetLayout(LayoutMode),
    AdjustInnerGap(i32),
    AdjustOuterGap(i32),
    SetSingleMaxWidth(i32),
    ToggleAutoPauseFullscreen,
    TogglePauseOnBuiltin,
    ToggleRestoreOnQuit,
    ToggleFocusFollowsMouse,
    CycleMouseFollowsFocus,
    ToggleRecentFocus,
    ToggleShowHud,
    ToggleHudPosition,
    SwitchWorkspace(u8),
    CycleWorkspaceMode,
    ToggleWindowMemory,
    ToggleWindowOverlay,
    ScratchpadToggle,
    CycleMonitorLayout(String, LayoutMode),
    ToggleMonitorIgnore(String, bool),
    RemoveUserRule(usize),
    Retile,
    Restore,
    Balance,
    FlipAxis,
    FocusWindow(u32),
    ToggleFloatWindow(u32),
    TogglePinWindow(u32),
    FloatRememberWindow(u32),
    Refresh,
    OpenConfig,
    ReloadConfig,
    OpenLog,
    Quit,
}

#[derive(Clone, Copy, Debug)]
struct DipRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl DipRect {
    const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Debug)]
enum HitTarget {
    SwitchTab(FlyoutTab),
    Action(FlyoutAction),
}

#[derive(Clone, Debug)]
struct HitRegion {
    rect: DipRect,
    target: HitTarget,
}

struct FlyoutState {
    hwnd: HWND,
    daemon_hwnd: HWND,
    visible: bool,
    active_tab: FlyoutTab,
    dpi: u32,
    width_dip: f32,
    height_dip: f32,
    scroll_y: f32,
    max_scroll_y: f32,
    snapshot: Option<FlyoutSnapshot>,
    regions: Vec<HitRegion>,
    hovered_idx: Option<usize>,
    pressed_idx: Option<usize>,
    tracking_mouse: bool,
    last_anchor: Option<(i32, i32)>,
    last_shown_at: Option<Instant>,
    last_hidden_at: Option<Instant>,
    pending_actions: Vec<FlyoutAction>,
}

thread_local! {
    static FLYOUT: RefCell<Option<FlyoutState>> = const { RefCell::new(None) };
}

/// Thin handle owned by `DaemonState` (actual window state lives in `FLYOUT` TLS to prevent
/// any re-entrant `RefCell` conflict with `DAEMON` during Win32 synchronous paint/activate calls).
pub struct FlyoutWindow {
    hwnd: HWND,
}

impl FlyoutWindow {
    pub fn new(daemon_hwnd: HWND) -> Result<Self, String> {
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class_name: Vec<u16> = "SpaceWinFlyout\0".encode_utf16().collect();
        let title_name: Vec<u16> = "SpaceWin\0".encode_utf16().collect();

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(flyout_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) },
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                title_name.as_ptr(),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err("failed to create SpaceWin flyout window".into());
        }

        apply_win11_dwm_styling(hwnd);
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }

        FLYOUT.with(|slot| {
            *slot.borrow_mut() = Some(FlyoutState {
                hwnd,
                daemon_hwnd,
                visible: false,
                active_tab: FlyoutTab::Control,
                dpi: 96,
                width_dip: FLYOUT_WIDTH_DIP,
                height_dip: 540.0,
                scroll_y: 0.0,
                max_scroll_y: 0.0,
                snapshot: None,
                regions: Vec::new(),
                hovered_idx: None,
                pressed_idx: None,
                tracking_mouse: false,
                last_anchor: None,
                last_shown_at: None,
                last_hidden_at: None,
                pending_actions: Vec::new(),
            });
        });

        Ok(Self { hwnd })
    }

    #[must_use]
    pub fn hwnd_u32(&self) -> u32 {
        crate::win32::window::u32_from_hwnd(self.hwnd)
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        FLYOUT.with(|slot| slot.borrow().as_ref().is_some_and(|s| s.visible))
    }

    pub fn set_tab(&self, tab: FlyoutTab) {
        switch_tab_and_relayout(tab);
    }

    pub fn toggle(&self, anchor: Option<(i32, i32)>, snapshot: FlyoutSnapshot) {
        let should_show = FLYOUT.with(|slot| {
            let borrow = slot.borrow();
            let Some(st) = borrow.as_ref() else {
                return false;
            };
            if st.visible {
                return false;
            }
            // Debounce: if clicking the tray icon deactivated & hid us <260ms ago, stay closed.
            if st
                .last_hidden_at
                .is_some_and(|t| t.elapsed() < Duration::from_millis(260))
            {
                return false;
            }
            true
        });

        if self.is_visible() {
            self.hide();
        } else if should_show {
            self.show(anchor, snapshot);
        }
    }

    pub fn show(&self, anchor: Option<(i32, i32)>, snapshot: FlyoutSnapshot) {
        let pos_and_hwnd = FLYOUT.with(|slot| {
            let mut borrow = slot.borrow_mut();
            let st = borrow.as_mut()?;
            st.snapshot = Some(snapshot);
            st.last_anchor = anchor;
            st.hovered_idx = None;
            st.pressed_idx = None;
            st.scroll_y = 0.0;
            let (left, top, w_px, h_px, dpi) = compute_window_geometry(st, anchor);
            st.dpi = dpi;
            st.visible = true;
            st.last_shown_at = Some(Instant::now());
            Some((st.hwnd, left, top, w_px, h_px))
        });

        if let Some((hwnd, left, top, w_px, h_px)) = pos_and_hwnd {
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    left,
                    top,
                    w_px,
                    h_px,
                    SWP_SHOWWINDOW,
                );
                let _ = SetForegroundWindow(hwnd);
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                let _ = UpdateWindow(hwnd);
            }
        }
    }

    pub fn hide(&self) {
        hide_flyout_internal();
    }

    pub fn update_snapshot(&self, snapshot: FlyoutSnapshot) {
        let maybe_resize = FLYOUT.with(|slot| {
            let mut borrow = slot.borrow_mut();
            let st = borrow.as_mut()?;
            st.snapshot = Some(snapshot);
            if !st.visible {
                return None;
            }
            let (left, top, w_px, h_px, dpi) = compute_window_geometry(st, st.last_anchor);
            st.dpi = dpi;
            Some((st.hwnd, left, top, w_px, h_px))
        });

        if let Some((hwnd, left, top, w_px, h_px)) = maybe_resize {
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    left,
                    top,
                    w_px,
                    h_px,
                    SWP_NOACTIVATE,
                );
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            }
        }
    }

    pub fn drain_actions(&self) -> Vec<FlyoutAction> {
        FLYOUT.with(|slot| {
            let mut borrow = slot.borrow_mut();
            borrow
                .as_mut()
                .map(|st| std::mem::take(&mut st.pending_actions))
                .unwrap_or_default()
        })
    }
}

impl Drop for FlyoutWindow {
    fn drop(&mut self) {
        FLYOUT.with(|slot| {
            *slot.borrow_mut() = None;
        });
        if !self.hwnd.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = std::ptr::null_mut();
        }
    }
}

fn hide_flyout_internal() {
    let hwnd = FLYOUT.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let st = borrow.as_mut()?;
        if !st.visible {
            return None;
        }
        st.visible = false;
        st.hovered_idx = None;
        st.pressed_idx = None;
        st.tracking_mouse = false;
        st.last_hidden_at = Some(Instant::now());
        Some(st.hwnd)
    });
    if let Some(h) = hwnd {
        unsafe {
            ShowWindow(h, SW_HIDE);
        }
    }
}

fn apply_win11_dwm_styling(hwnd: HWND) {
    let dark: i32 = 1;
    let disable_transitions: i32 = 1;
    let corner_round = DWMWCP_ROUND;
    // COLORREF (0x00BBGGRR) for subtle sleek Fluent dark border #374152.
    let border_color: u32 = 0x0052_4137;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&dark as *const i32).cast(),
            size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&corner_round as *const i32).cast(),
            size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            (&border_color as *const u32).cast(),
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            (&disable_transitions as *const i32).cast(),
            size_of::<i32>() as u32,
        );
    }
}

fn compute_desired_height_dip(tab: FlyoutTab, snap: Option<&FlyoutSnapshot>) -> f32 {
    let body_h = match tab {
        FlyoutTab::Control => {
            let err_extra = if snap.is_some_and(|s| s.config_error.is_some()) {
                34.0
            } else {
                0.0
            };
            let ws_extra = if snap.is_some_and(|s| s.workspace_mode.is_enabled()) {
                44.0
            } else {
                0.0
            };
            (564.0_f32 + err_extra + ws_extra).min(640.0)
        }
        FlyoutTab::Windows => {
            let Some(s) = snap else {
                return 380.0;
            };
            let disp_h = (s.displays.len().max(1) as f32) * 34.0 + 30.0;
            let win_rows = s.windows.len().clamp(1, 6) as f32;
            let wins_h = win_rows * 44.0 + 38.0;
            let rules_h = if s.user_rules.is_empty() {
                0.0
            } else {
                26.0 + (s.user_rules.len().min(3) as f32) * 28.0 + 12.0
            };
            (disp_h + 12.0 + wins_h + rules_h + 24.0).clamp(260.0, MAX_BODY_HEIGHT_DIP)
        }
        FlyoutTab::Keys => {
            let count = snap.map_or(16, |s| s.hotkeys.len()).clamp(4, 17) as f32;
            let warn_h = if snap.is_some_and(|s| !s.hotkey_warnings.is_empty()) {
                38.0
            } else {
                0.0
            };
            (38.0 + warn_h + count * 24.0 + 20.0).clamp(280.0, MAX_BODY_HEIGHT_DIP)
        }
    };
    HEADER_HEIGHT_DIP + TAB_BAR_HEIGHT_DIP + 8.0 + body_h + FOOTER_HEIGHT_DIP
}

fn compute_window_geometry(
    st: &mut FlyoutState,
    anchor: Option<(i32, i32)>,
) -> (i32, i32, i32, i32, u32) {
    let mut cur_pt: POINT = unsafe { zeroed() };
    unsafe {
        let _ = GetCursorPos(&mut cur_pt);
    }
    let pt = anchor.map_or(cur_pt, |(x, y)| POINT { x, y });

    let hmon = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    let mut mi: MONITORINFO = unsafe { zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    let has_mi = !hmon.is_null() && unsafe { GetMonitorInfoW(hmon, &mut mi) != 0 };

    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    if !hmon.is_null() {
        let hr = unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        if hr != 0 || dpi_x < 72 {
            dpi_x = 96;
        }
    }
    let scale = (dpi_x as f32) / 96.0;

    let wa = if has_mi {
        mi.rcWork
    } else {
        RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        }
    };
    let sc = if has_mi { mi.rcMonitor } else { wa };

    let max_h_dip = (((wa.bottom - wa.top) as f32) / scale - 20.0).max(320.0);
    let desired_h_dip =
        compute_desired_height_dip(st.active_tab, st.snapshot.as_ref()).min(max_h_dip);
    st.width_dip = FLYOUT_WIDTH_DIP;
    st.height_dip = desired_h_dip;

    let w_px = (st.width_dip * scale).round() as i32;
    let h_px = (st.height_dip * scale).round() as i32;

    let has_top_bar = (wa.top - sc.top) > (10.0 * scale).round() as i32;
    let has_bottom_bar = (sc.bottom - wa.bottom) > (10.0 * scale).round() as i32;
    let anchor_top = if anchor.is_some() {
        pt.y < (wa.top + wa.bottom) / 2
    } else {
        has_top_bar || !has_bottom_bar
    };

    let margin_px = (10.0 * scale).round() as i32;
    let gap_px = (8.0 * scale).round() as i32;

    let raw_left = if anchor.is_some() {
        pt.x - (w_px / 2)
    } else {
        wa.right - w_px - margin_px
    };
    let raw_top = if anchor_top {
        wa.top + gap_px
    } else {
        wa.bottom - h_px - gap_px
    };

    let min_left = wa.left + margin_px;
    let max_left = (wa.right - w_px - margin_px).max(min_left);
    let min_top = wa.top + gap_px;
    let max_top = (wa.bottom - h_px - gap_px).max(min_top);

    let left = raw_left.clamp(min_left, max_left);
    let top = raw_top.clamp(min_top, max_top);
    (left, top, w_px, h_px, dpi_x)
}

unsafe extern "system" fn flyout_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_flyout(hwnd);
            0
        }
        WM_ACTIVATE => {
            let state = (wparam & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                let should_hide = FLYOUT.with(|slot| {
                    slot.borrow().as_ref().is_some_and(|st| {
                        st.visible
                            && st
                                .last_shown_at
                                .is_none_or(|t| t.elapsed() > Duration::from_millis(180))
                    })
                });
                if should_hide {
                    hide_flyout_internal();
                }
            }
            0
        }
        WM_KEYDOWN => {
            let vk = wparam as u16;
            if vk == VK_ESCAPE {
                hide_flyout_internal();
                return 0;
            }
            if vk == b'1' as u16 || vk == b'2' as u16 || vk == b'3' as u16 {
                let tab = match vk {
                    x if x == b'1' as u16 => FlyoutTab::Control,
                    x if x == b'2' as u16 => FlyoutTab::Windows,
                    _ => FlyoutTab::Keys,
                };
                switch_tab_and_relayout(tab);
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEMOVE => {
            let x_px = (lparam & 0xFFFF) as i16 as f32;
            let y_px = ((lparam >> 16) & 0xFFFF) as i16 as f32;
            let (changed, need_track) = FLYOUT.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return (false, false);
                };
                let scale = (st.dpi as f32) / 96.0;
                let x_dip = x_px / scale;
                let y_dip = y_px / scale;
                let hit = hit_test(&st.regions, x_dip, y_dip);
                let changed = hit != st.hovered_idx;
                st.hovered_idx = hit;
                let need_track = !st.tracking_mouse;
                st.tracking_mouse = true;
                (changed, need_track)
            });
            if need_track {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                unsafe {
                    let _ = TrackMouseEvent(&mut tme);
                }
            }
            if changed {
                unsafe {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_MOUSELEAVE => {
            let changed = FLYOUT.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                st.tracking_mouse = false;
                let was_active = st.hovered_idx.is_some() || st.pressed_idx.is_some();
                st.hovered_idx = None;
                st.pressed_idx = None;
                was_active
            });
            if changed {
                unsafe {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_SETCURSOR => {
            let on_button = FLYOUT.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|st| st.hovered_idx.is_some())
            });
            unsafe {
                let cursor = LoadCursorW(
                    std::ptr::null_mut(),
                    if on_button { IDC_HAND } else { IDC_ARROW },
                );
                SetCursor(cursor);
            }
            1
        }
        WM_LBUTTONDOWN => {
            let x_px = (lparam & 0xFFFF) as i16 as f32;
            let y_px = ((lparam >> 16) & 0xFFFF) as i16 as f32;
            let changed = FLYOUT.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                let scale = (st.dpi as f32) / 96.0;
                let hit = hit_test(&st.regions, x_px / scale, y_px / scale);
                st.hovered_idx = hit;
                st.pressed_idx = hit;
                hit.is_some()
            });
            if changed {
                unsafe {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            let x_px = (lparam & 0xFFFF) as i16 as f32;
            let y_px = ((lparam >> 16) & 0xFFFF) as i16 as f32;
            let triggered = FLYOUT.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let st = borrow.as_mut()?;
                let scale = (st.dpi as f32) / 96.0;
                let hit = hit_test(&st.regions, x_px / scale, y_px / scale);
                let pressed = st.pressed_idx.take();
                st.hovered_idx = hit;
                if hit.is_some() && hit == pressed {
                    hit.and_then(|idx| st.regions.get(idx).map(|r| r.target.clone()))
                } else {
                    None
                }
            });

            if let Some(target) = triggered {
                match target {
                    HitTarget::SwitchTab(tab) => {
                        switch_tab_and_relayout(tab);
                    }
                    HitTarget::Action(action) => {
                        let hide_after = matches!(
                            action,
                            FlyoutAction::OpenConfig
                                | FlyoutAction::OpenLog
                                | FlyoutAction::FocusWindow(_)
                                | FlyoutAction::Quit
                        );
                        let daemon_hwnd = FLYOUT.with(|slot| {
                            let mut borrow = slot.borrow_mut();
                            let st = borrow.as_mut()?;
                            st.pending_actions.push(action);
                            Some(st.daemon_hwnd)
                        });
                        if hide_after {
                            hide_flyout_internal();
                        }
                        if let Some(dh) = daemon_hwnd {
                            unsafe {
                                let _ = PostMessageW(dh, WM_FLYOUT_ACTION, 0, 0);
                            }
                        }
                    }
                }
            }
            unsafe {
                let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as i16;
            let changed = FLYOUT.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let Some(st) = borrow.as_mut() else {
                    return false;
                };
                if st.max_scroll_y <= 0.0 {
                    return false;
                }
                let prev = st.scroll_y;
                let step = -(f32::from(delta) / 120.0) * 40.0;
                st.scroll_y = (st.scroll_y + step).clamp(0.0, st.max_scroll_y);
                (st.scroll_y - prev).abs() > 0.5
            });
            if changed {
                unsafe {
                    let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam & 0xFFFF) as u32;
            let resize = FLYOUT.with(|slot| {
                let mut borrow = slot.borrow_mut();
                let st = borrow.as_mut()?;
                st.dpi = new_dpi.max(72);
                if !st.visible {
                    return None;
                }
                let (left, top, w_px, h_px, _) = compute_window_geometry(st, st.last_anchor);
                Some((st.hwnd, left, top, w_px, h_px))
            });
            if let Some((h, left, top, w_px, h_px)) = resize {
                unsafe {
                    SetWindowPos(h, HWND_TOPMOST, left, top, w_px, h_px, SWP_NOACTIVATE);
                    let _ = InvalidateRect(h, std::ptr::null(), 0);
                }
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn switch_tab_and_relayout(tab: FlyoutTab) {
    let resize = FLYOUT.with(|slot| {
        let mut borrow = slot.borrow_mut();
        let st = borrow.as_mut()?;
        if st.active_tab == tab {
            return None;
        }
        st.active_tab = tab;
        st.scroll_y = 0.0;
        st.hovered_idx = None;
        st.pressed_idx = None;
        let (left, top, w_px, h_px, dpi) = compute_window_geometry(st, st.last_anchor);
        st.dpi = dpi;
        Some((st.hwnd, left, top, w_px, h_px))
    });
    if let Some((hwnd, left, top, w_px, h_px)) = resize {
        unsafe {
            SetWindowPos(hwnd, HWND_TOPMOST, left, top, w_px, h_px, SWP_NOACTIVATE);
            let _ = InvalidateRect(hwnd, std::ptr::null(), 0);
        }
    }
}

fn hit_test(regions: &[HitRegion], x_dip: f32, y_dip: f32) -> Option<usize> {
    // Search in reverse so inner pills drawn on top of a row win hit-testing over the row itself.
    regions.iter().rposition(|r| r.rect.contains(x_dip, y_dip))
}

// ============================================================================
// Crisp Double-Buffered Antialiased SDF + ClearType Renderer
// ============================================================================

#[derive(Clone, Copy)]
struct Rgb(u8, u8, u8);

const BG_CANVAS: Rgb = Rgb(0x14, 0x18, 0x22);
const BG_CARD: Rgb = Rgb(0x1C, 0x22, 0x30);
const BG_CARD_ALT: Rgb = Rgb(0x19, 0x1E, 0x2B);
const BG_PILL: Rgb = Rgb(0x25, 0x2C, 0x3C);
const BG_PILL_HOVER: Rgb = Rgb(0x31, 0x3B, 0x50);
const BG_PILL_PRESS: Rgb = Rgb(0x1E, 0x25, 0x33);
const BG_TRACK: Rgb = Rgb(0x10, 0x13, 0x1B);
const BORDER_SUBTLE: Rgb = Rgb(0x2C, 0x34, 0x46);
const BORDER_STRONG: Rgb = Rgb(0x3E, 0x4A, 0x62);

const ACCENT_SKY: Rgb = Rgb(0x38, 0xBD, 0xF8);
const ACCENT_BLUE: Rgb = Rgb(0x00, 0x78, 0xD4);
const ACCENT_BLUE_HOVER: Rgb = Rgb(0x16, 0x8A, 0xE2);
const ACCENT_SOFT_BG: Rgb = Rgb(0x18, 0x31, 0x47);
const ACCENT_SOFT_HOVER: Rgb = Rgb(0x1E, 0x3D, 0x58);
const ACCENT_BORDER: Rgb = Rgb(0x46, 0xA8, 0xE0);

const GREEN: Rgb = Rgb(0x4C, 0xDF, 0x7A);
const AMBER: Rgb = Rgb(0xFF, 0xB8, 0x4D);
const AMBER_SOFT: Rgb = Rgb(0x38, 0x2A, 0x19);
const VIOLET: Rgb = Rgb(0xA7, 0x8B, 0xFA);
const VIOLET_SOFT: Rgb = Rgb(0x2B, 0x23, 0x44);
const CORAL: Rgb = Rgb(0xFF, 0x6B, 0x6B);
const CORAL_SOFT: Rgb = Rgb(0x37, 0x1F, 0x25);
const CORAL_HOVER: Rgb = Rgb(0x4A, 0x27, 0x2F);

const TEXT_PRIMARY: Rgb = Rgb(0xF5, 0xF7, 0xFA);
const TEXT_SECONDARY: Rgb = Rgb(0x9E, 0xA9, 0xBA);
const TEXT_MUTED: Rgb = Rgb(0x6E, 0x78, 0x8A);
const WHITE: Rgb = Rgb(0xFF, 0xFF, 0xFF);

struct Fonts {
    title: HFONT,
    section: HFONT,
    body_semi: HFONT,
    body: HFONT,
    small: HFONT,
    small_semi: HFONT,
    mono: HFONT,
}

impl Fonts {
    fn create(scale: f32) -> Self {
        Self {
            title: make_font("Segoe UI Variable Display", 16.0, scale, FW_BOLD),
            section: make_font("Segoe UI Variable Text", 10.5, scale, FW_SEMIBOLD),
            body_semi: make_font("Segoe UI Variable Text", 12.5, scale, FW_SEMIBOLD),
            body: make_font("Segoe UI Variable Text", 12.0, scale, FW_NORMAL),
            small: make_font("Segoe UI Variable Text", 10.8, scale, FW_NORMAL),
            small_semi: make_font("Segoe UI Variable Text", 11.0, scale, FW_SEMIBOLD),
            mono: make_font("Cascadia Mono", 10.5, scale, FW_SEMIBOLD),
        }
    }
}

impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for f in [
                self.title,
                self.section,
                self.body_semi,
                self.body,
                self.small,
                self.small_semi,
                self.mono,
            ] {
                if !f.is_null() {
                    DeleteObject(f);
                }
            }
        }
    }
}

fn make_font(face: &str, size_dip: f32, scale: f32, weight: u32) -> HFONT {
    let height = -((size_dip * scale).round() as i32).max(9);
    let mut face_buf = [0u16; 32];
    for (dst, ch) in face_buf.iter_mut().zip(face.encode_utf16().take(31)) {
        *dst = ch;
    }
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face_buf.as_ptr(),
        )
    }
}

struct Canvas<'a> {
    pixels: &'a mut [u32],
    w_px: i32,
    h_px: i32,
    scale: f32,
    dc: HDC,
    clip_y_min_px: i32,
    clip_y_max_px: i32,
    saved_dc: i32,
}

impl<'a> Canvas<'a> {
    fn clear(&mut self, color: Rgb) {
        let px = pack_bgr(color);
        self.pixels.fill(px);
    }

    fn set_clip_dip(&mut self, y_min_dip: f32, y_max_dip: f32) {
        self.clip_y_min_px = (y_min_dip * self.scale).floor() as i32;
        self.clip_y_max_px = (y_max_dip * self.scale).ceil() as i32;
        unsafe {
            self.saved_dc = SaveDC(self.dc);
            let _ = IntersectClipRect(
                self.dc,
                0,
                self.clip_y_min_px.max(0),
                self.w_px,
                self.clip_y_max_px.min(self.h_px),
            );
        }
    }

    fn reset_clip(&mut self) {
        self.clip_y_min_px = 0;
        self.clip_y_max_px = self.h_px;
        if self.saved_dc != 0 {
            unsafe {
                let _ = RestoreDC(self.dc, self.saved_dc);
            }
            self.saved_dc = 0;
        }
    }

    fn rounded_rect(
        &mut self,
        r: DipRect,
        radius_dip: f32,
        fill: Rgb,
        border: Option<Rgb>,
    ) {
        let x0 = r.x * self.scale;
        let y0 = r.y * self.scale;
        let w = r.w * self.scale;
        let h = r.h * self.scale;
        let rad = (radius_dip * self.scale).min(w * 0.5).min(h * 0.5);
        let bw = (1.0 * self.scale).max(1.0);

        let ix0 = (x0.floor() as i32 - 1).max(0);
        let iy0 = (y0.floor() as i32 - 1).max(self.clip_y_min_px.max(0));
        let ix1 = ((x0 + w).ceil() as i32 + 1).min(self.w_px);
        let iy1 = ((y0 + h).ceil() as i32 + 1).min(self.clip_y_max_px.min(self.h_px));
        if ix0 >= ix1 || iy0 >= iy1 {
            return;
        }

        let cx = x0 + w * 0.5;
        let cy = y0 + h * 0.5;
        let hx = w * 0.5 - rad;
        let hy = h * 0.5 - rad;
        let stride = self.w_px as usize;

        for py in iy0..iy1 {
            let dy = (py as f32 + 0.5 - cy).abs() - hy;
            let row = (py as usize) * stride;
            for px in ix0..ix1 {
                let dx = (px as f32 + 0.5 - cx).abs() - hx;
                let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - rad;
                if dist >= 0.75 {
                    continue;
                }
                let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
                let dst = self.pixels[row + px as usize];
                if let Some(bc) = border {
                    let inner_cov = (0.5 - (dist + bw)).clamp(0.0, 1.0);
                    let border_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
                    let blended = if inner_cov >= 0.999 {
                        pack_bgr(fill)
                    } else {
                        let tmp = blend_over(dst, fill, inner_cov);
                        blend_over(tmp, bc, border_cov)
                    };
                    self.pixels[row + px as usize] = blended;
                } else if outer_cov >= 0.999 {
                    self.pixels[row + px as usize] = pack_bgr(fill);
                } else {
                    self.pixels[row + px as usize] = blend_over(dst, fill, outer_cov);
                }
            }
        }
    }

    fn circle(&mut self, cx_dip: f32, cy_dip: f32, r_dip: f32, color: Rgb) {
        let cx = cx_dip * self.scale;
        let cy = cy_dip * self.scale;
        let rad = r_dip * self.scale;
        let ix0 = ((cx - rad).floor() as i32 - 1).max(0);
        let iy0 = ((cy - rad).floor() as i32 - 1).max(self.clip_y_min_px.max(0));
        let ix1 = ((cx + rad).ceil() as i32 + 1).min(self.w_px);
        let iy1 = ((cy + rad).ceil() as i32 + 1).min(self.clip_y_max_px.min(self.h_px));
        let stride = self.w_px as usize;
        for py in iy0..iy1 {
            let dy = py as f32 + 0.5 - cy;
            let row = (py as usize) * stride;
            for px in ix0..ix1 {
                let dx = px as f32 + 0.5 - cx;
                let dist = dx.hypot(dy) - rad;
                if dist >= 0.75 {
                    continue;
                }
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                let idx = row + px as usize;
                self.pixels[idx] = if cov >= 0.999 {
                    pack_bgr(color)
                } else {
                    blend_over(self.pixels[idx], color, cov)
                };
            }
        }
    }

    fn hline(&mut self, x_dip: f32, y_dip: f32, w_dip: f32, color: Rgb) {
        self.rounded_rect(DipRect::new(x_dip, y_dip, w_dip, 1.0), 0.0, color, None);
    }

    fn text(&self, text: &str, r: DipRect, font: HFONT, color: Rgb, align: u32) {
        if r.y * self.scale >= self.clip_y_max_px as f32
            || (r.y + r.h) * self.scale <= self.clip_y_min_px as f32
        {
            return;
        }
        let wide: Vec<u16> = text.encode_utf16().collect();
        if wide.is_empty() {
            return;
        }
        let mut rc = RECT {
            left: (r.x * self.scale).round() as i32,
            top: (r.y * self.scale).round() as i32,
            right: ((r.x + r.w) * self.scale).round() as i32,
            bottom: ((r.y + r.h) * self.scale).round() as i32,
        };
        unsafe {
            let prev = SelectObject(self.dc, font);
            SetBkMode(self.dc, TRANSPARENT as i32);
            SetTextColor(self.dc, colorref(color));
            let _ = DrawTextW(
                self.dc,
                wide.as_ptr(),
                wide.len() as i32,
                &mut rc,
                align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            SelectObject(self.dc, prev);
        }
    }
}

#[inline]
fn pack_bgr(c: Rgb) -> u32 {
    0xFF00_0000 | (u32::from(c.0) << 16) | (u32::from(c.1) << 8) | u32::from(c.2)
}

#[inline]
fn colorref(c: Rgb) -> u32 {
    u32::from(c.0) | (u32::from(c.1) << 8) | (u32::from(c.2) << 16)
}

#[inline]
fn blend_over(dst: u32, src: Rgb, alpha: f32) -> u32 {
    let a = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    let dr = ((dst >> 16) & 0xFF) as f32;
    let dg = ((dst >> 8) & 0xFF) as f32;
    let db = (dst & 0xFF) as f32;
    let r = (f32::from(src.0) * a + dr * inv + 0.5) as u32;
    let g = (f32::from(src.1) * a + dg * inv + 0.5) as u32;
    let b = (f32::from(src.2) * a + db * inv + 0.5) as u32;
    0xFF00_0000 | (r.min(255) << 16) | (g.min(255) << 8) | b.min(255)
}

fn paint_flyout(hwnd: HWND) {
    let render_data = FLYOUT.with(|slot| {
        let borrow = slot.borrow();
        let st = borrow.as_ref()?;
        Some((
            st.dpi,
            st.width_dip,
            st.height_dip,
            st.active_tab,
            st.scroll_y,
            st.hovered_idx,
            st.pressed_idx,
            st.snapshot.clone(),
        ))
    });

    let mut ps: PAINTSTRUCT = unsafe { zeroed() };
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_null() {
        return;
    }

    let Some((dpi, w_dip, h_dip, active_tab, scroll_y, hovered, pressed, snapshot)) = render_data
    else {
        unsafe {
            EndPaint(hwnd, &ps);
        }
        return;
    };

    let scale = (dpi as f32) / 96.0;
    let w_px = (w_dip * scale).round().max(1.0) as i32;
    let h_px = (h_dip * scale).round().max(1.0) as i32;

    let mut new_regions: Vec<HitRegion> = Vec::with_capacity(48);
    let mut new_max_scroll: f32 = 0.0;

    unsafe {
        let mem_dc = CreateCompatibleDC(hdc);
        if !mem_dc.is_null() {
            let mut bmi: BITMAPINFO = zeroed();
            bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w_px;
            bmi.bmiHeader.biHeight = -h_px;
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;

            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let hbmp =
                CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if !hbmp.is_null() && !bits.is_null() {
                let old_bmp = SelectObject(mem_dc, hbmp);
                let pixels =
                    std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w_px * h_px) as usize);
                let fonts = Fonts::create(scale);

                let mut canvas = Canvas {
                    pixels,
                    w_px,
                    h_px,
                    scale,
                    dc: mem_dc,
                    clip_y_min_px: 0,
                    clip_y_max_px: h_px,
                    saved_dc: 0,
                };
                canvas.clear(BG_CANVAS);

                if let Some(snap) = snapshot.as_ref() {
                    draw_flyout_ui(
                        &mut canvas,
                        &fonts,
                        snap,
                        w_dip,
                        h_dip,
                        active_tab,
                        scroll_y,
                        hovered,
                        pressed,
                        &mut new_regions,
                        &mut new_max_scroll,
                    );
                }

                let _ = BitBlt(hdc, 0, 0, w_px, h_px, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(hbmp);
            }
            DeleteDC(mem_dc);
        }
        EndPaint(hwnd, &ps);
    }

    FLYOUT.with(|slot| {
        if let Some(st) = slot.borrow_mut().as_mut() {
            st.regions = new_regions;
            st.max_scroll_y = new_max_scroll;
            if st.scroll_y > new_max_scroll {
                st.scroll_y = new_max_scroll;
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn draw_flyout_ui(
    c: &mut Canvas<'_>,
    f: &Fonts,
    snap: &FlyoutSnapshot,
    w: f32,
    h: f32,
    active_tab: FlyoutTab,
    scroll_y: f32,
    hovered: Option<usize>,
    pressed: Option<usize>,
    regions: &mut Vec<HitRegion>,
    max_scroll_y: &mut f32,
) {
    let content_w = w - PAD_DIP * 2.0;

    // ------------------------------------------------------------------------
    // 1. HEADER
    // ------------------------------------------------------------------------
    let (badge_bg, badge_fg, state_label) = if snap.paused {
        (AMBER_SOFT, AMBER, "Paused")
    } else if snap.fullscreen_suppressed {
        (VIOLET_SOFT, VIOLET, "Game Active")
    } else if snap.builtin_paused {
        (AMBER_SOFT, AMBER, "Built-in Pause")
    } else {
        (ACCENT_SOFT_BG, ACCENT_SKY, "Active")
    };

    // Emblem badge (36x36 rounded square)
    let badge = DipRect::new(PAD_DIP, 14.0, 36.0, 36.0);
    c.rounded_rect(badge, 10.0, badge_bg, Some(BORDER_SUBTLE));
    draw_dwindle_glyph(c, badge.x + 8.0, badge.y + 8.0, 20.0, badge_fg);

    // Title & subtitle
    c.text(
        "SpaceWin",
        DipRect::new(PAD_DIP + 46.0, 13.0, 120.0, 20.0),
        f.title,
        TEXT_PRIMARY,
        DT_LEFT,
    );
    let ver_pill = DipRect::new(PAD_DIP + 132.0, 16.0, 44.0, 16.0);
    c.rounded_rect(ver_pill, 5.0, BG_PILL, None);
    c.text(
        &format!("v{}", snap.version),
        ver_pill,
        f.small,
        TEXT_SECONDARY,
        DT_CENTER,
    );

    let sp_suffix = if snap.scratchpad_count > 0 {
        format!(" · {} stash", snap.scratchpad_count)
    } else {
        String::new()
    };
    let sub = format!(
        "{} · {} display{} · {} tile{}{}",
        state_label,
        snap.displays.len(),
        if snap.displays.len() == 1 { "" } else { "s" },
        snap.tiled_count,
        if snap.tiled_count == 1 { "" } else { "s" },
        sp_suffix
    );
    c.text(
        &sub,
        DipRect::new(PAD_DIP + 46.0, 34.0, 210.0, 16.0),
        f.small,
        TEXT_SECONDARY,
        DT_LEFT,
    );

    // Primary Pause/Resume pill on right
    let pause_rect = DipRect::new(w - PAD_DIP - 88.0, 18.0, 88.0, 28.0);
    if snap.scratchpad_count > 0 {
        let sp_rect = DipRect::new(pause_rect.x - 74.0, 21.0, 68.0, 22.0);
        draw_button(
            c,
            f,
            sp_rect,
            &format!("Stash ({})", snap.scratchpad_count),
            false,
            hovered,
            pressed,
            regions,
            HitTarget::Action(FlyoutAction::ScratchpadToggle),
        );
    }
    let pause_idx = push_region(regions, pause_rect, HitTarget::Action(FlyoutAction::TogglePause));
    let pause_is_hov = hovered == Some(pause_idx);
    let pause_is_prs = pressed == Some(pause_idx);
    let (p_bg, p_border, p_fg, p_text) = if snap.paused {
        (
            if pause_is_prs {
                ACCENT_BLUE
            } else if pause_is_hov {
                ACCENT_BLUE_HOVER
            } else {
                ACCENT_BLUE
            },
            Some(ACCENT_BORDER),
            WHITE,
            "Resume",
        )
    } else {
        (
            if pause_is_prs {
                BG_PILL_PRESS
            } else if pause_is_hov {
                AMBER_SOFT
            } else {
                BG_PILL
            },
            Some(if pause_is_hov { AMBER } else { BORDER_SUBTLE }),
            if pause_is_hov { AMBER } else { TEXT_PRIMARY },
            "Pause",
        )
    };
    c.rounded_rect(pause_rect, 8.0, p_bg, p_border);
    c.circle(
        pause_rect.x + 15.0,
        pause_rect.y + pause_rect.h * 0.5,
        3.5,
        if snap.paused { WHITE } else { GREEN },
    );
    c.text(
        p_text,
        DipRect::new(pause_rect.x + 22.0, pause_rect.y, pause_rect.w - 26.0, pause_rect.h),
        f.small_semi,
        p_fg,
        DT_CENTER,
    );

    // ------------------------------------------------------------------------
    // 2. SEGMENTED TAB BAR
    // ------------------------------------------------------------------------
    let tab_bar = DipRect::new(PAD_DIP, HEADER_HEIGHT_DIP, content_w, 30.0);
    c.rounded_rect(tab_bar, 9.0, BG_TRACK, Some(BORDER_SUBTLE));
    let tab_w = (tab_bar.w - 6.0) / 3.0;
    let tabs = [
        (FlyoutTab::Control, "Control".to_owned()),
        (FlyoutTab::Windows, format!("Windows ({})", snap.windows.len())),
        (FlyoutTab::Keys, "Hotkeys".to_owned()),
    ];
    for (i, (tab_id, label)) in tabs.into_iter().enumerate() {
        let tr = DipRect::new(tab_bar.x + 3.0 + (i as f32) * tab_w, tab_bar.y + 3.0, tab_w, 24.0);
        let idx = push_region(regions, tr, HitTarget::SwitchTab(tab_id));
        let is_active = active_tab == tab_id;
        let is_hov = hovered == Some(idx);
        if is_active {
            c.rounded_rect(tr, 7.0, BG_PILL_HOVER, Some(BORDER_STRONG));
        } else if is_hov {
            c.rounded_rect(tr, 7.0, BG_CARD, None);
        }
        c.text(
            &label,
            tr,
            f.small_semi,
            if is_active { TEXT_PRIMARY } else { TEXT_SECONDARY },
            DT_CENTER,
        );
    }

    // ------------------------------------------------------------------------
    // 3. BODY AREA (Per Active Tab)
    // ------------------------------------------------------------------------
    let body_top = HEADER_HEIGHT_DIP + TAB_BAR_HEIGHT_DIP + 4.0;
    let body_bottom = h - FOOTER_HEIGHT_DIP - 4.0;
    let body_h = (body_bottom - body_top).max(120.0);

    match active_tab {
        FlyoutTab::Control => {
            c.set_clip_dip(body_top, body_bottom);
            let total_h = draw_control_tab(
                c,
                f,
                snap,
                PAD_DIP,
                body_top - scroll_y,
                content_w,
                hovered,
                pressed,
                regions,
            );
            c.reset_clip();
            *max_scroll_y = (total_h - body_h).max(0.0);
            draw_scrollbar(c, w - 7.0, body_top, body_h, scroll_y, *max_scroll_y);
        }
        FlyoutTab::Windows => {
            c.set_clip_dip(body_top, body_bottom);
            let total_h = draw_windows_tab(
                c,
                f,
                snap,
                PAD_DIP,
                body_top - scroll_y,
                content_w,
                body_top,
                body_bottom,
                hovered,
                pressed,
                regions,
            );
            c.reset_clip();
            *max_scroll_y = (total_h - body_h).max(0.0);
            draw_scrollbar(c, w - 7.0, body_top, body_h, scroll_y, *max_scroll_y);
        }
        FlyoutTab::Keys => {
            c.set_clip_dip(body_top, body_bottom);
            let total_h = draw_keys_tab(
                c,
                f,
                snap,
                PAD_DIP,
                body_top - scroll_y,
                content_w,
            );
            c.reset_clip();
            *max_scroll_y = (total_h - body_h).max(0.0);
            draw_scrollbar(c, w - 7.0, body_top, body_h, scroll_y, *max_scroll_y);
        }
    }

    // ------------------------------------------------------------------------
    // 4. PERSISTENT FOOTER BAR
    // ------------------------------------------------------------------------
    let footer_y = h - FOOTER_HEIGHT_DIP;
    c.hline(PAD_DIP, footer_y, content_w, BORDER_SUBTLE);

    let btn_y = footer_y + 10.0;
    let btn_h = 26.0;
    let mut fx = PAD_DIP;
    let footer_left = [
        ("Config", 58.0, FlyoutAction::OpenConfig),
        ("Reload", 60.0, FlyoutAction::ReloadConfig),
        ("Log", 44.0, FlyoutAction::OpenLog),
    ];
    for (label, bw, action) in footer_left {
        let r = DipRect::new(fx, btn_y, bw, btn_h);
        draw_button(c, f, r, label, false, hovered, pressed, regions, HitTarget::Action(action));
        fx += bw + 6.0;
    }

    // Optional compact feedback notice between footer buttons and Quit
    if let Some(notice) = snap.status_notice.as_deref() {
        let notice_w = (w - PAD_DIP - 56.0 - fx - 6.0).max(0.0);
        if notice_w > 32.0 {
            c.text(
                notice,
                DipRect::new(fx + 2.0, btn_y, notice_w, btn_h),
                f.small,
                ACCENT_SKY,
                DT_LEFT,
            );
        }
    }

    // Quit button on right
    let quit_r = DipRect::new(w - PAD_DIP - 54.0, btn_y, 54.0, btn_h);
    let q_idx = push_region(regions, quit_r, HitTarget::Action(FlyoutAction::Quit));
    let q_hov = hovered == Some(q_idx);
    let q_prs = pressed == Some(q_idx);
    c.rounded_rect(
        quit_r,
        7.0,
        if q_prs {
            CORAL_SOFT
        } else if q_hov {
            CORAL_HOVER
        } else {
            CORAL_SOFT
        },
        Some(if q_hov { CORAL } else { Rgb(0x55, 0x2B, 0x31) }),
    );
    c.text("Quit", quit_r, f.small_semi, CORAL, DT_CENTER);
}

#[allow(clippy::too_many_arguments)]
fn draw_control_tab(
    c: &mut Canvas<'_>,
    f: &Fonts,
    snap: &FlyoutSnapshot,
    x: f32,
    start_y: f32,
    w: f32,
    hovered: Option<usize>,
    pressed: Option<usize>,
    regions: &mut Vec<HitRegion>,
) -> f32 {
    let mut y = start_y;
    // --- Optional config parse warning banner ---
    if let Some(err) = snap.config_error.as_deref() {
        let banner = DipRect::new(x, y, w, 26.0);
        c.rounded_rect(banner, 8.0, CORAL_SOFT, Some(CORAL));
        c.text(
            &format!("Config error (kept last valid): {err}"),
            DipRect::new(banner.x + 10.0, banner.y, banner.w - 20.0, banner.h),
            f.small_semi,
            CORAL,
            DT_LEFT,
        );
        y += 34.0;
    }

    // --- Numbered Workspaces Strip (Spaceman 1..10 parity) ---
    if snap.workspace_mode.is_enabled() {
        let header = if snap.virtual_desktop_count > 1 {
            format!(
                "WORKSPACES  ·  WIN DESKTOP {}/{}",
                snap.virtual_desktop_index, snap.virtual_desktop_count
            )
        } else {
            "WORKSPACES".to_owned()
        };
        c.text(&header, DipRect::new(x + 2.0, y, w, 14.0), f.section, TEXT_MUTED, DT_LEFT);
        y += 17.0;

        let pill_gap = 4.0;
        let pill_w = (w - pill_gap * 9.0) / 10.0;
        let pill_h = 22.0;
        for (i, ws) in (1u8..=10u8).enumerate() {
            let pr = DipRect::new(x + (i as f32) * (pill_w + pill_gap), y, pill_w, pill_h);
            let is_active = snap
                .displays
                .iter()
                .any(|d| !d.ignored && d.active_workspace == ws);
            let is_occupied = snap
                .displays
                .iter()
                .any(|d| !d.ignored && d.occupied_workspaces.contains(&ws));
            let label = workspace_key_label(ws);
            let idx = push_region(regions, pr, HitTarget::Action(FlyoutAction::SwitchWorkspace(ws)));
            let hov = hovered == Some(idx);
            let prs = pressed == Some(idx);
            let bg = if is_active {
                if hov { ACCENT_BLUE_HOVER } else { ACCENT_BLUE }
            } else if is_occupied {
                if hov { ACCENT_SOFT_HOVER } else { ACCENT_SOFT_BG }
            } else if prs {
                BG_PILL_PRESS
            } else if hov {
                BG_PILL_HOVER
            } else {
                BG_CARD
            };
            let border = if is_active {
                Some(ACCENT_SKY)
            } else if is_occupied {
                Some(ACCENT_BORDER)
            } else if hov {
                Some(BORDER_STRONG)
            } else {
                Some(BORDER_SUBTLE)
            };
            c.rounded_rect(pr, 6.0, bg, border);
            c.text(
                label,
                pr,
                f.small_semi,
                if is_active {
                    WHITE
                } else if is_occupied {
                    ACCENT_SKY
                } else {
                    TEXT_SECONDARY
                },
                DT_CENTER,
            );
        }
        y += pill_h + 10.0;
    }

    // --- Layout Mode Cards ---
    c.text("LAYOUT MODE", DipRect::new(x + 2.0, y, w, 14.0), f.section, TEXT_MUTED, DT_LEFT);
    y += 18.0;

    let card_gap = 8.0;
    let card_w = (w - card_gap) * 0.5;
    let card_h = 58.0;

    for (i, (mode, title, desc)) in [
        (LayoutMode::Dwindle, "Dwindle", "Auto longest-side split"),
        (LayoutMode::Columns, "Columns", "Equal vertical columns"),
    ]
    .into_iter()
    .enumerate()
    {
        let r = DipRect::new(x + (i as f32) * (card_w + card_gap), y, card_w, card_h);
        let idx = push_region(regions, r, HitTarget::Action(FlyoutAction::SetLayout(mode)));
        let active = snap.layout == mode;
        let hov = hovered == Some(idx);
        let prs = pressed == Some(idx);
        let bg = if active {
            if hov { ACCENT_SOFT_HOVER } else { ACCENT_SOFT_BG }
        } else if prs {
            BG_PILL_PRESS
        } else if hov {
            BG_PILL
        } else {
            BG_CARD
        };
        let border = if active {
            Some(ACCENT_BORDER)
        } else if hov {
            Some(BORDER_STRONG)
        } else {
            Some(BORDER_SUBTLE)
        };
        c.rounded_rect(r, 10.0, bg, border);

        let glyph_col = if active { ACCENT_SKY } else { TEXT_SECONDARY };
        if mode == LayoutMode::Dwindle {
            draw_dwindle_glyph(c, r.x + 12.0, r.y + 17.0, 24.0, glyph_col);
        } else {
            draw_columns_glyph(c, r.x + 12.0, r.y + 17.0, 24.0, glyph_col);
        }

        c.text(
            title,
            DipRect::new(r.x + 44.0, r.y + 12.0, r.w - 52.0, 18.0),
            f.body_semi,
            TEXT_PRIMARY,
            DT_LEFT,
        );
        c.text(
            desc,
            DipRect::new(r.x + 44.0, r.y + 31.0, r.w - 52.0, 15.0),
            f.small,
            if active { ACCENT_SKY } else { TEXT_SECONDARY },
            DT_LEFT,
        );
    }
    y += card_h + 12.0;

    // --- Quick Actions 2x2 ---
    c.text("QUICK ACTIONS", DipRect::new(x + 2.0, y, w, 14.0), f.section, TEXT_MUTED, DT_LEFT);
    y += 18.0;

    let act_h = 32.0;
    let act_gap = 8.0;
    let act_w = (w - act_gap) * 0.5;
    let quick = [
        ("Retile All", "Alt+Shift+R", FlyoutAction::Retile),
        ("Restore Frames", "Un-tile", FlyoutAction::Restore),
        ("Balance Split", "Alt+Shift+B", FlyoutAction::Balance),
        ("Flip Root Axis", "Alt+/", FlyoutAction::FlipAxis),
    ];
    for (i, (label, hint, action)) in quick.into_iter().enumerate() {
        let col = (i % 2) as f32;
        let row = (i / 2) as f32;
        let r = DipRect::new(x + col * (act_w + act_gap), y + row * (act_h + 6.0), act_w, act_h);
        let idx = push_region(regions, r, HitTarget::Action(action));
        let hov = hovered == Some(idx);
        let prs = pressed == Some(idx);
        c.rounded_rect(
            r,
            8.0,
            if prs {
                BG_PILL_PRESS
            } else if hov {
                BG_PILL_HOVER
            } else {
                BG_PILL
            },
            Some(if hov { BORDER_STRONG } else { BORDER_SUBTLE }),
        );
        c.text(
            label,
            DipRect::new(r.x + 10.0, r.y, r.w - 78.0, r.h),
            f.small_semi,
            TEXT_PRIMARY,
            DT_LEFT,
        );
        c.text(
            hint,
            DipRect::new(r.x + r.w - 76.0, r.y, 68.0, r.h),
            f.small,
            TEXT_MUTED,
            DT_RIGHT,
        );
    }
    y += act_h * 2.0 + 6.0 + 12.0;

    // --- Spacing & 4K Centering Card ---
    c.text(
        "SPACING & 4K CENTERING",
        DipRect::new(x + 2.0, y, w, 14.0),
        f.section,
        TEXT_MUTED,
        DT_LEFT,
    );
    y += 18.0;

    let sp_card = DipRect::new(x, y, w, 108.0);
    c.rounded_rect(sp_card, 10.0, BG_CARD, Some(BORDER_SUBTLE));

    // Row 1: Inner Gap stepper
    draw_stepper_row(
        c,
        f,
        x + 12.0,
        y + 8.0,
        w - 24.0,
        "Inner Gap",
        &format!("{} px", snap.gaps_inner),
        FlyoutAction::AdjustInnerGap(-4),
        FlyoutAction::AdjustInnerGap(4),
        hovered,
        pressed,
        regions,
    );
    c.hline(x + 12.0, y + 38.0, w - 24.0, BORDER_SUBTLE);

    // Row 2: Outer Gap stepper
    draw_stepper_row(
        c,
        f,
        x + 12.0,
        y + 42.0,
        w - 24.0,
        "Outer Margin",
        &format!("{} px", snap.gaps_outer),
        FlyoutAction::AdjustOuterGap(-4),
        FlyoutAction::AdjustOuterGap(4),
        hovered,
        pressed,
        regions,
    );
    c.hline(x + 12.0, y + 72.0, w - 24.0, BORDER_SUBTLE);

    // Row 3: Single window max width presets
    c.text(
        "Lone Window Width",
        DipRect::new(x + 12.0, y + 76.0, 140.0, 26.0),
        f.body,
        TEXT_PRIMARY,
        DT_LEFT,
    );
    let presets = [(0, "Full"), (1920, "1920"), (2560, "2560"), (3000, "3000")];
    let pill_w = 48.0;
    let pill_gap = 4.0;
    let total_pills_w = (presets.len() as f32) * pill_w + ((presets.len() - 1) as f32) * pill_gap;
    let mut px = x + w - 12.0 - total_pills_w;
    for (val, label) in presets {
        let pr = DipRect::new(px, y + 78.0, pill_w, 22.0);
        let active = snap.single_window_max_width == val;
        draw_button(
            c,
            f,
            pr,
            label,
            active,
            hovered,
            pressed,
            regions,
            HitTarget::Action(FlyoutAction::SetSingleMaxWidth(val)),
        );
        px += pill_w + pill_gap;
    }
    y += sp_card.h + 10.0;

    // --- Behavior Toggles Card ---
    let tog_card = DipRect::new(x, y, w, 224.0);
    c.rounded_rect(tog_card, 10.0, BG_CARD, Some(BORDER_SUBTLE));
    draw_toggle_row(
        c,
        f,
        x + 12.0,
        y + 4.0,
        w - 24.0,
        "Auto-pause on fullscreen games",
        snap.auto_pause_fullscreen,
        FlyoutAction::ToggleAutoPauseFullscreen,
        hovered,
        regions,
    );
    c.hline(x + 12.0, y + 34.0, w - 24.0, BORDER_SUBTLE);
    draw_toggle_row(
        c,
        f,
        x + 12.0,
        y + 36.0,
        w - 24.0,
        "Recency-aware directional focus",
        snap.recent_focus,
        FlyoutAction::ToggleRecentFocus,
        hovered,
        regions,
    );
    c.hline(x + 12.0, y + 66.0, w - 24.0, BORDER_SUBTLE);
    draw_toggle_row(
        c,
        f,
        x + 12.0,
        y + 68.0,
        w - 24.0,
        "Restore window frames on quit",
        snap.restore_on_quit,
        FlyoutAction::ToggleRestoreOnQuit,
        hovered,
        regions,
    );
    c.hline(x + 12.0, y + 98.0, w - 24.0, BORDER_SUBTLE);
    draw_toggle_row(
        c,
        f,
        x + 12.0,
        y + 100.0,
        w - 24.0,
        "Focus follows mouse",
        snap.focus_follows_mouse,
        FlyoutAction::ToggleFocusFollowsMouse,
        hovered,
        regions,
    );
    c.hline(x + 12.0, y + 130.0, w - 24.0, BORDER_SUBTLE);
    // Row 5: Action HUD toggle + Top/Bottom edge pill (Spaceman hud_position parity)
    c.text(
        "Action HUD",
        DipRect::new(x + 12.0, y + 132.0, 120.0, 28.0),
        f.body,
        TEXT_PRIMARY,
        DT_LEFT,
    );
    let edge_label = match snap.hud_position {
        HudPosition::Top => "Top",
        HudPosition::Bottom => "Bottom",
    };
    draw_button(
        c,
        f,
        DipRect::new(x + w - 118.0, y + 135.0, 56.0, 22.0),
        edge_label,
        false,
        hovered,
        pressed,
        regions,
        HitTarget::Action(FlyoutAction::ToggleHudPosition),
    );
    draw_button(
        c,
        f,
        DipRect::new(x + w - 58.0, y + 135.0, 46.0, 22.0),
        if snap.show_hud { "On" } else { "Off" },
        snap.show_hud,
        hovered,
        pressed,
        regions,
        HitTarget::Action(FlyoutAction::ToggleShowHud),
    );
    c.hline(x + 12.0, y + 162.0, w - 24.0, BORDER_SUBTLE);
    // Row 6: Pointer Follow mode (Off / Display / Window) + Built-in Pause pill
    c.text(
        "Pointer / Built-in",
        DipRect::new(x + 12.0, y + 164.0, 130.0, 26.0),
        f.body,
        TEXT_PRIMARY,
        DT_LEFT,
    );
    let mff_label = match snap.mouse_follows_focus {
        MouseFollowsFocus::Off => "Follow: Off",
        MouseFollowsFocus::Display => "Follow: Disp",
        MouseFollowsFocus::Window => "Follow: Win",
    };
    draw_button(
        c,
        f,
        DipRect::new(x + w - 180.0, y + 166.0, 86.0, 22.0),
        mff_label,
        snap.mouse_follows_focus.is_enabled(),
        hovered,
        pressed,
        regions,
        HitTarget::Action(FlyoutAction::CycleMouseFollowsFocus),
    );
    draw_button(
        c,
        f,
        DipRect::new(x + w - 90.0, y + 166.0, 78.0, 22.0),
        if snap.pause_on_builtin_display { "Built-in Off" } else { "Built-in On" },
        snap.pause_on_builtin_display,
        hovered,
        pressed,
        regions,
        HitTarget::Action(FlyoutAction::TogglePauseOnBuiltin),
    );
    c.hline(x + 12.0, y + 193.0, w - 24.0, BORDER_SUBTLE);
    // Row 7: Tier 2 Spaceman Parity Pills (Workspace Mode / Window Memory / Alt+Shift Overlay)
    let tier2_gap = 6.0;
    let tier2_w = (w - 24.0 - tier2_gap * 2.0) / 3.0;
    let ws_lbl = match snap.workspace_mode {
        WorkspaceMode::Spaceman => "WS: Lanes",
        WorkspaceMode::PerMonitor => "WS: Per-Mon",
        WorkspaceMode::Disabled => "WS: Off",
    };
    draw_button(
        c,
        f,
        DipRect::new(x + 12.0, y + 197.0, tier2_w, 22.0),
        ws_lbl,
        snap.workspace_mode.is_enabled(),
        hovered,
        pressed,
        regions,
        HitTarget::Action(FlyoutAction::CycleWorkspaceMode),
    );
    let mem_lbl = if snap.window_memory {
        format!("Mem: {} app", snap.window_memory_apps)
    } else {
        "Mem: Off".to_owned()
    };
    draw_button(
        c,
        f,
        DipRect::new(x + 12.0 + tier2_w + tier2_gap, y + 197.0, tier2_w, 22.0),
        &mem_lbl,
        snap.window_memory,
        hovered,
        pressed,
        regions,
        HitTarget::Action(FlyoutAction::ToggleWindowMemory),
    );
    draw_button(
        c,
        f,
        DipRect::new(x + 12.0 + (tier2_w + tier2_gap) * 2.0, y + 197.0, tier2_w, 22.0),
        if snap.window_overlay { "Overlay: On" } else { "Overlay: Off" },
        snap.window_overlay,
        hovered,
        pressed,
        regions,
        HitTarget::Action(FlyoutAction::ToggleWindowOverlay),
    );
    y += tog_card.h + 8.0;
    y - start_y
}

#[allow(clippy::too_many_arguments)]
fn draw_windows_tab(
    c: &mut Canvas<'_>,
    f: &Fonts,
    snap: &FlyoutSnapshot,
    x: f32,
    start_y: f32,
    w: f32,
    clip_top: f32,
    clip_bottom: f32,
    hovered: Option<usize>,
    pressed: Option<usize>,
    regions: &mut Vec<HitRegion>,
) -> f32 {
    let mut y = start_y;

    // Displays summary card
    c.text("MONITORS", DipRect::new(x + 2.0, y, w - 70.0, 14.0), f.section, TEXT_MUTED, DT_LEFT);
    let ref_r = DipRect::new(x + w - 62.0, y - 3.0, 62.0, 20.0);
    if ref_r.y + ref_r.h > clip_top && ref_r.y < clip_bottom {
        draw_button(
            c,
            f,
            ref_r,
            "Refresh",
            false,
            hovered,
            pressed,
            regions,
            HitTarget::Action(FlyoutAction::Refresh),
        );
    }
    y += 20.0;

    let disp_card_h = (snap.displays.len().max(1) as f32) * 34.0 + 8.0;
    c.rounded_rect(DipRect::new(x, y, w, disp_card_h), 10.0, BG_CARD, Some(BORDER_SUBTLE));
    let mut dy = y + 4.0;
    if snap.displays.is_empty() {
        c.text(
            "No active displays detected",
            DipRect::new(x + 12.0, dy, w - 24.0, 28.0),
            f.body,
            TEXT_SECONDARY,
            DT_LEFT,
        );
    } else {
        for (i, d) in snap.displays.iter().enumerate() {
            if i > 0 {
                c.hline(x + 12.0, dy, w - 24.0, BORDER_SUBTLE);
            }
            draw_live_mini_layout(
                c,
                x + 10.0,
                dy + 9.0,
                22.0,
                16.0,
                &d.tiles,
                d.monocle,
                d.ignored || snap.paused,
            );
            c.text(
                &d.name,
                DipRect::new(x + 38.0, dy + 2.0, 122.0, 16.0),
                f.small_semi,
                if d.ignored { TEXT_SECONDARY } else { TEXT_PRIMARY },
                DT_LEFT,
            );
            let spec = if snap.workspace_mode.is_enabled() && !d.ignored {
                format!("{}×{} · {}% · WS {}", d.width, d.height, d.scale_pct, d.active_workspace)
            } else {
                format!("{}×{} · {}%", d.width, d.height, d.scale_pct)
            };
            c.text(
                &spec,
                DipRect::new(x + 38.0, dy + 17.0, 122.0, 14.0),
                f.small,
                TEXT_MUTED,
                DT_LEFT,
            );

            let row_visible = dy + 34.0 > clip_top && dy < clip_bottom;
            // Per-monitor layout toggle pill
            let lay_r = DipRect::new(x + w - 134.0, dy + 6.0, 58.0, 22.0);
            let lay_txt = if d.layout == LayoutMode::Columns { "Columns" } else { "Dwindle" };
            if row_visible {
                draw_button(
                    c,
                    f,
                    lay_r,
                    lay_txt,
                    false,
                    hovered,
                    pressed,
                    regions,
                    HitTarget::Action(FlyoutAction::CycleMonitorLayout(
                        d.match_key.clone(),
                        d.layout,
                    )),
                );
            }

            // Per-monitor tile count / ignore toggle pill
            let badge_txt = if d.ignored {
                "Ignored".to_owned()
            } else if d.monocle {
                "Monocle".to_owned()
            } else {
                format!("{} tile{}", d.tile_count, if d.tile_count == 1 { "" } else { "s" })
            };
            let pill = DipRect::new(x + w - 72.0, dy + 6.0, 62.0, 22.0);
            if row_visible {
                let idx = push_region(
                    regions,
                    pill,
                    HitTarget::Action(FlyoutAction::ToggleMonitorIgnore(
                        d.match_key.clone(),
                        d.ignored,
                    )),
                );
                let hov = hovered == Some(idx);
                let (bg, border, fg) = if d.ignored {
                    (
                        if hov { AMBER_SOFT } else { BG_TRACK },
                        Some(if hov { AMBER } else { BORDER_SUBTLE }),
                        AMBER,
                    )
                } else if d.monocle {
                    (VIOLET_SOFT, Some(VIOLET), VIOLET)
                } else {
                    (
                        if hov { BG_PILL_HOVER } else { BG_PILL },
                        Some(if hov { BORDER_STRONG } else { BORDER_SUBTLE }),
                        TEXT_PRIMARY,
                    )
                };
                c.rounded_rect(pill, 7.0, bg, border);
                c.text(&badge_txt, pill, f.small_semi, fg, DT_CENTER);
            }
            dy += 34.0;
        }
    }
    y += disp_card_h + 12.0;

    // Tracked windows list
    let header_txt = format!(
        "WINDOWS ({} TILED · {} FLOATED)",
        snap.tiled_count, snap.manual_float_count
    );
    c.text(&header_txt, DipRect::new(x + 2.0, y, w, 14.0), f.section, TEXT_MUTED, DT_LEFT);
    y += 18.0;

    if snap.windows.is_empty() {
        let empty = DipRect::new(x, y, w, 52.0);
        c.rounded_rect(empty, 10.0, BG_CARD, Some(BORDER_SUBTLE));
        c.text(
            "No tiled or manually floated windows right now.",
            DipRect::new(x + 12.0, y, w - 24.0, 52.0),
            f.body,
            TEXT_SECONDARY,
            DT_CENTER,
        );
        y += 58.0;
    } else {
        for win in &snap.windows {
            let row_r = DipRect::new(x, y, w, 40.0);
            let visible_in_clip = row_r.y + row_r.h > clip_top && row_r.y < clip_bottom;
            let row_idx = if visible_in_clip {
                Some(push_region(
                    regions,
                    row_r,
                    HitTarget::Action(FlyoutAction::FocusWindow(win.hwnd)),
                ))
            } else {
                None
            };
            let is_hov = row_idx.is_some() && hovered == row_idx;
            c.rounded_rect(
                row_r,
                8.0,
                if is_hov { BG_PILL } else { BG_CARD },
                Some(if win.focused {
                    ACCENT_BORDER
                } else {
                    BORDER_SUBTLE
                }),
            );

            // Status dot
            c.circle(
                row_r.x + 12.0,
                row_r.y + 20.0,
                3.5,
                if win.pinned {
                    VIOLET
                } else if win.floated {
                    AMBER
                } else {
                    ACCENT_SKY
                },
            );

            // Text area (leaves room for action pills on right)
            let right_reserve = if win.floated { 96.0 } else { 142.0 };
            let text_w = (row_r.w - 24.0 - right_reserve).max(70.0);
            let title = if win.title.is_empty() {
                win.exe.as_str()
            } else {
                win.title.as_str()
            };
            c.text(
                title,
                DipRect::new(row_r.x + 22.0, row_r.y + 4.0, text_w, 17.0),
                f.small_semi,
                TEXT_PRIMARY,
                DT_LEFT,
            );
            let meta = format!(
                "{} · {}{}",
                win.exe,
                win.monitor_name,
                if win.pinned {
                    " · Pinned"
                } else if win.floated {
                    " · Floating"
                } else {
                    ""
                }
            );
            c.text(
                &meta,
                DipRect::new(row_r.x + 22.0, row_r.y + 21.0, text_w, 14.0),
                f.small,
                if win.pinned {
                    VIOLET
                } else if win.floated {
                    AMBER
                } else {
                    TEXT_MUTED
                },
                DT_LEFT,
            );

            // Action pills
            if visible_in_clip {
                if win.floated {
                    let pin_r = DipRect::new(row_r.x + row_r.w - 92.0, row_r.y + 9.0, 38.0, 22.0);
                    draw_button(
                        c,
                        f,
                        pin_r,
                        if win.pinned { "Unpin" } else { "Pin" },
                        win.pinned,
                        hovered,
                        pressed,
                        regions,
                        HitTarget::Action(FlyoutAction::TogglePinWindow(win.hwnd)),
                    );
                    let tile_r = DipRect::new(row_r.x + row_r.w - 50.0, row_r.y + 9.0, 42.0, 22.0);
                    draw_button(
                        c,
                        f,
                        tile_r,
                        "Tile",
                        true,
                        hovered,
                        pressed,
                        regions,
                        HitTarget::Action(FlyoutAction::ToggleFloatWindow(win.hwnd)),
                    );
                } else {
                    let pin_r = DipRect::new(row_r.x + row_r.w - 136.0, row_r.y + 9.0, 34.0, 22.0);
                    draw_button(
                        c,
                        f,
                        pin_r,
                        "Pin",
                        false,
                        hovered,
                        pressed,
                        regions,
                        HitTarget::Action(FlyoutAction::TogglePinWindow(win.hwnd)),
                    );
                    let float_r = DipRect::new(row_r.x + row_r.w - 98.0, row_r.y + 9.0, 44.0, 22.0);
                    draw_button(
                        c,
                        f,
                        float_r,
                        "Float",
                        false,
                        hovered,
                        pressed,
                        regions,
                        HitTarget::Action(FlyoutAction::ToggleFloatWindow(win.hwnd)),
                    );
                    let rule_r = DipRect::new(row_r.x + row_r.w - 50.0, row_r.y + 9.0, 42.0, 22.0);
                    draw_button(
                        c,
                        f,
                        rule_r,
                        "Rule",
                        false,
                        hovered,
                        pressed,
                        regions,
                        HitTarget::Action(FlyoutAction::FloatRememberWindow(win.hwnd)),
                    );
                }
            }
            y += 44.0;
        }
    }

    if !snap.user_rules.is_empty() {
        y += 6.0;
        c.text(
            &format!("SAVED RULES ({})", snap.user_rules.len()),
            DipRect::new(x + 2.0, y, w, 14.0),
            f.section,
            TEXT_MUTED,
            DT_LEFT,
        );
        y += 18.0;
        let rules_h = (snap.user_rules.len() as f32) * 28.0 + 6.0;
        c.rounded_rect(DipRect::new(x, y, w, rules_h), 10.0, BG_CARD, Some(BORDER_SUBTLE));
        let mut ry = y + 3.0;
        for (i, summary) in snap.user_rules.iter().enumerate() {
            if i > 0 {
                c.hline(x + 10.0, ry, w - 20.0, BORDER_SUBTLE);
            }
            c.text(
                summary,
                DipRect::new(x + 12.0, ry, w - 80.0, 28.0),
                f.small,
                TEXT_PRIMARY,
                DT_LEFT,
            );
            if ry + 28.0 > clip_top && ry < clip_bottom {
                let del_r = DipRect::new(x + w - 62.0, ry + 4.0, 52.0, 20.0);
                draw_button(
                    c,
                    f,
                    del_r,
                    "Remove",
                    false,
                    hovered,
                    pressed,
                    regions,
                    HitTarget::Action(FlyoutAction::RemoveUserRule(i)),
                );
            }
            ry += 28.0;
        }
        y += rules_h + 6.0;
    }

    c.text(
        "Click monitor pills to toggle layout/ignore · Click row to focus",
        DipRect::new(x + 2.0, y + 2.0, w - 4.0, 16.0),
        f.small,
        TEXT_MUTED,
        DT_LEFT,
    );
    y += 22.0;
    y - start_y
}

fn draw_keys_tab(
    c: &mut Canvas<'_>,
    f: &Fonts,
    snap: &FlyoutSnapshot,
    x: f32,
    start_y: f32,
    w: f32,
) -> f32 {
    let mut y = start_y;

    let hdr = format!(
        "GLOBAL HOTKEYS ({} ACTIVE · {} CONFLICTS · {} USER RULES)",
        snap.hotkey_count, snap.hotkey_conflicts, snap.user_rule_count
    );
    c.text(&hdr, DipRect::new(x + 2.0, y, w, 14.0), f.section, TEXT_MUTED, DT_LEFT);
    y += 18.0;

    if !snap.hotkey_warnings.is_empty() {
        let warn_h = 28.0;
        let wr = DipRect::new(x, y, w, warn_h);
        c.rounded_rect(wr, 8.0, AMBER_SOFT, Some(AMBER));
        let first = snap.hotkey_warnings.first().map_or("", String::as_str);
        c.text(
            &format!("Conflict: {first}"),
            DipRect::new(wr.x + 10.0, wr.y, wr.w - 20.0, wr.h),
            f.small_semi,
            AMBER,
            DT_LEFT,
        );
        y += warn_h + 8.0;
    }

    let card_h = (snap.hotkeys.len().max(1) as f32) * 24.0 + 8.0;
    c.rounded_rect(DipRect::new(x, y, w, card_h), 10.0, BG_CARD, Some(BORDER_SUBTLE));
    let mut ky = y + 4.0;
    for (i, (chord, desc)) in snap.hotkeys.iter().enumerate() {
        if i > 0 {
            c.hline(x + 10.0, ky, w - 20.0, BG_CARD_ALT);
        }
        let key_pill = DipRect::new(x + 10.0, ky + 2.5, 176.0, 19.0);
        c.rounded_rect(key_pill, 5.0, BG_TRACK, Some(BORDER_SUBTLE));
        c.text(
            chord,
            DipRect::new(key_pill.x + 6.0, key_pill.y, key_pill.w - 12.0, key_pill.h),
            f.mono,
            ACCENT_SKY,
            DT_LEFT,
        );
        c.text(
            desc,
            DipRect::new(x + 194.0, ky, w - 204.0, 24.0),
            f.small,
            TEXT_PRIMARY,
            DT_LEFT,
        );
        ky += 24.0;
    }
    y += card_h + 10.0;

    c.text(
        "Drag any tile to reorder/nest · Edge drag resizes live · Esc closes panel",
        DipRect::new(x + 2.0, y, w - 4.0, 16.0),
        f.small,
        TEXT_MUTED,
        DT_LEFT,
    );
    y += 20.0;
    y - start_y
}

#[allow(clippy::too_many_arguments)]
fn draw_stepper_row(
    c: &mut Canvas<'_>,
    f: &Fonts,
    x: f32,
    y: f32,
    w: f32,
    label: &str,
    val_text: &str,
    dec_action: FlyoutAction,
    inc_action: FlyoutAction,
    hovered: Option<usize>,
    pressed: Option<usize>,
    regions: &mut Vec<HitRegion>,
) {
    c.text(label, DipRect::new(x, y, 160.0, 26.0), f.body, TEXT_PRIMARY, DT_LEFT);
    let dec_r = DipRect::new(x + w - 108.0, y + 2.0, 26.0, 22.0);
    let val_r = DipRect::new(x + w - 80.0, y + 2.0, 52.0, 22.0);
    let inc_r = DipRect::new(x + w - 26.0, y + 2.0, 26.0, 22.0);

    draw_button(c, f, dec_r, "-", false, hovered, pressed, regions, HitTarget::Action(dec_action));
    c.text(val_text, val_r, f.mono, ACCENT_SKY, DT_CENTER);
    draw_button(c, f, inc_r, "+", false, hovered, pressed, regions, HitTarget::Action(inc_action));
}

#[allow(clippy::too_many_arguments)]
fn draw_toggle_row(
    c: &mut Canvas<'_>,
    f: &Fonts,
    x: f32,
    y: f32,
    w: f32,
    label: &str,
    checked: bool,
    action: FlyoutAction,
    hovered: Option<usize>,
    regions: &mut Vec<HitRegion>,
) {
    let row_r = DipRect::new(x, y, w, 28.0);
    let idx = push_region(regions, row_r, HitTarget::Action(action));
    let hov = hovered == Some(idx);

    c.text(
        label,
        DipRect::new(x, y, w - 48.0, 28.0),
        f.body,
        if hov { WHITE } else { TEXT_PRIMARY },
        DT_LEFT,
    );

    // Fluent pill switch
    let track = DipRect::new(x + w - 36.0, y + 5.0, 36.0, 18.0);
    let (track_bg, track_border) = if checked {
        (if hov { ACCENT_BLUE_HOVER } else { ACCENT_BLUE }, Some(ACCENT_BORDER))
    } else {
        (if hov { BG_PILL_HOVER } else { BG_PILL }, Some(BORDER_STRONG))
    };
    c.rounded_rect(track, 9.0, track_bg, track_border);
    let knob_x = if checked { track.x + track.w - 9.0 } else { track.x + 9.0 };
    c.circle(
        knob_x,
        track.y + track.h * 0.5,
        5.5,
        if checked { WHITE } else { TEXT_SECONDARY },
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    c: &mut Canvas<'_>,
    f: &Fonts,
    r: DipRect,
    label: &str,
    active: bool,
    hovered: Option<usize>,
    pressed: Option<usize>,
    regions: &mut Vec<HitRegion>,
    target: HitTarget,
) {
    let idx = push_region(regions, r, target);
    let hov = hovered == Some(idx);
    let prs = pressed == Some(idx);
    let (bg, border, fg) = if active {
        (
            if hov { ACCENT_BLUE_HOVER } else { ACCENT_BLUE },
            Some(ACCENT_BORDER),
            WHITE,
        )
    } else {
        (
            if prs {
                BG_PILL_PRESS
            } else if hov {
                BG_PILL_HOVER
            } else {
                BG_PILL
            },
            Some(if hov { BORDER_STRONG } else { BORDER_SUBTLE }),
            TEXT_PRIMARY,
        )
    };
    c.rounded_rect(r, 7.0, bg, border);
    c.text(label, r, f.small_semi, fg, DT_CENTER);
}

#[allow(clippy::too_many_arguments)]
fn draw_live_mini_layout(
    c: &mut Canvas<'_>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    tiles: &[NormalizedTile],
    monocle: bool,
    muted: bool,
) {
    let border = if muted {
        TEXT_MUTED
    } else if monocle {
        VIOLET
    } else {
        TEXT_SECONDARY
    };
    if monocle && !muted {
        c.rounded_rect(DipRect::new(x, y, w, h), 3.0, VIOLET, Some(VIOLET));
        return;
    }
    c.rounded_rect(DipRect::new(x, y, w, h), 3.0, BG_TRACK, Some(border));
    if muted || tiles.is_empty() {
        return;
    }
    let pad = 2.0;
    let ix = x + pad;
    let iy = y + pad;
    let iw = (w - pad * 2.0).max(2.0);
    let ih = (h - pad * 2.0).max(2.0);
    for t in tiles {
        let tx = ix + (f32::from(t.x) / 1000.0) * iw;
        let ty = iy + (f32::from(t.y) / 1000.0) * ih;
        let tw = ((f32::from(t.w) / 1000.0) * iw - 1.0).max(1.5);
        let th = ((f32::from(t.h) / 1000.0) * ih - 1.0).max(1.5);
        let fill = if t.focused { ACCENT_SKY } else { BORDER_STRONG };
        c.rounded_rect(DipRect::new(tx, ty, tw, th), 1.0, fill, None);
    }
}

fn draw_dwindle_glyph(c: &mut Canvas<'_>, x: f32, y: f32, size: f32, accent: Rgb) {
    let gap = 2.0;
    let half = (size - gap) * 0.5;
    let secondary = Rgb(
        accent.0.saturating_sub(24),
        accent.1.saturating_sub(24),
        accent.2.saturating_sub(12),
    );
    c.rounded_rect(DipRect::new(x, y, half, size), 2.5, accent, None);
    c.rounded_rect(
        DipRect::new(x + half + gap, y, half, half),
        2.5,
        secondary,
        None,
    );
    c.rounded_rect(
        DipRect::new(x + half + gap, y + half + gap, half, half),
        2.5,
        Rgb(0xD8, 0xE1, 0xEE),
        None,
    );
}

fn draw_columns_glyph(c: &mut Canvas<'_>, x: f32, y: f32, size: f32, accent: Rgb) {
    let gap = 2.0;
    let col = (size - gap * 2.0) / 3.0;
    let secondary = Rgb(
        accent.0.saturating_sub(24),
        accent.1.saturating_sub(24),
        accent.2.saturating_sub(12),
    );
    c.rounded_rect(DipRect::new(x, y, col, size), 2.0, accent, None);
    c.rounded_rect(
        DipRect::new(x + col + gap, y, col, size),
        2.0,
        secondary,
        None,
    );
    c.rounded_rect(
        DipRect::new(x + (col + gap) * 2.0, y, col, size),
        2.0,
        Rgb(0xD8, 0xE1, 0xEE),
        None,
    );
}

fn draw_scrollbar(c: &mut Canvas<'_>, x: f32, top: f32, h: f32, scroll_y: f32, max_scroll: f32) {
    if max_scroll <= 1.0 {
        return;
    }
    let ratio = (h / (h + max_scroll)).clamp(0.18, 0.85);
    let thumb_h = (h * ratio).max(26.0);
    let travel = (h - thumb_h).max(1.0);
    let thumb_y = top + (scroll_y / max_scroll).clamp(0.0, 1.0) * travel;
    c.rounded_rect(DipRect::new(x, thumb_y, 3.5, thumb_h), 1.8, BORDER_STRONG, None);
}

fn push_region(regions: &mut Vec<HitRegion>, rect: DipRect, target: HitTarget) -> usize {
    let idx = regions.len();
    regions.push(HitRegion { rect, target });
    idx
}
