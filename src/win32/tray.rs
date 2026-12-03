//! Native Win32 System Tray (`Shell_NotifyIconW`) with Spaceman-matched live-layout
//! monochrome SDF vector icon, dark/light taskbar auto-adaptation, and `TaskbarCreated` recovery.

use std::mem::{size_of, zeroed};
use std::path::Path;

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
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
pub const CMD_SCRATCHPAD_TOGGLE: u32 = 1010;

/// Quantized tile rectangle inside the focused display's usable area (`0..=1000` normalized units).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct NormalizedTile {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub focused: bool,
}

/// Complete visual state rendered into the system tray icon (1:1 visual parity with macOS Spaceman).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrayVisual {
    pub paused: bool,
    pub fullscreen_suppressed: bool,
    pub builtin_paused: bool,
    pub monocle: bool,
    pub portrait: bool,
    pub layout: LayoutMode,
    pub tiled_count: usize,
    pub scratchpad_count: usize,
    pub active_workspace: u8,
    pub workspaces_enabled: bool,
    pub virtual_desktop_index: usize,
    pub virtual_desktop_count: usize,
    pub tiles: Vec<NormalizedTile>,
}

impl TrayVisual {
    #[must_use]
    pub fn is_paused_visual(&self) -> bool {
        self.paused || self.fullscreen_suppressed || self.builtin_paused
    }

    #[must_use]
    pub fn initial(paused: bool, layout: LayoutMode) -> Self {
        Self {
            paused,
            fullscreen_suppressed: false,
            builtin_paused: false,
            monocle: false,
            portrait: false,
            layout,
            tiled_count: 0,
            scratchpad_count: 0,
            active_workspace: 1,
            workspaces_enabled: true,
            virtual_desktop_index: 1,
            virtual_desktop_count: 1,
            tiles: Vec::new(),
        }
    }

    /// Key controlling icon bitmap regeneration (excludes pure tooltip counts that don't alter pixels).
    fn icon_cache_key(&self, light_taskbar: bool) -> IconCacheKey {
        let is_paused = self.is_paused_visual();
        let tiles = if is_paused || self.monocle {
            Vec::new()
        } else {
            self.tiles
                .iter()
                .map(|t| (t.x, t.y, t.w, t.h))
                .collect()
        };
        (is_paused, self.monocle, self.portrait, light_taskbar, tiles)
    }

    #[must_use]
    pub fn tooltip(&self) -> String {
        let status = if self.paused {
            "Paused"
        } else if self.fullscreen_suppressed {
            "Game Fullscreen"
        } else if self.builtin_paused {
            "Built-in Display"
        } else if self.monocle {
            "Monocle"
        } else {
            "Active"
        };
        let ws_tag = if self.workspaces_enabled {
            format!(" · WS {}", self.active_workspace)
        } else {
            String::new()
        };
        let vd_tag = if self.virtual_desktop_count > 1 {
            format!(" · D{}/{}", self.virtual_desktop_index, self.virtual_desktop_count)
        } else {
            String::new()
        };
        let sp = if self.scratchpad_count > 0 {
            format!(" · {} stashed", self.scratchpad_count)
        } else {
            String::new()
        };
        format!(
            "SpaceWin — {status}{ws_tag}{vd_tag} ({}, {} tile{}){sp}",
            self.layout.as_str(),
            self.tiled_count,
            if self.tiled_count == 1 { "" } else { "s" }
        )
    }
}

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

/// Detect whether the Windows 11 taskbar uses light theme (`SystemUsesLightTheme == 1`).
#[must_use]
pub fn is_light_taskbar() -> bool {
    let subkey: Vec<u16> =
        "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
            .encode_utf16()
            .collect();
    let val_name: Vec<u16> = "SystemUsesLightTheme\0".encode_utf16().collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut hkey) } != 0 {
        return false;
    }
    let mut data: u32 = 0;
    let mut data_len = size_of::<u32>() as u32;
    let rc = unsafe {
        RegQueryValueExW(
            hkey,
            val_name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut data_len,
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    rc == 0 && data == 1
}

type IconCacheKey = (bool, bool, bool, bool, Vec<(u16, u16, u16, u16)>);

pub struct TrayIcon {
    hwnd: HWND,
    current_icon: HICON,
    added: bool,
    last_visual: TrayVisual,
    last_icon_key: Option<IconCacheKey>,
    last_tooltip: String,
}

impl TrayIcon {
    pub fn new(hwnd: HWND, paused: bool, layout: LayoutMode) -> Self {
        let visual = TrayVisual::initial(paused, layout);
        let light = is_light_taskbar();
        let icon = create_spaceman_hicon(&visual, light);
        let key = visual.icon_cache_key(light);
        let tip = visual.tooltip();
        let mut tray = Self {
            hwnd,
            current_icon: icon,
            added: false,
            last_visual: visual.clone(),
            last_icon_key: Some(key),
            last_tooltip: tip,
        };
        tray.add_or_restore(&visual);
        tray
    }

    pub fn add_or_restore(&mut self, visual: &TrayVisual) {
        self.refresh_icon_if_needed(visual, true);
        let nid = self.build_nid(visual);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) != 0 };
        self.added = ok;
        self.last_visual = visual.clone();
        self.last_tooltip = visual.tooltip();
    }

    pub fn update(&mut self, visual: &TrayVisual) {
        if !self.added {
            self.add_or_restore(visual);
            return;
        }
        let icon_changed = self.refresh_icon_if_needed(visual, false);
        let tip = visual.tooltip();
        if !icon_changed && self.last_tooltip == tip {
            return;
        }
        let nid = self.build_nid(visual);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
        self.last_visual = visual.clone();
        self.last_tooltip = tip;
    }

    /// Force theme re-evaluation after `WM_SETTINGCHANGE` (dark <-> light taskbar switch).
    pub fn refresh_theme(&mut self) {
        let visual = self.last_visual.clone();
        self.update(&visual);
    }

    fn refresh_icon_if_needed(&mut self, visual: &TrayVisual, force: bool) -> bool {
        let light = is_light_taskbar();
        let key = visual.icon_cache_key(light);
        if !force && self.last_icon_key.as_ref() == Some(&key) && !self.current_icon.is_null() {
            return false;
        }
        let next = create_spaceman_hicon(visual, light);
        if !next.is_null() {
            let prev = self.current_icon;
            self.current_icon = next;
            if !prev.is_null() {
                unsafe {
                    let _ = DestroyIcon(prev);
                }
            }
            self.last_icon_key = Some(key);
            return true;
        }
        false
    }

    fn build_nid(&self, visual: &TrayVisual) -> NOTIFYICONDATAW {
        let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = self.current_icon;
        let tip = visual.tooltip();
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
}

/// Show the native Win32 tray context menu without holding any daemon `RefCell` borrow.
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HWND is an opaque Win32 handle, not a Rust pointer.
pub fn show_context_menu(
    hwnd: HWND,
    paused: bool,
    layout: LayoutMode,
    tiled_count: usize,
    scratchpad_count: usize,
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
        if scratchpad_count > 0 {
            append_item(
                menu,
                MF_STRING,
                CMD_SCRATCHPAD_TOGGLE,
                &format!("Toggle Scratchpad ({scratchpad_count})\tAlt+\\"),
            );
        }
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
            if !self.current_icon.is_null() {
                let _ = DestroyIcon(self.current_icon);
            }
        }
    }
}

unsafe fn append_item(
    menu: windows_sys::Win32::UI::WindowsAndMessaging::HMENU,
    flags: u32,
    id: u32,
    text: &str,
) {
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

/// Convert rendered premultiplied BGRA pixels into a Win32 `HICON` (32×32).
fn create_spaceman_hicon(visual: &TrayVisual, light_taskbar: bool) -> HICON {
    const SIZE: i32 = 32;
    let rendered = render_spaceman_icon_bgra(SIZE, visual, light_taskbar);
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
        let color_bmp =
            CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if color_bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return std::ptr::null_mut();
        }
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (SIZE * SIZE) as usize);
        pixels.copy_from_slice(&rendered);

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

/// Pure antialiased SDF renderer reproducing macOS Spaceman's exact menu bar glyph
/// (`spaceman/src/status_item.rs`) on a `0..32` logical canvas:
/// - Landscape `29×21` (15:11 ratio) or Portrait `21×29` (11:15 ratio) rounded display outline
/// - Paused / Game-Suppressed: muted gray `#8E8E93` outline + two centered rounded pause bars (`||`)
/// - Monocle / Fullscreen Layout: solid-filled rounded rectangle
/// - Active Split Layout: crisp monochrome outline + live internal split dividers from `visual.tiles`
#[must_use]
pub fn render_spaceman_icon_bgra(size: i32, visual: &TrayVisual, light_taskbar: bool) -> Vec<u32> {
    let s = (size as f32) / 32.0;
    let is_paused = visual.is_paused_visual();
    let color: (u8, u8, u8) = if is_paused {
        (0x8E, 0x8E, 0x93) // Matches Spaceman dimmed 0.45 alpha & WarpKMWin paused gray
    } else if light_taskbar {
        (0x1C, 0x1C, 0x1E) // Crisp charcoal on light Windows 11 taskbar
    } else {
        (0xFF, 0xFF, 0xFF) // Crisp pure white on dark Windows 11 taskbar
    };

    // Frame geometry matching Spaceman's 15:11 landscape / 11:15 portrait proportions
    let (fx, fy, fw, fh) = if visual.portrait && !is_paused {
        (5.5_f32, 1.5_f32, 21.0_f32, 29.0_f32)
    } else {
        (1.5_f32, 5.5_f32, 29.0_f32, 21.0_f32)
    };
    let rad = 4.6_f32;
    let stroke_w = 2.35_f32;
    let half_stroke = stroke_w * 0.5;
    let divider_half = 0.88_f32; // ~1.76px internal seams at 32px (~0.88px at 16px)

    // Precompute internal divider line segments (x0, y0, x1, y1) inside the frame
    let inner_x = fx + half_stroke;
    let inner_y = fy + half_stroke;
    let inner_w = fw - stroke_w;
    let inner_h = fh - stroke_w;

    let mut dividers: Vec<(f32, f32, f32, f32)> = Vec::new();
    if !is_paused && !visual.monocle && visual.tiles.len() >= 2 {
        for t in &visual.tiles {
            let tx0 = inner_x + (f32::from(t.x) / 1000.0) * inner_w;
            let ty0 = inner_y + (f32::from(t.y) / 1000.0) * inner_h;
            let tx1 = inner_x + (f32::from(t.x.saturating_add(t.w).min(1000)) / 1000.0) * inner_w;
            let ty1 = inner_y + (f32::from(t.y.saturating_add(t.h).min(1000)) / 1000.0) * inner_h;
            if t.x > 25 {
                dividers.push((tx0, ty0, tx0, ty1));
            }
            if t.y > 25 {
                dividers.push((tx0, ty0, tx1, ty0));
            }
        }
    }

    // Pause bars geometry matching Spaceman's 2.0 × 5.5 bars with 2.0 gap inside 15×11 box
    let bar_w = 3.25_f32;
    let bar_h = 10.4_f32;
    let bar_gap = 3.5_f32;
    let bar_r = 1.3_f32;
    let bars_total = bar_w * 2.0 + bar_gap;
    let left_bar_cx = fx + (fw - bars_total) * 0.5 + bar_w * 0.5;
    let right_bar_cx = left_bar_cx + bar_w + bar_gap;
    let bar_cy = fy + fh * 0.5;

    let fcx = fx + fw * 0.5;
    let fcy = fy + fh * 0.5;
    let fhx = fw * 0.5 - rad;
    let fhy = fh * 0.5 - rad;

    let aa = (0.55 / s).max(0.35);
    let mut out = vec![0u32; (size * size) as usize];

    for py in 0..size {
        let ly = (py as f32 + 0.5) / s;
        let row = (py as usize) * (size as usize);
        for px in 0..size {
            let lx = (px as f32 + 0.5) / s;
            let frame_sd = sd_rounded_box(lx - fcx, ly - fcy, fhx, fhy, rad);

            let cov = if !is_paused && visual.monocle {
                // Solid filled rounded rectangle (Spaceman Fullscreen Layout)
                smooth_cov(frame_sd, aa)
            } else {
                // Stroked outer rounded rectangle outline
                let outline_sd = frame_sd.abs() - half_stroke;
                let mut alpha = smooth_cov(outline_sd, aa);

                if is_paused {
                    let b1 = sd_rounded_box(
                        lx - left_bar_cx,
                        ly - bar_cy,
                        bar_w * 0.5 - bar_r,
                        bar_h * 0.5 - bar_r,
                        bar_r,
                    );
                    let b2 = sd_rounded_box(
                        lx - right_bar_cx,
                        ly - bar_cy,
                        bar_w * 0.5 - bar_r,
                        bar_h * 0.5 - bar_r,
                        bar_r,
                    );
                    alpha = alpha.max(smooth_cov(b1.min(b2), aa));
                } else if !dividers.is_empty() && frame_sd < half_stroke {
                    // Clip interior split dividers smoothly inside the outer rounded frame
                    let clip = smooth_cov(frame_sd, aa);
                    let mut seg_cov = 0.0_f32;
                    for &(x0, y0, x1, y1) in &dividers {
                        let d = sd_segment(lx, ly, x0, y0, x1, y1) - divider_half;
                        seg_cov = seg_cov.max(smooth_cov(d, aa));
                    }
                    alpha = alpha.max(seg_cov * clip);
                }
                alpha
            };

            if cov > 0.002 {
                let a = (cov * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                out[row + px as usize] = premul_bgra(color, a);
            }
        }
    }

    out
}

#[inline]
fn sd_rounded_box(dx: f32, dy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = dx.abs() - hx;
    let qy = dy.abs() - hy;
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

#[inline]
fn sd_segment(px: f32, py: f32, x0: f32, y0: f32, x1: f32, y1: f32) -> f32 {
    let vx = x1 - x0;
    let vy = y1 - y0;
    let wx = px - x0;
    let wy = py - y0;
    let len_sq = vx * vx + vy * vy;
    let t = if len_sq > 1e-6 {
        ((wx * vx + wy * vy) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let cx = x0 + t * vx;
    let cy = y0 + t * vy;
    (px - cx).hypot(py - cy)
}

#[inline]
fn smooth_cov(sd: f32, aa: f32) -> f32 {
    ((aa - sd) / (2.0 * aa)).clamp(0.0, 1.0)
}

#[inline]
fn premul_bgra(rgb: (u8, u8, u8), a: u8) -> u32 {
    let af = u32::from(a);
    let r = (u32::from(rgb.0) * af + 127) / 255;
    let g = (u32::from(rgb.1) * af + 127) / 255;
    let b = (u32::from(rgb.2) * af + 127) / 255;
    (af << 24) | (r << 16) | (g << 8) | b
}

/// Export a visual QA contact sheet PNG showing all SpaceWin tray icon states at 32px & 16px
/// on dark & light Windows 11 taskbar backdrops (`spacewin render-icons <dir>`).
pub fn export_preview_contact_sheet(out_dir: &Path) -> Result<std::path::PathBuf, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create {}: {e}", out_dir.display()))?;

    let samples: Vec<(&str, TrayVisual)> = vec![
        (
            "single",
            TrayVisual {
                tiles: vec![NormalizedTile { x: 0, y: 0, w: 1000, h: 1000, focused: true }],
                tiled_count: 1,
                ..TrayVisual::initial(false, LayoutMode::Dwindle)
            },
        ),
        (
            "split2",
            TrayVisual {
                tiles: vec![
                    NormalizedTile { x: 0, y: 0, w: 500, h: 1000, focused: true },
                    NormalizedTile { x: 500, y: 0, w: 500, h: 1000, focused: false },
                ],
                tiled_count: 2,
                ..TrayVisual::initial(false, LayoutMode::Dwindle)
            },
        ),
        (
            "dwindle3",
            TrayVisual {
                tiles: vec![
                    NormalizedTile { x: 0, y: 0, w: 500, h: 1000, focused: true },
                    NormalizedTile { x: 500, y: 0, w: 500, h: 500, focused: false },
                    NormalizedTile { x: 500, y: 500, w: 500, h: 500, focused: false },
                ],
                tiled_count: 3,
                ..TrayVisual::initial(false, LayoutMode::Dwindle)
            },
        ),
        (
            "columns3",
            TrayVisual {
                tiles: vec![
                    NormalizedTile { x: 0, y: 0, w: 333, h: 1000, focused: false },
                    NormalizedTile { x: 333, y: 0, w: 334, h: 1000, focused: true },
                    NormalizedTile { x: 667, y: 0, w: 333, h: 1000, focused: false },
                ],
                tiled_count: 3,
                ..TrayVisual::initial(false, LayoutMode::Columns)
            },
        ),
        (
            "monocle",
            TrayVisual {
                monocle: true,
                tiled_count: 3,
                ..TrayVisual::initial(false, LayoutMode::Dwindle)
            },
        ),
        (
            "paused",
            TrayVisual {
                paused: true,
                tiled_count: 3,
                ..TrayVisual::initial(true, LayoutMode::Dwindle)
            },
        ),
    ];

    let cell = 84usize;
    let sheet_w = cell * samples.len();
    let sheet_h = cell * 3;
    let mut sheet = vec![0u8; sheet_w * sheet_h * 4];

    // Row 0 & 1: Dark Windows 11 taskbar (#1F1F1F), Row 2: Light taskbar (#ECEFF4)
    for y in 0..sheet_h {
        let bg = if y < cell * 2 {
            [0x1Fu8, 0x1F, 0x1F, 0xFF]
        } else {
            [0xECu8, 0xEF, 0xF4, 0xFF]
        };
        for x in 0..sheet_w {
            let i = (y * sheet_w + x) * 4;
            sheet[i..i + 4].copy_from_slice(&bg);
        }
    }

    for (idx, (_, vis)) in samples.iter().enumerate() {
        let b32_dark = render_spaceman_icon_bgra(32, vis, false);
        let b16_dark = render_spaceman_icon_bgra(16, vis, false);
        let b32_light = render_spaceman_icon_bgra(32, vis, true);
        blit_nearest_rgba(&mut sheet, sheet_w, idx * cell + 10, 10, &b32_dark, 32, 2);
        blit_nearest_rgba(&mut sheet, sheet_w, idx * cell + 10, cell + 10, &b16_dark, 16, 4);
        blit_nearest_rgba(&mut sheet, sheet_w, idx * cell + 10, cell * 2 + 10, &b32_light, 32, 2);
    }

    let path = out_dir.join("spacewin_tray_contact_sheet.png");
    write_rgba_png(&path, sheet_w as u32, sheet_h as u32, &sheet)?;
    Ok(path)
}

fn blit_nearest_rgba(
    dst: &mut [u8],
    dst_w: usize,
    ox: usize,
    oy: usize,
    src_bgra: &[u32],
    src_sz: usize,
    scale: usize,
) {
    for sy in 0..src_sz {
        for sx in 0..src_sz {
            let px = src_bgra[sy * src_sz + sx];
            let sa = (px >> 24) & 0xFF;
            if sa == 0 {
                continue;
            }
            let sr = (px >> 16) & 0xFF;
            let sg = (px >> 8) & 0xFF;
            let sb = px & 0xFF;
            let inv = 255 - sa;
            for dy in 0..scale {
                for dx in 0..scale {
                    let i = ((oy + sy * scale + dy) * dst_w + (ox + sx * scale + dx)) * 4;
                    let dr = u32::from(dst[i]);
                    let dg = u32::from(dst[i + 1]);
                    let db = u32::from(dst[i + 2]);
                    // src is premultiplied BGRA
                    dst[i] = (sr + (dr * inv + 127) / 255).min(255) as u8;
                    dst[i + 1] = (sg + (dg * inv + 127) / 255).min(255) as u8;
                    dst[i + 2] = (sb + (db * inv + 127) / 255).min(255) as u8;
                    dst[i + 3] = 255;
                }
            }
        }
    }
}

/// Minimal zero-dependency uncompressed-deflate RGBA PNG writer for visual icon QA.
fn write_rgba_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let mut raw = Vec::with_capacity((height as usize) * (1 + (width as usize) * 4));
    for y in 0..height as usize {
        raw.push(0); // PNG filter type 0 (None)
        let row_start = y * (width as usize) * 4;
        raw.extend_from_slice(&rgba[row_start..row_start + (width as usize) * 4]);
    }

    // Wrap raw scanlines in valid zlib stored blocks (RFC 1950 + RFC 1951, zero deps).
    let mut zlib = Vec::with_capacity(raw.len() + 64);
    zlib.push(0x78);
    zlib.push(0x01);
    let mut offset = 0;
    while offset < raw.len() {
        let chunk_len = (raw.len() - offset).min(65535);
        let is_final = offset + chunk_len == raw.len();
        zlib.push(u8::from(is_final));
        let len_u16 = chunk_len as u16;
        let nlen_u16 = !len_u16;
        zlib.extend_from_slice(&len_u16.to_le_bytes());
        zlib.extend_from_slice(&nlen_u16.to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
    }
    let adler = adler32(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);

    std::fs::write(path, png).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn push_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaceman_tray_icon_renders_distinct_states_cleanly() {
        let single = TrayVisual::initial(false, LayoutMode::Dwindle);
        let split = TrayVisual {
            tiles: vec![
                NormalizedTile { x: 0, y: 0, w: 500, h: 1000, focused: true },
                NormalizedTile { x: 500, y: 0, w: 500, h: 500, focused: false },
                NormalizedTile { x: 500, y: 500, w: 500, h: 500, focused: false },
            ],
            tiled_count: 3,
            ..single.clone()
        };
        let monocle = TrayVisual {
            monocle: true,
            tiled_count: 2,
            ..single.clone()
        };
        let paused = TrayVisual::initial(true, LayoutMode::Dwindle);

        let px_single = render_spaceman_icon_bgra(32, &single, false);
        let px_split = render_spaceman_icon_bgra(32, &split, false);
        let px_monocle = render_spaceman_icon_bgra(32, &monocle, false);
        let px_paused = render_spaceman_icon_bgra(32, &paused, false);

        assert_ne!(px_single, px_split);
        assert_ne!(px_split, px_monocle);
        assert_ne!(px_single, px_paused);

        let opaque_count = |buf: &[u32]| buf.iter().filter(|&&p| (p >> 24) > 128).count();
        // Monocle filled box has strictly more lit pixels than outline + dividers, which has more than empty outline.
        assert!(opaque_count(&px_monocle) > opaque_count(&px_split));
        assert!(opaque_count(&px_split) > opaque_count(&px_single));
        assert!(opaque_count(&px_paused) > opaque_count(&px_single));
    }
}
