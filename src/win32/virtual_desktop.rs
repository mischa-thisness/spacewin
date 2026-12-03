//! Documented public COM `IVirtualDesktopManager` wrapper + Windows 11 Virtual Desktop identity.
//!
//! Uses 100% documented Microsoft public APIs (`CLSID_VirtualDesktopManager`,
//! `IID_IVirtualDesktopManager`) with zero undocumented internal COM interfaces so Windows
//! cumulative updates never break SpaceWin.

use std::ffi::c_void;
use std::ptr::null_mut;

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::{BOOL, FALSE, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};

use crate::win32::window::hwnd_from_u32;

/// Fallback desktop identifier when only the single default Windows desktop exists.
pub const DEFAULT_DESKTOP_ID: &str = "default";

/// Documented `CLSID_VirtualDesktopManager` (`{AA509086-5CA9-4C25-8F95-589D3C07B48A}`).
const CLSID_VIRTUAL_DESKTOP_MANAGER: GUID = GUID {
    data1: 0xAA50_9086,
    data2: 0x5CA9,
    data3: 0x4C25,
    data4: [0x8F, 0x95, 0x58, 0x9D, 0x3C, 0x07, 0xB4, 0x8A],
};

/// Documented `IID_IVirtualDesktopManager` (`{A5CD92FF-29BE-454C-8D04-D82879FB3F1B}`).
const IID_VIRTUAL_DESKTOP_MANAGER: GUID = GUID {
    data1: 0xA5CD_92FF,
    data2: 0x29BE,
    data3: 0x454C,
    data4: [0x8D, 0x04, 0xD8, 0x28, 0x79, 0xFB, 0x3F, 0x1B],
};

#[repr(C)]
struct IVirtualDesktopManagerVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    is_window_on_current_virtual_desktop:
        unsafe extern "system" fn(*mut c_void, windows_sys::Win32::Foundation::HWND, *mut BOOL) -> HRESULT,
    get_window_desktop_id:
        unsafe extern "system" fn(*mut c_void, windows_sys::Win32::Foundation::HWND, *mut GUID) -> HRESULT,
    move_window_to_desktop:
        unsafe extern "system" fn(*mut c_void, windows_sys::Win32::Foundation::HWND, *const GUID) -> HRESULT,
}

#[repr(C)]
struct IVirtualDesktopManagerRaw {
    vtbl: *const IVirtualDesktopManagerVtbl,
}

/// STA-thread handle to Windows' documented `IVirtualDesktopManager` COM object.
pub struct VirtualDesktopClient {
    ptr: *mut IVirtualDesktopManagerRaw,
    owns_com_init: bool,
}

impl Default for VirtualDesktopClient {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualDesktopClient {
    #[must_use]
    pub fn new() -> Self {
        let hr_init = unsafe { CoInitializeEx(null_mut(), COINIT_APARTMENTTHREADED as u32) };
        let owns_com_init = hr_init == S_OK || hr_init == S_FALSE;
        if !owns_com_init && hr_init != RPC_E_CHANGED_MODE {
            return Self {
                ptr: null_mut(),
                owns_com_init: false,
            };
        }

        let mut raw: *mut c_void = null_mut();
        let hr = unsafe {
            CoCreateInstance(
                &CLSID_VIRTUAL_DESKTOP_MANAGER,
                null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_VIRTUAL_DESKTOP_MANAGER,
                &mut raw,
            )
        };
        if hr < 0 || raw.is_null() {
            if owns_com_init {
                unsafe { CoUninitialize() };
            }
            return Self {
                ptr: null_mut(),
                owns_com_init: false,
            };
        }

        Self {
            ptr: raw as *mut IVirtualDesktopManagerRaw,
            owns_com_init,
        }
    }

    #[must_use]
    pub fn is_available(&self) -> bool {
        !self.ptr.is_null()
    }

    /// Returns `true` if `hwnd_id` is on the currently active Windows 11 Virtual Desktop
    /// (or if Virtual Desktop COM is unavailable / cannot classify the window).
    #[must_use]
    pub fn is_window_on_current_desktop(&self, hwnd_id: u32) -> bool {
        if self.ptr.is_null() {
            return true;
        }
        let hwnd = hwnd_from_u32(hwnd_id);
        if hwnd.is_null() {
            return true;
        }
        let mut on_current: BOOL = FALSE;
        let hr = unsafe {
            let vtbl = (*self.ptr).vtbl;
            ((*vtbl).is_window_on_current_virtual_desktop)(
                self.ptr as *mut c_void,
                hwnd,
                &mut on_current,
            )
        };
        if hr < 0 {
            // Documented behavior: returns E_FAIL/TYPE_E_ELEMENTNOTFOUND for non-managed or
            // shell/pinned windows; never discard a live window on ambiguous HRESULT.
            return true;
        }
        on_current != 0
    }

    /// Returns the canonical lowercase UUID string of the Windows Virtual Desktop hosting `hwnd_id`.
    #[must_use]
    pub fn window_desktop_id(&self, hwnd_id: u32) -> Option<String> {
        if self.ptr.is_null() {
            return None;
        }
        let hwnd = hwnd_from_u32(hwnd_id);
        if hwnd.is_null() {
            return None;
        }
        let mut guid = GUID {
            data1: 0,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        };
        let hr = unsafe {
            let vtbl = (*self.ptr).vtbl;
            ((*vtbl).get_window_desktop_id)(self.ptr as *mut c_void, hwnd, &mut guid)
        };
        if hr < 0 || is_zero_guid(&guid) {
            return None;
        }
        Some(format_guid(&guid))
    }

    /// Resolves the currently active native Windows 11 Virtual Desktop ID.
    ///
    /// Checks live windows on the current desktop first (exact across all Windows 11 builds),
    /// then falls back to `HKCU\...\Explorer\VirtualDesktops\CurrentVirtualDesktop` for empty
    /// desktops, and finally `fallback` (usually `"default"`).
    #[must_use]
    pub fn detect_current_desktop(&self, live_hwnds: &[u32], fallback: &str) -> String {
        for &hwnd in live_hwnds {
            if self.is_window_on_current_desktop(hwnd)
                && let Some(id) = self.window_desktop_id(hwnd)
            {
                return id;
            }
        }
        if let Some(reg_id) = read_registry_current_desktop_id() {
            return reg_id;
        }
        if !fallback.is_empty() {
            fallback.to_owned()
        } else {
            DEFAULT_DESKTOP_ID.to_owned()
        }
    }

    /// Returns the 1-based Task View index (e.g. `1`, `2`, `3`) and total count of native
    /// Windows Virtual Desktops if listed in Explorer's registry key.
    #[must_use]
    pub fn desktop_ordinal(&self, desktop_id: &str) -> (usize, usize) {
        let all = read_registry_desktop_ids();
        if all.is_empty() {
            return (1, 1);
        }
        let total = all.len();
        let idx = all
            .iter()
            .position(|g| g.eq_ignore_ascii_case(desktop_id))
            .map_or(1, |i| i + 1);
        (idx, total)
    }
}

impl Drop for VirtualDesktopClient {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                let vtbl = (*self.ptr).vtbl;
                ((*vtbl).release)(self.ptr as *mut c_void);
            }
            self.ptr = null_mut();
        }
        if self.owns_com_init {
            unsafe { CoUninitialize() };
            self.owns_com_init = false;
        }
    }
}

#[must_use]
pub fn is_zero_guid(g: &GUID) -> bool {
    g.data1 == 0 && g.data2 == 0 && g.data3 == 0 && g.data4 == [0; 8]
}

#[must_use]
pub fn format_guid(g: &GUID) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

#[must_use]
pub fn parse_guid_bytes(bytes: &[u8]) -> Option<GUID> {
    if bytes.len() < 16 {
        return None;
    }
    let data1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let data2 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let data3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    let mut data4 = [0u8; 8];
    data4.copy_from_slice(&bytes[8..16]);
    let guid = GUID {
        data1,
        data2,
        data3,
        data4,
    };
    (!is_zero_guid(&guid)).then_some(guid)
}

fn read_registry_binary(subkey: &str, value_name: &str) -> Option<Vec<u8>> {
    let subkey_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let value_w: Vec<u16> = value_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: HKEY = null_mut();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if status != 0 || hkey.is_null() {
        return None;
    }
    let mut reg_type: u32 = 0;
    let mut len: u32 = 0;
    let st1 = unsafe {
        RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            null_mut(),
            &mut reg_type,
            null_mut(),
            &mut len,
        )
    };
    if st1 != 0 || len == 0 || len > 16 * 128 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let st2 = unsafe {
        RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            null_mut(),
            &mut reg_type,
            buf.as_mut_ptr(),
            &mut len,
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if st2 != 0 {
        return None;
    }
    buf.truncate(len as usize);
    Some(buf)
}

fn read_registry_current_desktop_id() -> Option<String> {
    let bytes = read_registry_binary(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops",
        "CurrentVirtualDesktop",
    )?;
    let guid = parse_guid_bytes(&bytes)?;
    Some(format_guid(&guid))
}

fn read_registry_desktop_ids() -> Vec<String> {
    let Some(bytes) = read_registry_binary(
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops",
        "VirtualDesktopIDs",
    ) else {
        return Vec::new();
    };
    bytes
        .chunks_exact(16)
        .filter_map(parse_guid_bytes)
        .map(|g| format_guid(&g))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guid_bytes_parse_and_format_canonical_uuid() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&0xAA50_9086u32.to_le_bytes());
        raw.extend_from_slice(&0x5CA9u16.to_le_bytes());
        raw.extend_from_slice(&0x4C25u16.to_le_bytes());
        raw.extend_from_slice(&[0x8F, 0x95, 0x58, 0x9D, 0x3C, 0x07, 0xB4, 0x8A]);
        let g = parse_guid_bytes(&raw).expect("valid guid");
        assert_eq!(format_guid(&g), "aa509086-5ca9-4c25-8f95-589d3c07b48a");
        assert!(parse_guid_bytes(&[0u8; 16]).is_none());
        assert!(parse_guid_bytes(&[1u8; 8]).is_none());
    }
}
