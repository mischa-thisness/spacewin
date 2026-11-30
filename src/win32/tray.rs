//! Native Win32 System Tray (`Shell_NotifyIconW`) with procedural tile-grid icon and `TaskbarCreated` recovery.

use std::mem::{size_of, zeroed};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu, DestroyIcon,
    DestroyMenu, GetCursorPos, HICON, ICONINFO, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MSGFLT_ALLOW, PostMessageW, SetForegroundWindow, SetMenuDefaultItem,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_NULL,
};

use crate::core::LayoutMode;

pub const WM_TRAY_ICON: u32 = WM_APP + 10;
const TRAY_UID: u32 = 1;

pub const CMD_OPEN_PANEL: u32 = 1000;
pub const CMD_TOGGLE_PAUSE: u32 = 1001;
pub const CMD_LAYOUT_DWINDLE: u32 = 1002;
pub const CMD_LAYOUT_COLUMNS: u32 = 1003;
pub const CMD_RETILE: u32 = 1004;
pub const CMD_RESTORE: u32 = 1005;
pub const CMD_OPEN_CONFIG: u32 = 1006;
pub const CMD_RELOAD_CONFIG: u32 = 1007;
pub const CMD_OPEN_LOG: u32 = 1008;
pub const CMD_QUIT: u32 = 1009;

/// Permit Medium-IL Explorer shell broadcasts (e.g. `TaskbarCreated`) to reach an elevated
/// High-IL SpaceWin daemon window across UIPI.
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn allow_uipi_message(hwnd: HWND, msg: u32) {
    if hwnd.is_null() || msg == 0 {
        return;
    }
    unsafe {
        let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, std::ptr::null_mut());
    }
}

pub struct TrayIcon {
    hwnd: HWND,
    icon_active: HICON,
    icon_paused: HICON,
    added: bool,
    last_paused: bool,
    last_layout: LayoutMode,
}

impl TrayIcon {
    pub fn new(hwnd: HWND, paused: bool, layout: LayoutMode) -> Self {
        let icon_active = create_tile_icon(false);
        let icon_paused = create_tile_icon(true);
        let mut tray = Self {
            hwnd,
            icon_active,
            icon_paused,
            added: false,
            last_paused: paused,
            last_layout: layout,
        };
        tray.add_or_restore(paused, layout);
        tray
    }

    pub fn add_or_restore(&mut self, paused: bool, layout: LayoutMode) {
        let nid = self.build_nid(paused, layout);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) != 0 };
        self.added = ok;
        self.last_paused = paused;
        self.last_layout = layout;
    }

    pub fn update(&mut self, paused: bool, layout: LayoutMode) {
        if !self.added {
            self.add_or_restore(paused, layout);
            return;
        }
        if self.last_paused == paused && self.last_layout == layout {
            return;
        }
        let nid = self.build_nid(paused, layout);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
        self.last_paused = paused;
        self.last_layout = layout;
    }

    fn build_nid(&self, paused: bool, layout: LayoutMode) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = if paused {
            self.icon_paused
        } else {
            self.icon_active
        };
        let tip = if paused {
            format!("SpaceWin — Paused ({})", layout.as_str())
        } else {
            format!("SpaceWin — Active ({})", layout.as_str())
        };
        let wide: Vec<u16> = tip.encode_utf16().collect();
        let max_len = nid.szTip.len().saturating_sub(1);
        for (dst, &ch) in nid.szTip.iter_mut().zip(wide.iter().take(max_len)) {
            *dst = ch;
        }
        nid
    }

    /// Query physical center coordinates of the SpaceWin tray icon for flyout anchoring.
    #[must_use]
    pub fn try_anchor_point(&self) -> Option<(i32, i32)> {
        if !self.added || self.hwnd.is_null() {
            return None;
        }
        let id = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_UID,
            guidItem: GUID {
                data1: 0,
                data2: 0,
                data3: 0,
                data4: [0; 8],
            },
        };
        let mut rect: RECT = unsafe { zeroed() };
        let hr = unsafe { Shell_NotifyIconGetRect(&id, &mut rect) };
        if hr == 0 && (rect.right > rect.left || rect.bottom > rect.top) {
            return Some(((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2));
        }
        None
    }

    /// Show native context menu at cursor and return chosen command ID (or 0 if cancelled).
    pub fn show_menu(&self, paused: bool, layout: LayoutMode, tiled_count: usize) -> u32 {
        show_context_menu(self.hwnd, paused, layout, tiled_count)
    }
}

/// Show the native Win32 tray context menu without holding any daemon `RefCell` borrow.
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn show_context_menu(
    hwnd: HWND,
    paused: bool,
    layout: LayoutMode,
    tiled_count: usize,
) -> u32 {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return 0;
        }
        let status = if paused {
            format!("SpaceWin v{} — Paused ({tiled_count} tiles)", env!("CARGO_PKG_VERSION"))
        } else {
            format!("SpaceWin v{} — Active ({tiled_count} tiles)", env!("CARGO_PKG_VERSION"))
        };
        append_item(menu, MF_STRING | MF_GRAYED, 0, &status);
        append_item(menu, MF_STRING, CMD_OPEN_PANEL, "Open SpaceWin Panel");
        let _ = SetMenuDefaultItem(menu, CMD_OPEN_PANEL, 0);
        append_sep(menu);

        let pause_label = if paused {
            "Resume Auto-Reframing\tAlt+Shift+P"
        } else {
            "Pause Auto-Reframing\tAlt+Shift+P"
        };
        append_item(menu, MF_STRING, CMD_TOGGLE_PAUSE, pause_label);
        append_sep(menu);

        append_item(
            menu,
            MF_STRING | if layout == LayoutMode::Dwindle { MF_CHECKED } else { MF_UNCHECKED },
            CMD_LAYOUT_DWINDLE,
            "Layout: Dwindle (Auto Split)",
        );
        append_item(
            menu,
            MF_STRING | if layout == LayoutMode::Columns { MF_CHECKED } else { MF_UNCHECKED },
            CMD_LAYOUT_COLUMNS,
            "Layout: Columns",
        );
        append_sep(menu);

        append_item(menu, MF_STRING, CMD_RETILE, "Retile All Monitors\tAlt+Shift+R");
        append_item(menu, MF_STRING, CMD_RESTORE, "Restore Pre-Tiling Frames");
        append_sep(menu);

        append_item(menu, MF_STRING, CMD_OPEN_CONFIG, "Open config.toml");
        append_item(menu, MF_STRING, CMD_RELOAD_CONFIG, "Reload Config");
        append_item(menu, MF_STRING, CMD_OPEN_LOG, "Open Log File");
        append_sep(menu);

        append_item(menu, MF_STRING, CMD_QUIT, "Quit SpaceWin");

        let mut pt: POINT = zeroed();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        ) as u32;
        // Microsoft KB135788: post WM_NULL so menu dismissal never stalls on subsequent clicks.
        let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        cmd
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.added {
            let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = TRAY_UID;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
        unsafe {
            if !self.icon_active.is_null() {
                let _ = DestroyIcon(self.icon_active);
            }
            if !self.icon_paused.is_null() {
                let _ = DestroyIcon(self.icon_paused);
            }
        }
    }
}

unsafe fn append_item(menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU, flags: u32, id: u32, text: &str) {
    let w: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = AppendMenuW(menu, flags, id as usize, w.as_ptr());
    }
}

unsafe fn append_sep(menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU) {
    unsafe {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    }
}

/// Generate a crisp 32x32 Dwindle-tile icon in memory (sky-blue when active, warm amber when paused).
fn create_tile_icon(paused: bool) -> HICON {
    const SIZE: i32 = 32;
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = SIZE;
        bmi.bmiHeader.biHeight = -SIZE;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color_bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if color_bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return std::ptr::null_mut();
        }
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (SIZE * SIZE) as usize);
        pixels.fill(0);

        let (accent, secondary, bg) = if paused {
            (0xFF_F5_9E_0Bu32, 0xCC_D9_77_06u32, 0xE6_1F_29_37u32) // Amber / Slate
        } else {
            (0xFF_38_BD_F8u32, 0xFF_60_A5_FAu32, 0xE6_0F_17_2Au32) // Sky / Blue / Deep Slate
        };

        // Rounded dark tile backdrop (2..30)
        fill_rect(pixels, SIZE, 2, 2, 28, 28, bg);
        // Dwindle glyph: Left large tile (5..15, 5..27), Top-Right (17..27, 5..15), Bottom-Right (17..27, 17..27)
        fill_rect(pixels, SIZE, 5, 5, 10, 22, accent);
        fill_rect(pixels, SIZE, 17, 5, 10, 10, secondary);
        fill_rect(pixels, SIZE, 17, 17, 10, 10, 0xFF_E2_E8_F0u32);

        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, std::ptr::null());
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&ii);
        DeleteObject(color_bmp);
        DeleteObject(mask_bmp);
        DeleteDC(dc);
        icon
    }
}

fn fill_rect(pixels: &mut [u32], stride: i32, x0: i32, y0: i32, w: i32, h: i32, bgra: u32) {
    for y in y0..(y0 + h).min(stride) {
        for x in x0..(x0 + w).min(stride) {
            if x >= 0 && y >= 0 {
                pixels[(y * stride + x) as usize] = bgra;
            }
        }
    }
}
