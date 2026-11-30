//! Per-Monitor DPI v2 initialization and monitor scale helpers.

use windows_sys::Win32::Graphics::Gdi::HMONITOR;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};

/// Must be called as early as possible in `main()` (complementing `app.manifest`).
pub fn enable_per_monitor_v2() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Returns effective DPI (e.g. 96 = 100%, 144 = 150%, 168 = 175%) for `hmonitor`.
#[must_use]
#[allow(clippy::not_unsafe_ptr_arg_deref)] // HMONITOR is an opaque Win32 handle, not a Rust pointer.
pub fn monitor_dpi(hmonitor: HMONITOR) -> u32 {
    let mut dpi_x: u32 = 96;
    let mut dpi_y: u32 = 96;
    let hr = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
    if hr == 0 && dpi_x > 0 { dpi_x } else { 96 }
}

#[must_use]
pub fn dpi_scale(dpi: u32) -> f32 {
    (dpi as f32) / 96.0
}
