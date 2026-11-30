//! Transient OLED-safe translucent drag drop-zone preview overlay.
//!
//! High-refresh OLED VRR/MPO invariant:
//! - Kept strictly `SW_HIDE` at rest (zero topmost composition window while idle).
//! - Shown ONLY while an active pointer move-drag has a valid drop target.
//! - Immediately hidden on `EVENT_SYSTEM_MOVESIZEEND` or cancel with DWM transitions disabled.

use std::mem::{size_of, zeroed};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, SelectObject,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, RegisterClassExW, SW_HIDE,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, ShowWindow,
    ULW_ALPHA, UpdateLayeredWindow, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::core::Rect;

pub struct PreviewOverlay {
    hwnd: HWND,
    visible: bool,
    last_rect: Option<Rect>,
    last_style: Option<((u8, u8, u8), u8)>,
}

impl PreviewOverlay {
    pub fn new() -> Result<Self, String> {
        let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let class_name: Vec<u16> = "SpaceWinPreviewOverlay\0".encode_utf16().collect();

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
            return Err("failed to create SpaceWin preview overlay window".into());
        }

        // Disable DWM fade transitions so show/hide completes in 1 frame with zero MPO linger.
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
            last_rect: None,
            last_style: None,
        })
    }

    /// Render a sleek translucent rounded rectangle with crisp border strictly at `rect`.
    pub fn show(&mut self, rect: Rect, rgb: (u8, u8, u8), opacity: u8) {
        if rect.width < 8 || rect.height < 8 {
            self.hide();
            return;
        }
        // Inset slightly so preview sits cleanly inside tile boundaries.
        let inset = 4.min(rect.width / 8).min(rect.height / 8);
        let draw_rect = Rect::new(
            rect.x + inset,
            rect.y + inset,
            (rect.width - inset * 2).max(4),
            (rect.height - inset * 2).max(4),
        );

        let style_key = (rgb, opacity);
        if self.visible && self.last_rect == Some(draw_rect) && self.last_style == Some(style_key) {
            return;
        }

        if render_layered_card(self.hwnd, draw_rect, rgb, opacity) {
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
            self.last_rect = Some(draw_rect);
            self.last_style = Some(style_key);
        }
    }

    pub fn hide(&mut self) {
        if !self.visible {
            return;
        }
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
        }
        self.visible = false;
        self.last_rect = None;
    }
}

impl Drop for PreviewOverlay {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = std::ptr::null_mut();
        }
    }
}

/// Draw a 32-bit premultiplied BGRA rounded card directly into a DIB section and push via `UpdateLayeredWindow`.
fn render_layered_card(hwnd: HWND, rect: Rect, rgb: (u8, u8, u8), fill_alpha: u8) -> bool {
    let w = rect.width.clamp(4, 8192);
    let h = rect.height.clamp(4, 8192);

    unsafe {
        let mem_dc = CreateCompatibleDC(std::ptr::null_mut());
        if mem_dc.is_null() {
            return false;
        }

        let mut bmi: BITMAPINFO = zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down DIB
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if hbmp.is_null() || bits.is_null() {
            DeleteDC(mem_dc);
            return false;
        }

        let old_obj = SelectObject(mem_dc, hbmp);
        let pixel_count = (w as usize) * (h as usize);
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), pixel_count);

        let (r, g, b) = rgb;
        let border_alpha = fill_alpha.saturating_add(140).min(235);
        let br = r.saturating_add(36);
        let bg = g.saturating_add(36);
        let bb = b.saturating_add(36);

        let fill_px = premul_bgra(r, g, b, fill_alpha);
        let border_px = premul_bgra(br, bg, bb, border_alpha);
        let radius = 12_i32.min(w / 4).min(h / 4);
        let border = 3_i32;

        // Fast interior fill first, then draw borders & rounded corners cleanly.
        pixels.fill(fill_px);

        let wu = w as usize;
        for y in 0..h {
            let row_off = (y as usize) * wu;
            let in_top_band = y < radius || y < border;
            let in_bot_band = y >= h - radius || y >= h - border;

            if !in_top_band && !in_bot_band {
                // Fast scanline: only border pixels on left and right edges!
                for x in 0..border.min(w) {
                    pixels[row_off + (x as usize)] = border_px;
                }
                for x in (w - border).max(0)..w {
                    pixels[row_off + (x as usize)] = border_px;
                }
                continue;
            }

            for x in 0..w {
                let d = rounded_rect_sdf(x, y, w, h, radius);
                let px = if d > 0.5 {
                    0u32
                } else if d > -(border as f32) {
                    border_px
                } else {
                    fill_px
                };
                pixels[row_off + (x as usize)] = px;
            }
        }

        let dst_pt = POINT {
            x: rect.x,
            y: rect.y,
        };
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
        DeleteDC(mem_dc);
        ok
    }
}

#[inline]
fn premul_bgra(r: u8, g: u8, b: u8, a: u8) -> u32 {
    let af = u32::from(a);
    let pr = (u32::from(r) * af + 127) / 255;
    let pg = (u32::from(g) * af + 127) / 255;
    let pb = (u32::from(b) * af + 127) / 255;
    (af << 24) | (pr << 16) | (pg << 8) | pb
}

#[inline]
fn rounded_rect_sdf(x: i32, y: i32, w: i32, h: i32, r: i32) -> f32 {
    let half_w = (w as f32) * 0.5;
    let half_h = (h as f32) * 0.5;
    let rf = r as f32;
    let px = ((x as f32) + 0.5 - half_w).abs() - (half_w - rf);
    let py = ((y as f32) + 0.5 - half_h).abs() - (half_h - rf);
    let out_dist = (px.max(0.0).powi(2) + py.max(0.0).powi(2)).sqrt();
    let in_dist = px.max(py).min(0.0);
    out_dist + in_dist - rf
}
