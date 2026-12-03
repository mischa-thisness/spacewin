//! Native Windows 11 Hold-`Alt+Shift` Window Action Overlay (`[labs] window_overlay`).
//!
//! Architecture & safety invariants:
//! - **Zero `WH_KEYBOARD_LL` hook:** Uses asynchronous read-only Raw Input (`RIDEV_INPUTSINK`)
//!   on the daemon host window — zero typing latency, zero anti-cheat friction, and 0.0% idle CPU.
//! - **OLED VRR / MPO purity:** Every card window has `DWMWA_TRANSITIONS_FORCEDISABLED = 1` and
//!   stays strictly `SW_HIDE` whenever `Alt+Shift` is not actively held.
//! - **No focus stealing:** Cards respond `MA_NOACTIVATE` to `WM_MOUSEACTIVATE` and dispatch
//!   actions directly against each card's target `hwnd` (focused or unfocused).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_BOLD,
    FW_SEMIBOLD, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_LMENU, VK_LSHIFT,
    VK_LWIN, VK_MENU, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
};
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, LoadCursorW, MA_NOACTIVATE,
    PostMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SetCursor, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_APP,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_SETCURSOR, WNDCLASSEXW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::core::window_overlay::{HoldModifiers, OverlayAction, OverlayCardModel};
use crate::core::workspaces::workspace_key_label;
use crate::core::{Direction, Rect};
use crate::win32::apply::any_mouse_button_down;

pub const WM_OVERLAY_ACTION: u32 = WM_APP + 16;

const WM_MOUSELEAVE: u32 = 0x02A3;
const RI_KEY_BREAK_FLAG: u16 = 0x0001;
const IDC_HAND_ID: *const u16 = 32649 as *const u16;
const IDC_ARROW_ID: *const u16 = 32512 as *const u16;
const MAX_OVERLAY_CARDS: usize = 24;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ButtonTone {
    Neutral,
    Occupied,
    ActiveSky,
    ActiveAmber,
    ActiveViolet,
}

#[derive(Clone, Debug)]
struct CardButton {
    rect: Rect,
    action: OverlayAction,
    label: String,
    tone: ButtonTone,
}

#[derive(Clone, Debug)]
struct CardRenderState {
    model: OverlayCardModel,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    buttons: Vec<CardButton>,
    hovered: Option<usize>,
    tracking_leave: bool,
}

thread_local! {
    static OVERLAY_NOTIFY_HWND: Cell<isize> = const { Cell::new(0) };
    static OVERLAY_ACTIONS: RefCell<Vec<OverlayAction>> = const { RefCell::new(Vec::new()) };
    static CARD_STATES: RefCell<HashMap<isize, CardRenderState>> = RefCell::new(HashMap::new());
}

/// Register asynchronous Raw Input keyboard sink on `hwnd` (zero `WH_KEYBOARD_LL` overhead).
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn register_raw_keyboard_sink(hwnd: HWND) -> bool {
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01, // Generic Desktop Controls
        usUsage: 0x06,     // Keyboard
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0 }
}

/// Unregister the Raw Input keyboard sink when `[labs] window_overlay` is disabled.
pub fn unregister_raw_keyboard_sink() {
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x06,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: null_mut(),
    };
    unsafe {
        let _ = RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32);
    }
}

/// Decode a `WM_INPUT` message into `(vkey, is_key_down)` if it is a keyboard packet.
#[must_use]
pub fn parse_raw_keyboard_input(lparam: LPARAM) -> Option<(u16, bool)> {
    let handle = lparam as HRAWINPUT;
    let mut size: u32 = size_of::<RAWINPUT>() as u32;
    let mut raw: RAWINPUT = unsafe { zeroed() };
    let res = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            (&mut raw as *mut RAWINPUT).cast(),
            &mut size,
            size_of::<RAWINPUTHEADER>() as u32,
        )
    };
    if res == u32::MAX || raw.header.dwType != RIM_TYPEKEYBOARD {
        return None;
    }
    let kb = unsafe { raw.data.keyboard };
    let is_down = (kb.Flags & RI_KEY_BREAK_FLAG) == 0;
    Some((kb.VKey, is_down))
}

#[must_use]
pub fn is_alt_or_shift_vk(vk: u16) -> bool {
    matches!(
        vk,
        VK_MENU | VK_LMENU | VK_RMENU | VK_SHIFT | VK_LSHIFT | VK_RSHIFT
    )
}

#[must_use]
pub fn sample_hold_modifiers() -> (HoldModifiers, bool) {
    let down = |vk: u16| unsafe { GetAsyncKeyState(i32::from(vk)) < 0 };
    let mods = HoldModifiers {
        alt: down(VK_MENU),
        shift: down(VK_SHIFT),
        ctrl: down(VK_CONTROL),
        win: down(VK_LWIN) || down(VK_RWIN),
    };
    (mods, any_mouse_button_down())
}

pub fn drain_overlay_actions() -> Vec<OverlayAction> {
    OVERLAY_ACTIONS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

pub struct WindowOverlayManager {
    pool: Vec<HWND>,
    visible_count: usize,
    class_registered: bool,
}

impl WindowOverlayManager {
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn new(notify_hwnd: HWND) -> Result<Self, String> {
        OVERLAY_NOTIFY_HWND.with(|h| h.set(notify_hwnd as isize));
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let class_name: Vec<u16> = "SpaceWinWindowOverlayCard\0".encode_utf16().collect();
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(overlay_card_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: null_mut(),
        };
        unsafe {
            let _ = RegisterClassExW(&wc);
        }
        Ok(Self {
            pool: Vec::new(),
            visible_count: 0,
            class_registered: true,
        })
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible_count > 0
    }

    pub fn show(&mut self, cards: &[OverlayCardModel]) {
        if !self.class_registered || cards.is_empty() {
            self.hide();
            return;
        }
        let count = cards.len().min(MAX_OVERLAY_CARDS);
        self.ensure_pool(count);

        for (idx, model) in cards.iter().take(count).enumerate() {
            let hwnd = self.pool[idx];
            let state = build_card_layout(model.clone());
            render_card_window(hwnd, &state);
            CARD_STATES.with(|map| {
                map.borrow_mut().insert(hwnd as isize, state);
            });
            unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            }
        }

        for &hwnd in self.pool.iter().skip(count) {
            CARD_STATES.with(|map| {
                map.borrow_mut().remove(&(hwnd as isize));
            });
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        self.visible_count = count;
    }

    pub fn hide(&mut self) {
        if self.visible_count == 0 {
            return;
        }
        for &hwnd in &self.pool {
            CARD_STATES.with(|map| {
                map.borrow_mut().remove(&(hwnd as isize));
            });
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        }
        self.visible_count = 0;
    }

    fn ensure_pool(&mut self, needed: usize) {
        let hinstance = unsafe { GetModuleHandleW(null()) };
        let class_name: Vec<u16> = "SpaceWinWindowOverlayCard\0".encode_utf16().collect();
        while self.pool.len() < needed {
            let ex_style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
            let hwnd = unsafe {
                CreateWindowExW(
                    ex_style,
                    class_name.as_ptr(),
                    class_name.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    hinstance,
                    null(),
                )
            };
            if hwnd.is_null() {
                break;
            }
            let disable: i32 = 1;
            unsafe {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED as u32,
                    (&disable as *const i32).cast(),
                    size_of::<i32>() as u32,
                );
            }
            self.pool.push(hwnd);
        }
    }
}

impl Drop for WindowOverlayManager {
    fn drop(&mut self) {
        self.hide();
        for hwnd in self.pool.drain(..) {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

unsafe extern "system" fn overlay_card_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_SETCURSOR => {
            let over_btn = CARD_STATES.with(|map| {
                map.borrow()
                    .get(&(hwnd as isize))
                    .is_some_and(|s| s.hovered.is_some())
            });
            let cursor = unsafe { LoadCursorW(null_mut(), if over_btn { IDC_HAND_ID } else { IDC_ARROW_ID }) };
            if !cursor.is_null() {
                unsafe {
                    let _ = SetCursor(cursor);
                }
                return 1;
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut need_track = false;
            let mut updated_state: Option<CardRenderState> = None;
            CARD_STATES.with(|map| {
                if let Some(st) = map.borrow_mut().get_mut(&(hwnd as isize)) {
                    if !st.tracking_leave {
                        st.tracking_leave = true;
                        need_track = true;
                    }
                    let next = st.buttons.iter().position(|b| rect_contains(b.rect, x, y));
                    if next != st.hovered {
                        st.hovered = next;
                        updated_state = Some(st.clone());
                    }
                }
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
            if let Some(st) = updated_state {
                render_card_window(hwnd, &st);
            }
            0
        }
        WM_MOUSELEAVE => {
            let mut updated_state: Option<CardRenderState> = None;
            CARD_STATES.with(|map| {
                if let Some(st) = map.borrow_mut().get_mut(&(hwnd as isize)) {
                    st.tracking_leave = false;
                    if st.hovered.take().is_some() {
                        updated_state = Some(st.clone());
                    }
                }
            });
            if let Some(st) = updated_state {
                render_card_window(hwnd, &st);
            }
            0
        }
        WM_LBUTTONUP => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let clicked = CARD_STATES.with(|map| {
                map.borrow().get(&(hwnd as isize)).and_then(|st| {
                    st.buttons
                        .iter()
                        .find(|b| rect_contains(b.rect, x, y))
                        .map(|b| b.action)
                })
            });
            if let Some(action) = clicked {
                OVERLAY_ACTIONS.with(|q| q.borrow_mut().push(action));
                let target = OVERLAY_NOTIFY_HWND.with(Cell::get);
                if target != 0 {
                    unsafe {
                        let _ = PostMessageW(target as HWND, WM_OVERLAY_ACTION, 0, 0);
                    }
                }
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn rect_contains(r: Rect, x: i32, y: i32) -> bool {
    x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height
}

fn build_card_layout(model: OverlayCardModel) -> CardRenderState {
    let scale = (model.dpi.max(96) as f32 / 96.0).clamp(1.0, 2.5);
    let px = |dip: f32| (dip * scale).round() as i32;

    let has_ws_row = model.workspaces.len() > 1;
    let pad = px(12.0);
    let header_h = px(22.0);
    let row_h = px(26.0);
    let row_gap = px(8.0);
    let btn_gap = px(5.0);

    let card_w = px(286.0).min((model.frame.width - px(16.0)).max(px(210.0)));
    let card_h = pad * 2
        + header_h
        + row_gap
        + if has_ws_row { row_h + row_gap } else { 0 }
        + row_h;

    let inner_w = card_w - pad * 2;
    let mut buttons = Vec::new();
    let mut cursor_y = pad + header_h + row_gap;

    // Row 1: Workspace quick-send pills (if workspaces are enabled).
    if has_ws_row {
        let count = model.workspaces.len() as i32;
        let total_gaps = btn_gap * (count - 1).max(0);
        let pill_w = ((inner_w - total_gaps) / count.max(1)).max(px(20.0));
        for (i, &ws) in model.workspaces.iter().enumerate() {
            let bx = pad + (i as i32) * (pill_w + btn_gap);
            let tone = if ws == model.workspace {
                ButtonTone::ActiveSky
            } else if model.occupied_workspaces.contains(&ws) {
                ButtonTone::Occupied
            } else {
                ButtonTone::Neutral
            };
            buttons.push(CardButton {
                rect: Rect::new(bx, cursor_y, pill_w, row_h),
                action: OverlayAction::MoveWorkspace {
                    hwnd: model.hwnd,
                    workspace: ws,
                },
                label: workspace_key_label(ws).to_owned(),
                tone,
            });
        }
        cursor_y += row_h + row_gap;
    }

    // Row 2: Action buttons (Float, Pin, Full, Swap Left/Right, Next Monitor).
    let mut action_specs: Vec<(String, OverlayAction, ButtonTone, i32)> = vec![
        (
            if model.floated { "Tile".into() } else { "Float".into() },
            OverlayAction::ToggleFloat(model.hwnd),
            if model.floated {
                ButtonTone::ActiveAmber
            } else {
                ButtonTone::Neutral
            },
            2,
        ),
        (
            if model.pinned { "Unpin".into() } else { "Pin".into() },
            OverlayAction::TogglePin(model.hwnd),
            if model.pinned {
                ButtonTone::ActiveViolet
            } else {
                ButtonTone::Neutral
            },
            2,
        ),
        (
            "Full".into(),
            OverlayAction::ToggleFullscreen(model.hwnd),
            if model.monocle {
                ButtonTone::ActiveSky
            } else {
                ButtonTone::Neutral
            },
            2,
        ),
    ];
    if model.can_swap_left {
        action_specs.push((
            "←".into(),
            OverlayAction::Swap(model.hwnd, Direction::Left),
            ButtonTone::Neutral,
            1,
        ));
    }
    if model.can_swap_right {
        action_specs.push((
            "→".into(),
            OverlayAction::Swap(model.hwnd, Direction::Right),
            ButtonTone::Neutral,
            1,
        ));
    }
    if model.monitor_count >= 2 {
        action_specs.push((
            "Mon ▸".into(),
            OverlayAction::MoveNextMonitor(model.hwnd),
            ButtonTone::Neutral,
            2,
        ));
    }

    let total_weight: i32 = action_specs.iter().map(|s| s.3).sum::<i32>().max(1);
    let total_gaps = btn_gap * (action_specs.len() as i32 - 1).max(0);
    let usable_w = (inner_w - total_gaps).max(40);
    let mut bx = pad;
    for (idx, (label, action, tone, weight)) in action_specs.into_iter().enumerate() {
        let bw = if idx == 0 {
            (usable_w * weight) / total_weight
        } else {
            ((usable_w * weight) / total_weight).max(px(26.0))
        };
        let bw = bw.min((pad + inner_w - bx).max(px(22.0)));
        buttons.push(CardButton {
            rect: Rect::new(bx, cursor_y, bw, row_h),
            action,
            label,
            tone,
        });
        bx += bw + btn_gap;
    }

    let x = model.frame.x + (model.frame.width - card_w) / 2;
    let y = model.frame.y + (model.frame.height - card_h) / 2;
    CardRenderState {
        model,
        x,
        y,
        width: card_w,
        height: card_h,
        buttons,
        hovered: None,
        tracking_leave: false,
    }
}

fn render_card_window(hwnd: HWND, state: &CardRenderState) {
    let w = state.width.max(40);
    let h = state.height.max(40);
    let scale = (state.model.dpi.max(96) as f32 / 96.0).clamp(1.0, 2.5);
    let pad = (12.0 * scale).round() as i32;
    let header_h = (22.0 * scale).round() as i32;
    let radius = 12.0 * scale;

    unsafe {
        let mem_dc = CreateCompatibleDC(null_mut());
        if mem_dc.is_null() {
            return;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..zeroed()
            },
            bmiColors: [zeroed()],
        };
        let mut bits: *mut std::ffi::c_void = null_mut();
        let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if hbmp.is_null() || bits.is_null() {
            DeleteDC(mem_dc);
            return;
        }
        let old_obj = SelectObject(mem_dc, hbmp);
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);
        let stride = w as usize;

        // Card background + crisp border (focused window gets subtle sky highlight rim).
        let border_rgb = if state.model.focused {
            (0x38, 0xBD, 0xF8)
        } else {
            (0x3B, 0x45, 0x57)
        };
        draw_rounded_panel(pixels, w, h, Rect::new(0, 0, w, h), radius, (0x11, 0x15, 0x1E), 238, border_rgb, 1.2 * scale);

        // Draw button backgrounds.
        let btn_radius = 6.0 * scale;
        for (idx, btn) in state.buttons.iter().enumerate() {
            let hovered = state.hovered == Some(idx);
            let (bg, rim) = match (btn.tone, hovered) {
                (ButtonTone::ActiveSky, false) => ((0x1E, 0x6F, 0x9F), (0x38, 0xBD, 0xF8)),
                (ButtonTone::ActiveSky, true) => ((0x27, 0x86, 0xBE), (0x7D, 0xD3, 0xFC)),
                (ButtonTone::ActiveAmber, false) => ((0x8A, 0x56, 0x0A), (0xF5, 0x9E, 0x0B)),
                (ButtonTone::ActiveAmber, true) => ((0xA6, 0x67, 0x0E), (0xFB, 0xBF, 0x24)),
                (ButtonTone::ActiveViolet, false) => ((0x5B, 0x3A, 0x9E), (0xA7, 0x8B, 0xFA)),
                (ButtonTone::ActiveViolet, true) => ((0x6D, 0x47, 0xBB), (0xC4, 0xB5, 0xFD)),
                (ButtonTone::Occupied, false) => ((0x1D, 0x28, 0x3B), (0x3B, 0x5B, 0x84)),
                (ButtonTone::Occupied, true) => ((0x27, 0x36, 0x4F), (0x60, 0xA5, 0xFA)),
                (ButtonTone::Neutral, false) => ((0x1C, 0x22, 0x30), (0x2D, 0x37, 0x48)),
                (ButtonTone::Neutral, true) => ((0x2A, 0x33, 0x47), (0x64, 0x74, 0x8B)),
            };
            draw_rounded_panel(pixels, w, h, btn.rect, btn_radius, bg, 245, rim, 1.0 * scale);
        }

        // Fonts
        let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
        let f_hdr = CreateFontW(
            -((12.5 * scale).round() as i32),
            0,
            0,
            0,
            FW_BOLD as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        );
        let f_btn = CreateFontW(
            -((11.5 * scale).round() as i32),
            0,
            0,
            0,
            FW_SEMIBOLD as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        );

        SetBkMode(mem_dc, TRANSPARENT as i32);
        let prev_f = SelectObject(mem_dc, f_hdr);

        // Header label: exe name + status tag
        let app_name = state
            .model
            .exe
            .strip_suffix(".exe")
            .or_else(|| state.model.exe.strip_suffix(".EXE"))
            .unwrap_or(&state.model.exe);
        let badge = if state.model.pinned {
            format!("WS {} · Pinned", state.model.workspace)
        } else if state.model.floated {
            format!("WS {} · Float", state.model.workspace)
        } else if state.model.monocle {
            format!("WS {} · Full", state.model.workspace)
        } else {
            format!("WS {}", state.model.workspace)
        };
        let hdr_text = format!("{app_name}   ·   {badge}");
        let hdr_wide: Vec<u16> = hdr_text.encode_utf16().collect();
        let mut rc_hdr = RECT {
            left: pad,
            top: pad,
            right: w - pad,
            bottom: pad + header_h,
        };
        SetTextColor(mem_dc, 0x00F8_F4EE); // Crisp near-white
        let _ = DrawTextW(
            mem_dc,
            hdr_wide.as_ptr(),
            hdr_wide.len() as i32,
            &mut rc_hdr,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        // Button labels
        SelectObject(mem_dc, f_btn);
        for btn in &state.buttons {
            let label_w: Vec<u16> = btn.label.encode_utf16().collect();
            let mut rc = RECT {
                left: btn.rect.x,
                top: btn.rect.y,
                right: btn.rect.x + btn.rect.width,
                bottom: btn.rect.y + btn.rect.height,
            };
            SetTextColor(mem_dc, 0x00FA_F7F5);
            let _ = DrawTextW(
                mem_dc,
                label_w.as_ptr(),
                label_w.len() as i32,
                &mut rc,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
        SelectObject(mem_dc, prev_f);

        // Restore premultiplied alpha=255 for GDI ClearType text pixels inside card bounds.
        for py in 2..(h - 2) {
            let row = (py as usize) * stride;
            for px in 2..(w - 2) {
                let p = pixels[row + px as usize];
                if (p >> 24) == 0 && (p & 0x00FF_FFFF) != 0 {
                    pixels[row + px as usize] = 0xFF00_0000 | (p & 0x00FF_FFFF);
                }
            }
        }

        let dst_pt = POINT {
            x: state.x,
            y: state.y,
        };
        let size = SIZE { cx: w, cy: h };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let _ = UpdateLayeredWindow(
            hwnd,
            null_mut(),
            &dst_pt,
            &size,
            mem_dc,
            &src_pt,
            0,
            &blend,
            ULW_ALPHA,
        );

        SelectObject(mem_dc, old_obj);
        DeleteObject(hbmp);
        DeleteObject(f_hdr);
        DeleteObject(f_btn);
        DeleteDC(mem_dc);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rounded_panel(
    pixels: &mut [u32],
    canvas_w: i32,
    canvas_h: i32,
    rect: Rect,
    radius: f32,
    fill_rgb: (u8, u8, u8),
    fill_alpha: u8,
    border_rgb: (u8, u8, u8),
    border_px: f32,
) {
    let stride = canvas_w as usize;
    let cx = rect.x as f32 + rect.width as f32 * 0.5;
    let cy = rect.y as f32 + rect.height as f32 * 0.5;
    let hx = (rect.width as f32 * 0.5 - radius).max(0.0);
    let hy = (rect.height as f32 * 0.5 - radius).max(0.0);
    let y0 = rect.y.max(0);
    let y1 = (rect.y + rect.height).min(canvas_h);
    let x0 = rect.x.max(0);
    let x1 = (rect.x + rect.width).min(canvas_w);

    for py in y0..y1 {
        let row = (py as usize) * stride;
        let dy = ((py as f32 + 0.5) - cy).abs() - hy;
        for px in x0..x1 {
            let dx = ((px as f32 + 0.5) - cx).abs() - hx;
            let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.001 {
                continue;
            }
            let (rgb, base_a) = if dist >= -border_px {
                (border_rgb, 240.0)
            } else {
                (fill_rgb, f32::from(fill_alpha))
            };
            let a = (base_a * cov).round().clamp(0.0, 255.0) as u8;
            pixels[row + px as usize] = premul(rgb, a);
        }
    }
}

fn premul(rgb: (u8, u8, u8), alpha: u8) -> u32 {
    let a = u32::from(alpha);
    let r = (u32::from(rgb.0) * a + 127) / 255;
    let g = (u32::from(rgb.1) * a + 127) / 255;
    let b = (u32::from(rgb.2) * a + 127) / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}
