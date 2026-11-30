//! Multi-monitor enumeration with hardware-stable CCD `monitorDevicePath` identity.
//!
//! Uses `EnumDisplayMonitors` + `GetMonitorInfoW` (strictly respecting `rcWork` for taskbars and
//! top bars) joined with `QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS)` so monitor layouts survive
//! virtual/streaming display hotplugs and display-topology mode switches.

use std::collections::HashMap;
use std::mem::{size_of, zeroed};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows_sys::Win32::Foundation::{BOOL, LPARAM, RECT, TRUE};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

use crate::core::Rect;
use crate::win32::dpi::{dpi_scale, monitor_dpi};

/// `DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL` (16) — used by SudoMaker/Apollo Virtual Display.
const OUTPUT_TECH_INDIRECT_VIRTUAL: i32 = 16;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DisplayInfo {
    /// Hardware-stable identifier (`monitorDevicePath` from CCD, fallback `gdi_name`).
    pub id: String,
    /// Human-readable monitor name (e.g. `"DELL U2723QE"`, `"SudoMaker Virtual Display"`).
    pub friendly_name: String,
    /// Ephemeral GDI device name (e.g. `"\\\\.\\DISPLAY1"`).
    pub gdi_name: String,
    /// Ephemeral Win32 HMONITOR stored as `isize` for JSON/Send safety.
    pub hmonitor: isize,
    /// Full physical monitor bounds (`rcMonitor`).
    pub bounds: Rect,
    /// Usable work area excluding taskbars & top bars (`rcWork`).
    pub work_area: Rect,
    /// Effective monitor DPI (96 = 100%, 144 = 150%, etc.).
    pub dpi: u32,
    pub is_primary: bool,
    pub is_builtin: bool,
    pub is_virtual: bool,
}

impl DisplayInfo {
    #[must_use]
    pub fn scale(&self) -> f32 {
        dpi_scale(self.dpi)
    }
}

#[derive(Clone, Debug)]
struct CcdTargetMeta {
    device_path: String,
    friendly_name: String,
    is_builtin: bool,
    is_virtual: bool,
}

fn query_ccd_targets() -> HashMap<String, CcdTargetMeta> {
    let mut map = HashMap::new();
    let mut num_paths: u32 = 0;
    let mut num_modes: u32 = 0;
    let rc = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
    };
    if rc != 0 || num_paths == 0 {
        return map;
    }

    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = vec![unsafe { zeroed() }; num_paths as usize];
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![unsafe { zeroed() }; num_modes as usize];
    let rc = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut num_paths,
            paths.as_mut_ptr(),
            &mut num_modes,
            modes.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return map;
    }

    for path in paths.iter().take(num_paths as usize) {
        let mut src: DISPLAYCONFIG_SOURCE_DEVICE_NAME = unsafe { zeroed() };
        src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        src.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        src.header.adapterId = path.sourceInfo.adapterId;
        src.header.id = path.sourceInfo.id;

        if unsafe { DisplayConfigGetDeviceInfo(&mut src.header) } != 0 {
            continue;
        }
        let gdi_name = wide_nul_to_string(&src.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        let mut tgt: DISPLAYCONFIG_TARGET_DEVICE_NAME = unsafe { zeroed() };
        tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
        tgt.header.size = size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
        tgt.header.adapterId = path.targetInfo.adapterId;
        tgt.header.id = path.targetInfo.id;

        if unsafe { DisplayConfigGetDeviceInfo(&mut tgt.header) } != 0 {
            continue;
        }

        let device_path = wide_nul_to_string(&tgt.monitorDevicePath);
        let friendly_name = wide_nul_to_string(&tgt.monitorFriendlyDeviceName);
        let tech = tgt.outputTechnology;
        let is_builtin = tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
            || tech == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EMBEDDED;
        let is_virtual = tech == OUTPUT_TECH_INDIRECT_VIRTUAL
            || friendly_name.to_ascii_lowercase().contains("virtual")
            || friendly_name.to_ascii_lowercase().contains("sudomaker")
            || device_path.to_ascii_lowercase().contains("sudovda")
            || device_path.to_ascii_lowercase().contains("display#smkd");

        map.insert(
            gdi_name,
            CcdTargetMeta {
                device_path,
                friendly_name,
                is_builtin,
                is_virtual,
            },
        );
    }

    map
}

/// Enumerate all currently active displays ordered primary-first, then left-to-right.
#[must_use]
pub fn enumerate_displays() -> Vec<DisplayInfo> {
    let ccd = query_ccd_targets();
    let mut raw: Vec<(HMONITOR, MONITORINFOEXW)> = Vec::new();

    unsafe extern "system" fn enum_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(data as *mut Vec<(HMONITOR, MONITORINFOEXW)>) };
        let mut info: MONITORINFOEXW = unsafe { zeroed() };
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo) } != 0 {
            list.push((hmon, info));
        }
        TRUE
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_cb),
            (&mut raw as *mut Vec<(HMONITOR, MONITORINFOEXW)>) as LPARAM,
        );
    }

    let mut displays: Vec<DisplayInfo> = raw
        .into_iter()
        .map(|(hmon, info)| {
            let gdi_name = wide_nul_to_string(&info.szDevice);
            let mi = info.monitorInfo;
            let bounds = Rect::from_ltrb(
                mi.rcMonitor.left,
                mi.rcMonitor.top,
                mi.rcMonitor.right,
                mi.rcMonitor.bottom,
            );
            let work_area = Rect::from_ltrb(
                mi.rcWork.left,
                mi.rcWork.top,
                mi.rcWork.right,
                mi.rcWork.bottom,
            );
            let is_primary = (mi.dwFlags & MONITORINFOF_PRIMARY) != 0;
            let dpi = monitor_dpi(hmon);
            let meta = ccd.get(&gdi_name);

            let id = meta
                .map(|m| m.device_path.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| gdi_name.clone());
            let friendly_name = meta
                .map(|m| m.friendly_name.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| gdi_name.clone());

            DisplayInfo {
                id,
                friendly_name,
                gdi_name,
                hmonitor: hmon as isize,
                bounds,
                work_area,
                dpi,
                is_primary,
                is_builtin: meta.is_some_and(|m| m.is_builtin),
                is_virtual: meta.is_some_and(|m| m.is_virtual),
            }
        })
        .collect();

    displays.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.bounds.x.cmp(&b.bounds.x))
            .then_with(|| a.bounds.y.cmp(&b.bounds.y))
    });
    displays
}

/// Find the display containing `(x, y)`, or nearest display if outside.
#[must_use]
pub fn display_at_point(displays: &[DisplayInfo], x: i32, y: i32) -> Option<&DisplayInfo> {
    displays
        .iter()
        .find(|d| d.bounds.contains(x, y))
        .or_else(|| {
            displays.iter().min_by_key(|d| {
                let cx = x.clamp(d.bounds.x, d.bounds.right());
                let cy = y.clamp(d.bounds.y, d.bounds.bottom());
                let dx = i64::from(x - cx);
                let dy = i64::from(y - cy);
                dx * dx + dy * dy
            })
        })
}

/// Find the display that owns `rect` (largest overlap area, fallback center/nearest).
#[must_use]
pub fn display_for_rect(displays: &[DisplayInfo], rect: Rect) -> Option<&DisplayInfo> {
    let mut best: Option<(&DisplayInfo, i64)> = None;
    for d in displays {
        let (ow, oh) = crate::core::geometry::overlap(rect, d.bounds);
        if ow > 0 && oh > 0 {
            let area = ow * oh;
            if best.is_none_or(|(_, best_area)| area > best_area) {
                best = Some((d, area));
            }
        }
    }
    if let Some((d, _)) = best {
        return Some(d);
    }
    let (cx, cy) = rect.center();
    display_at_point(displays, cx, cy)
}

pub(crate) fn wide_nul_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}
