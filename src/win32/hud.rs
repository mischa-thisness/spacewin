//! Transient OLED-safe Action HUD capsule (`SpaceWinActionHud`).
//!
//! High-refresh OLED VRR/MPO invariants:
//! - Strictly `SW_HIDE` at rest (`visible == false`, zero background timers).
//! - `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`
//!   + `DWMWA_TRANSITIONS_FORCEDISABLED = 1` so dismiss completes in 1 frame with zero MPO linger.
//! - Auto-hides after ~850 ms driven by the daemon's event-driven timer.

use std::mem::{size_of, zeroed};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT,
    DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, FW_NORMAL,
    FW_SEMIBOLD, OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, RegisterClassExW, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow,
    ULW_ALPHA, UpdateLayeredWindow, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::config::HudPosition;
use crate::core::Rect;
use crate::win32::tray::NormalizedTile;

const HUD_TTL: Duration = Duration::from_millis(850);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HudTone {
    Sky,
    Green,
    Amber,
    Violet,
    Coral,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HudGlyph {
    Dwindle,
    Columns,
    Dot,
    LiveLayout {
        tiles: Vec<NormalizedTile>,
        monocle: bool,
        paused: bool,
    },
}

pub struct ActionHud {
    hwnd: HWND,
    visible: bool,
    hide_at: Option<Instant>,
}

impl ActionHud {
    pub fn new() -> Result<Self, String> {
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class_name: Vec<u16> = "SpaceWinActionHud\0".encode_utf16().collect();

        unsafe extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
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

        let ex_style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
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
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            )
        };
        if hwnd.is_null() {
            return Err("failed to create SpaceWin action HUD window".into());
        }

        let disable: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_TRANSITIONS_FORCEDISABLED as u32,
                (&disable as *const i32).cast(),
                size_of::<i32>() as u32,
            );
            ShowWindow(hwnd, SW_HIDE);
        }

        Ok(Self {
            hwnd,
            visible: false,
            hide_at: None,
        })
    }

    #[must_use]
    pub fn hwnd_u32(&self) -> u32 {
        crate::win32::window::u32_from_hwnd(self.hwnd)
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    #[must_use]
    pub fn hide_deadline(&self) -> Option<Instant> {
        if self.visible { self.hide_at } else { None }
    }

    pub fn poll_expire(&mut self) {
        if self.visible
            && self
                .hide_at
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.hide();
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        work_area: Rect,
        dpi: u32,
        position: HudPosition,
        title: &str,
        subtitle: Option<&str>,
        tone: HudTone,
        glyph: &HudGlyph,
    ) {
        let scale = ((dpi.max(72)) as f32) / 96.0;
        if render_hud_capsule(self.hwnd, work_area, scale, position, title, subtitle, tone, glyph) {
            if !self.visible {
                unsafe {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                    SetWindowPos(
                        self.hwnd,
                        HWND_TOPMOST,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
                self.visible = true;
            }
            self.hide_at = Some(Instant::now() + HUD_TTL);
        }
    }

    pub fn hide(&mut self) {
        if !self.visible {
            self.hide_at = None;
            return;
        }
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
        self.hide_at = None;
    }
}

impl Drop for ActionHud {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = std::ptr::null_mut();
        }
    }
}

fn tone_rgb(tone: HudTone) -> (u8, u8, u8) {
    match tone {
        HudTone::Sky => (0x38, 0xBD, 0xF8),
        HudTone::Green => (0x4C, 0xDF, 0x7A),
        HudTone::Amber => (0xFF, 0xB8, 0x4D),
        HudTone::Violet => (0xA7, 0x8B, 0xFA),
        HudTone::Coral => (0xFF, 0x6B, 0x6B),
    }
}

fn make_hud_font(size_dip: f32, scale: f32, weight: u32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let height = -((size_dip * scale).round() as i32).max(10);
    let mut face = [0u16; 32];
    for (dst, ch) in face
        .iter_mut()
        .zip("Segoe UI Variable Text".encode_utf16().take(31))
    {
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
            face.as_ptr(),
        )
    }
}

fn measure_text_px(
    dc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
    text: &str,
) -> i32 {
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return 0;
    }
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        let prev = SelectObject(dc, font);
        let _ = DrawTextW(
            dc,
            wide.as_ptr(),
            wide.len() as i32,
            &mut rc,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(dc, prev);
    }
    (rc.right - rc.left).max(0)
}

#[allow(clippy::too_many_arguments)]
fn render_hud_capsule(
    hwnd: HWND,
    work_area: Rect,
    scale: f32,
    position: HudPosition,
    title: &str,
    subtitle: Option<&str>,
    tone: HudTone,
    glyph: &HudGlyph,
) -> bool {
    unsafe {
        let mem_dc = CreateCompatibleDC(std::ptr::null_mut());
        if mem_dc.is_null() {
            return false;
        }
        let f_title = make_hud_font(13.0, scale, FW_SEMIBOLD);
        let f_sub = make_hud_font(11.5, scale, FW_NORMAL);

        let title_w = measure_text_px(mem_dc, f_title, title);
        let sub_w = subtitle.map_or(0, |s| measure_text_px(mem_dc, f_sub, s));
        let sep_w = if sub_w > 0 { (16.0 * scale).round() as i32 } else { 0 };
        let icon_zone = (38.0 * scale).round() as i32;
        let pad_right = (18.0 * scale).round() as i32;

        let max_w = ((460.0 * scale).round() as i32).min(work_area.width - 32);
        let w = (icon_zone + title_w + sep_w + sub_w + pad_right).clamp((160.0 * scale).round() as i32, max_w.max(160));
        let h = (40.0 * scale).round() as i32;

        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbmp =
            CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if hbmp.is_null() || bits.is_null() {
            DeleteObject(f_title);
            DeleteObject(f_sub);
            DeleteDC(mem_dc);
            return false;
        }

        let old_obj = SelectObject(mem_dc, hbmp);
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);
        pixels.fill(0);

        let accent = tone_rgb(tone);
        let bg = (0x14u8, 0x18u8, 0x22u8);
        let border = (
            ((u16::from(accent.0) * 2 + 0x38) / 3) as u8,
            ((u16::from(accent.1) * 2 + 0x46) / 3) as u8,
            ((u16::from(accent.2) * 2 + 0x5A) / 3) as u8,
        );

        let rad = (h as f32) * 0.5;
        let bw = (1.25 * scale).max(1.0);
        let cx = (w as f32) * 0.5;
        let cy = (h as f32) * 0.5;
        let hx = cx - rad;
        let hy = cy - rad;
        let stride = w as usize;

        for py in 0..h {
            let dy = (py as f32 + 0.5 - cy).abs() - hy;
            let row = (py as usize) * stride;
            for px in 0..w {
                let dx = (px as f32 + 0.5 - cx).abs() - hx;
                let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - rad;
                if dist >= 0.75 {
                    continue;
                }
                let outer_cov = (0.5 - dist).clamp(0.0, 1.0);
                let inner_cov = (0.5 - (dist + bw)).clamp(0.0, 1.0);
                let border_cov = (outer_cov - inner_cov).clamp(0.0, 1.0);
                let bg_alpha = (242.0 * inner_cov) as u8;
                let bd_alpha = (210.0 * border_cov) as u8;
                let r = ((u32::from(bg.0) * u32::from(bg_alpha)
                    + u32::from(border.0) * u32::from(bd_alpha))
                    / 255)
                    .min(255) as u8;
                let g = ((u32::from(bg.1) * u32::from(bg_alpha)
                    + u32::from(border.1) * u32::from(bd_alpha))
                    / 255)
                    .min(255) as u8;
                let b = ((u32::from(bg.2) * u32::from(bg_alpha)
                    + u32::from(border.2) * u32::from(bd_alpha))
                    / 255)
                    .min(255) as u8;
                let a = (u16::from(bg_alpha) + u16::from(bd_alpha)).min(255) as u8;
                pixels[row + px as usize] =
                    (u32::from(a) << 24) | (u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b);
            }
        }

        // Draw crisp vector glyph on left
        let gx = (14.0 * scale).round() as i32;
        let gs = (16.0 * scale).round() as i32;
        let gy = (h - gs) / 2;
        match glyph {
            HudGlyph::Dwindle => {
                let gap = (2.0 * scale).round().max(1.0) as i32;
                let half = (gs - gap) / 2;
                fill_opaque_rect(pixels, w, h, Rect::new(gx, gy, half, gs), accent);
                fill_opaque_rect(
                    pixels,
                    w,
                    h,
                    Rect::new(gx + half + gap, gy, half, half),
                    (0x60, 0xA5, 0xFA),
                );
                fill_opaque_rect(
                    pixels,
                    w,
                    h,
                    Rect::new(gx + half + gap, gy + half + gap, half, gs - half - gap),
                    (0xE2, 0xE8, 0xF0),
                );
            }
            HudGlyph::Columns => {
                let gap = (2.0 * scale).round().max(1.0) as i32;
                let col = ((gs - gap * 2) / 3).max(2);
                fill_opaque_rect(pixels, w, h, Rect::new(gx, gy, col, gs), accent);
                fill_opaque_rect(
                    pixels,
                    w,
                    h,
                    Rect::new(gx + col + gap, gy, col, gs),
                    (0x60, 0xA5, 0xFA),
                );
                fill_opaque_rect(
                    pixels,
                    w,
                    h,
                    Rect::new(gx + (col + gap) * 2, gy, col, gs),
                    (0xE2, 0xE8, 0xF0),
                );
            }
            HudGlyph::LiveLayout {
                tiles,
                monocle,
                paused,
            } => {
                // Spaceman-style miniature live layout glyph (20×14 DIPs, highlighting focused tile!)
                let lw = (20.0 * scale).round() as i32;
                let lh = (14.0 * scale).round() as i32;
                let lx = (12.0 * scale).round() as i32;
                let ly = (h - lh) / 2;
                let bw = (1.5 * scale).round().max(1.0) as i32;
                let frame_rgb = if *paused { (0x8E, 0x8E, 0x93) } else { (0xE2, 0xE8, 0xF0) };
                if *monocle && !*paused {
                    fill_opaque_rect(pixels, w, h, Rect::new(lx, ly, lw, lh), accent);
                } else {
                    // Frame border
                    fill_opaque_rect(pixels, w, h, Rect::new(lx, ly, lw, bw), frame_rgb);
                    fill_opaque_rect(pixels, w, h, Rect::new(lx, ly + lh - bw, lw, bw), frame_rgb);
                    fill_opaque_rect(pixels, w, h, Rect::new(lx, ly, bw, lh), frame_rgb);
                    fill_opaque_rect(pixels, w, h, Rect::new(lx + lw - bw, ly, bw, lh), frame_rgb);
                    if *paused {
                        let bar_w = (2.0 * scale).round().max(2.0) as i32;
                        let bar_h = (6.0 * scale).round().max(4.0) as i32;
                        let gap = (2.5 * scale).round().max(2.0) as i32;
                        let bx = lx + (lw - (bar_w * 2 + gap)) / 2;
                        let by = ly + (lh - bar_h) / 2;
                        fill_opaque_rect(pixels, w, h, Rect::new(bx, by, bar_w, bar_h), accent);
                        fill_opaque_rect(pixels, w, h, Rect::new(bx + bar_w + gap, by, bar_w, bar_h), accent);
                    } else {
                        let ix = lx + bw + 1;
                        let iy = ly + bw + 1;
                        let iw = (lw - (bw + 1) * 2).max(2);
                        let ih = (lh - (bw + 1) * 2).max(2);
                        for t in tiles {
                            let tx = ix + ((i32::from(t.x) * iw) / 1000);
                            let ty = iy + ((i32::from(t.y) * ih) / 1000);
                            let tw = ((i32::from(t.w) * iw) / 1000 - 1).max(1);
                            let th = ((i32::from(t.h) * ih) / 1000 - 1).max(1);
                            let col = if t.focused { accent } else { (0x4A, 0x58, 0x70) };
                            fill_opaque_rect(pixels, w, h, Rect::new(tx, ty, tw, th), col);
                        }
                    }
                }
            }
            HudGlyph::Dot => {
                let dot_cx = 20.0 * scale;
                let dot_cy = (h as f32) * 0.5;
                let dot_r = 4.5 * scale;
                for py in 0..h {
                    for px in 0..w {
                        let d = (px as f32 + 0.5 - dot_cx).hypot(py as f32 + 0.5 - dot_cy) - dot_r;
                        if d < 0.5 {
                            let cov = (0.5 - d).clamp(0.0, 1.0);
                            if cov > 0.3 {
                                pixels[(py as usize) * stride + px as usize] = premul(accent, 255);
                            }
                        }
                    }
                }
            }
        }

        // Draw crisp title + optional muted subtitle with ClearType, then fix GDI zero-alpha pixels.
        SetBkMode(mem_dc, TRANSPARENT as i32);
        let text_left = icon_zone;
        let title_wide: Vec<u16> = title.encode_utf16().collect();
        let mut rc_t = RECT {
            left: text_left,
            top: 0,
            right: (text_left + title_w + 4).min(w - pad_right),
            bottom: h,
        };
        let prev_f = SelectObject(mem_dc, f_title);
        SetTextColor(mem_dc, 0x00FA_F7F5); // #F5F7FA
        let _ = DrawTextW(
            mem_dc,
            title_wide.as_ptr(),
            title_wide.len() as i32,
            &mut rc_t,
            DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
        );

        if let Some(sub) = subtitle
            && sub_w > 0
            && text_left + title_w + sep_w + 16 < w - pad_right
        {
            let sub_wide: Vec<u16> = format!("·  {sub}").encode_utf16().collect();
            let mut rc_s = RECT {
                left: text_left + title_w + (6.0 * scale).round() as i32,
                top: 0,
                right: w - pad_right,
                bottom: h,
            };
            SelectObject(mem_dc, f_sub);
            SetTextColor(mem_dc, 0x00BA_A99E); // #9EA9BA
            let _ = DrawTextW(
                mem_dc,
                sub_wide.as_ptr(),
                sub_wide.len() as i32,
                &mut rc_s,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
        }
        SelectObject(mem_dc, prev_f);

        // GDI DrawTextW writes alpha=0 on touched pixels; restore premultiplied alpha=255 inside capsule.
        for py in 2..(h - 2) {
            let row = (py as usize) * stride;
            for px in text_left.max(2)..(w - 2) {
                let p = pixels[row + px as usize];
                if (p >> 24) == 0 && (p & 0x00FF_FFFF) != 0 {
                    pixels[row + px as usize] = 0xFF00_0000 | (p & 0x00FF_FFFF);
                }
            }
        }

        let dst_x = work_area.x + (work_area.width - w) / 2;
        let edge_pad = (16.0 * scale).round() as i32;
        let dst_y = match position {
            HudPosition::Top => work_area.y + edge_pad,
            HudPosition::Bottom => (work_area.y + work_area.height - h - edge_pad).max(work_area.y + edge_pad),
        };
        let dst_pt = POINT { x: dst_x, y: dst_y };
        let size = SIZE { cx: w, cy: h };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };

        let ok = UpdateLayeredWindow(
            hwnd,
            std::ptr::null_mut(),
            &dst_pt,
            &size,
            mem_dc,
            &src_pt,
            0,
            &blend,
            ULW_ALPHA,
        ) != 0;

        SelectObject(mem_dc, old_obj);
        DeleteObject(hbmp);
        DeleteObject(f_title);
        DeleteObject(f_sub);
        DeleteDC(mem_dc);
        ok
    }
}

fn fill_opaque_rect(pixels: &mut [u32], stride: i32, height: i32, rect: Rect, rgb: (u8, u8, u8)) {
    let px = premul(rgb, 255);
    for py in rect.y.max(0)..(rect.y + rect.height).min(height) {
        let row = (py as usize) * (stride as usize);
        for px_i in rect.x.max(0)..(rect.x + rect.width).min(stride) {
            pixels[row + px_i as usize] = px;
        }
    }
}

#[inline]
fn premul(rgb: (u8, u8, u8), a: u8) -> u32 {
    let af = u32::from(a);
    let r = (u32::from(rgb.0) * af + 127) / 255;
    let g = (u32::from(rgb.1) * af + 127) / 255;
    let b = (u32::from(rgb.2) * af + 127) / 255;
    (af << 24) | (r << 16) | (g << 8) | b
}
