//! Atomic DWM-compensated window frame application, mixed-DPI two-pass settling, and focus.

use std::mem::zeroed;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, FALSE, GetLastError, HWND, POINT, TRUE,
};
use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON, VK_XBUTTON1, VK_XBUTTON2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BeginDeferWindowPos, BringWindowToTop, DeferWindowPos,
    EndDeferWindowPos, GetCursorPos, GetForegroundWindow, GetSystemMetrics,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsHungAppWindow, IsIconic,
    IsWindow, IsZoomed, SM_SWAPBUTTON, SW_MINIMIZE, SW_RESTORE, SW_SHOWMINNOACTIVE,
    SW_SHOWNOACTIVATE, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetCursorPos, SetForegroundWindow, SetWindowPos,
    ShowWindowAsync,
};

use crate::core::Rect;
use crate::win32::dpi::monitor_dpi;
use crate::win32::window::{
    BorderInsets, get_extended_frame_bounds, get_window_rect, hwnd_from_u32, u32_from_hwnd,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApplyOutcome {
    Applied,
    Unchanged,
    /// Pass 1 applied across a DPI boundary or unmaximize; schedule a short non-blocking settle pass.
    PendingSettle,
    Constrained { actual: Rect },
    AccessDenied,
    Hung,
    Gone,
    Failed(u32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApplyResult {
    pub hwnd: u32,
    pub target: Rect,
    pub outcome: ApplyOutcome,
}

/// Apply visible-bounds `placements` onto a display at `target_dpi`.
///
/// - Compensates per-window DWM invisible resize borders (`GetWindowRect - DWMWA_EXTENDED_FRAME_BOUNDS`).
/// - Skips hung apps (`IsHungAppWindow`) so layout never freezes.
/// - Handles UIPI (`ERROR_ACCESS_DENIED`) cleanly per window without aborting sibling updates.
/// - Runs a two-pass `SetWindowPos` settle whenever a window crosses a DPI boundary.
/// - When `async_swp == false` (commit/reconcile), applies synchronously on non-hung windows so
///   post-apply `DWMWA_EXTENDED_FRAME_BOUNDS` readback reflects true refused minimums (never stale
///   pre-resize dimensions). When `async_swp == true` (mid-drag sibling preview), uses
///   `SWP_ASYNCWINDOWPOS` and never reports false min-size constraints.
#[must_use]
pub fn apply_placements(
    placements: &[(u32, Rect)],
    target_dpi: u32,
    exact: bool,
    async_swp: bool,
) -> Vec<ApplyResult> {
    let tol = if exact { 0 } else { 2 };
    let mut results = Vec::with_capacity(placements.len());
    let mut same_dpi_batch: Vec<(u32, HWND, Rect, Rect, Rect)> = Vec::new();
    let mut cross_dpi_list: Vec<(u32, HWND, Rect, Rect)> = Vec::new();

    for &(hwnd_id, target) in placements {
        let hwnd = hwnd_from_u32(hwnd_id);
        if unsafe { IsWindow(hwnd) } == 0 {
            results.push(ApplyResult {
                hwnd: hwnd_id,
                target,
                outcome: ApplyOutcome::Gone,
            });
            continue;
        }
        if unsafe { IsHungAppWindow(hwnd) } != 0 {
            results.push(ApplyResult {
                hwnd: hwnd_id,
                target,
                outcome: ApplyOutcome::Hung,
            });
            continue;
        }

        // Unmaximize asynchronously without blocking the daemon message loop, then settle in ~24 ms.
        let was_zoomed = unsafe { IsZoomed(hwnd) } != 0;
        if was_zoomed {
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            results.push(ApplyResult {
                hwnd: hwnd_id,
                target,
                outcome: ApplyOutcome::PendingSettle,
            });
            continue;
        }

        let Some(outer) = get_window_rect(hwnd) else {
            results.push(ApplyResult {
                hwnd: hwnd_id,
                target,
                outcome: ApplyOutcome::Gone,
            });
            continue;
        };
        let visible = get_extended_frame_bounds(hwnd).unwrap_or(outer);
        if visible.approximately_equals(target, tol) {
            results.push(ApplyResult {
                hwnd: hwnd_id,
                target,
                outcome: ApplyOutcome::Unchanged,
            });
            continue;
        }

        let cur_mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let cur_dpi = if !cur_mon.is_null() {
            monitor_dpi(cur_mon)
        } else {
            target_dpi
        };

        if cur_dpi != target_dpi {
            cross_dpi_list.push((hwnd_id, hwnd, visible, target));
        } else {
            let insets = compute_insets(outer, visible);
            let swp = inflate_for_insets(target, insets);
            same_dpi_batch.push((hwnd_id, hwnd, visible, target, swp));
        }
    }

    // 1. Atomic batch for same-DPI windows, with automatic per-window fallback if any window
    //    (e.g., elevated UIPI window) causes DeferWindowPos to fail.
    if !same_dpi_batch.is_empty() {
        let batch_ok = apply_batch_dwp(&same_dpi_batch, async_swp);
        if batch_ok {
            for (hwnd_id, hwnd, prev_vis, target, _) in same_dpi_batch {
                if async_swp {
                    results.push(ApplyResult {
                        hwnd: hwnd_id,
                        target,
                        outcome: ApplyOutcome::Applied,
                    });
                } else {
                    results.push(readback_result(hwnd_id, hwnd, prev_vis, target, tol));
                }
            }
        } else {
            for (hwnd_id, hwnd, prev_vis, target, swp) in same_dpi_batch {
                results.push(apply_single_swp(hwnd_id, hwnd, prev_vis, target, swp, tol, async_swp));
            }
        }
    }

    // 2. Non-blocking pass 1 for cross-DPI moves across mixed-DPI monitors.
    //    Pass 2 runs automatically via a ~24 ms timer tick after WM_DPICHANGED rescales insets.
    for (hwnd_id, hwnd, _prev_vis, target) in cross_dpi_list {
        results.push(apply_cross_dpi_first_pass(hwnd_id, hwnd, target));
    }

    results
}

fn apply_batch_dwp(items: &[(u32, HWND, Rect, Rect, Rect)], async_swp: bool) -> bool {
    let mut hdwp = unsafe { BeginDeferWindowPos(items.len() as i32) };
    if hdwp.is_null() {
        return false;
    }
    let flags = if async_swp {
        SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS
    } else {
        SWP_NOACTIVATE | SWP_NOZORDER
    };
    for &(_, hwnd, _, _, swp) in items {
        hdwp = unsafe {
            DeferWindowPos(
                hdwp,
                hwnd,
                std::ptr::null_mut(),
                swp.x,
                swp.y,
                swp.width.max(1),
                swp.height.max(1),
                flags,
            )
        };
        if hdwp.is_null() {
            return false;
        }
    }
    unsafe { EndDeferWindowPos(hdwp) != 0 }
}

fn apply_single_swp(
    hwnd_id: u32,
    hwnd: HWND,
    prev_vis: Rect,
    target: Rect,
    swp: Rect,
    tol: i32,
    async_swp: bool,
) -> ApplyResult {
    let flags = if async_swp {
        SWP_NOACTIVATE | SWP_NOZORDER | SWP_ASYNCWINDOWPOS
    } else {
        SWP_NOACTIVATE | SWP_NOZORDER
    };
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            swp.x,
            swp.y,
            swp.width.max(1),
            swp.height.max(1),
            flags,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        let outcome = if err == ERROR_ACCESS_DENIED {
            ApplyOutcome::AccessDenied
        } else if unsafe { IsWindow(hwnd) } == 0 {
            ApplyOutcome::Gone
        } else {
            ApplyOutcome::Failed(err)
        };
        return ApplyResult {
            hwnd: hwnd_id,
            target,
            outcome,
        };
    }
    if async_swp {
        ApplyResult {
            hwnd: hwnd_id,
            target,
            outcome: ApplyOutcome::Applied,
        }
    } else {
        readback_result(hwnd_id, hwnd, prev_vis, target, tol)
    }
}

fn apply_cross_dpi_first_pass(hwnd_id: u32, hwnd: HWND, target: Rect) -> ApplyResult {
    let Some(outer) = get_window_rect(hwnd) else {
        return ApplyResult {
            hwnd: hwnd_id,
            target,
            outcome: ApplyOutcome::Gone,
        };
    };
    let visible = get_extended_frame_bounds(hwnd).unwrap_or(outer);
    let insets = compute_insets(outer, visible);
    let swp = inflate_for_insets(target, insets);
    let ok = unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            swp.x,
            swp.y,
            swp.width.max(1),
            swp.height.max(1),
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
    };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        return ApplyResult {
            hwnd: hwnd_id,
            target,
            outcome: if err == ERROR_ACCESS_DENIED {
                ApplyOutcome::AccessDenied
            } else {
                ApplyOutcome::Failed(err)
            },
        };
    }
    ApplyResult {
        hwnd: hwnd_id,
        target,
        outcome: ApplyOutcome::PendingSettle,
    }
}

fn readback_result(
    hwnd_id: u32,
    hwnd: HWND,
    prev_vis: Rect,
    target: Rect,
    tol: i32,
) -> ApplyResult {
    let actual = get_extended_frame_bounds(hwnd).or_else(|| get_window_rect(hwnd));
    let Some(actual) = actual else {
        return ApplyResult {
            hwnd: hwnd_id,
            target,
            outcome: ApplyOutcome::Gone,
        };
    };
    let wider = actual.width > target.width + tol.max(2);
    let taller = actual.height > target.height + tol.max(2);
    // Guard against unapplied / in-flight frames: if the window didn't even move to the target
    // origin and stayed byte-identical to `prev_vis`, treat as Applied instead of recording a
    // bogus pre-resize dimension as a permanent minimum size.
    let stale_unmoved = actual == prev_vis && !actual.position_approximately_equals(target, 12);
    let outcome = if (wider || taller) && !stale_unmoved {
        ApplyOutcome::Constrained { actual }
    } else {
        ApplyOutcome::Applied
    };
    ApplyResult {
        hwnd: hwnd_id,
        target,
        outcome,
    }
}

#[must_use]
pub fn compute_insets(outer: Rect, visible: Rect) -> BorderInsets {
    BorderInsets {
        left: (visible.x - outer.x).max(0),
        top: (visible.y - outer.y).max(0),
        right: (outer.right() - visible.right()).max(0),
        bottom: (outer.bottom() - visible.bottom()).max(0),
    }
}

/// Exact inverse of DWM invisible resize shadows so `DWMWA_EXTENDED_FRAME_BOUNDS` lands cleanly on `target`.
#[must_use]
pub fn inflate_for_insets(target: Rect, insets: BorderInsets) -> Rect {
    Rect {
        x: target.x - insets.left,
        y: target.y - insets.top,
        width: target.width + insets.left + insets.right,
        height: target.height + insets.top + insets.bottom,
    }
}

/// Restore a single window cleanly to its saved pre-tiling visible rect.
pub fn restore_window_frame(hwnd_id: u32, target: Rect) -> ApplyOutcome {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 {
        return ApplyOutcome::Gone;
    }
    if unsafe { IsHungAppWindow(hwnd) } != 0 {
        return ApplyOutcome::Hung;
    }
    if unsafe { IsIconic(hwnd) } != 0 {
        return ApplyOutcome::Unchanged;
    }
    let Some(outer) = get_window_rect(hwnd) else {
        return ApplyOutcome::Gone;
    };
    let visible = get_extended_frame_bounds(hwnd).unwrap_or(outer);
    let swp = inflate_for_insets(target, compute_insets(outer, visible));
    apply_single_swp(hwnd_id, hwnd, visible, target, swp, 2, false).outcome
}

/// Toggle Win32 always-on-top (`HWND_TOPMOST` / `HWND_NOTOPMOST`) for Spaceman-compatible `pin`.
pub fn set_window_topmost(hwnd_id: u32, topmost: bool) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 || unsafe { IsHungAppWindow(hwnd) } != 0 {
        return false;
    }
    let insert_after = if topmost { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe {
        SetWindowPos(
            hwnd,
            insert_after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        ) != 0
    }
}

/// Safely minimize a window (used by Scratchpad so stashed windows never become `SW_HIDE` ghosts).
pub fn minimize_window(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 || unsafe { IsHungAppWindow(hwnd) } != 0 {
        return false;
    }
    unsafe { ShowWindowAsync(hwnd, SW_MINIMIZE) != 0 }
}

/// Safely park an inactive-workspace window via `SW_SHOWMINNOACTIVE` (remains visible on the
/// Windows taskbar so crashes or force-kills can NEVER produce `SW_HIDE` ghost windows).
pub fn park_workspace_window(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 || unsafe { IsHungAppWindow(hwnd) } != 0 {
        return false;
    }
    if unsafe { IsIconic(hwnd) } != 0 {
        return true;
    }
    unsafe { ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE) != 0 }
}

/// Restore a parked workspace window cleanly without requiring undocumented COM uncloaking.
pub fn unpark_workspace_window(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 || unsafe { IsHungAppWindow(hwnd) } != 0 {
        return false;
    }
    if unsafe { IsIconic(hwnd) } != 0 {
        unsafe { ShowWindowAsync(hwnd, SW_RESTORE) != 0 }
    } else {
        unsafe { ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE) != 0 }
    }
}

/// Returns `true` if `hwnd_id` still refers to a live Win32 window.
#[must_use]
pub fn is_window_alive(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    !hwnd.is_null() && unsafe { IsWindow(hwnd) } != 0
}

/// Restore a minimized or visible scratchpad window onto `target` (floating above tiles) and focus it.
pub fn summon_scratchpad_window(hwnd_id: u32, target: Rect) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 || unsafe { IsHungAppWindow(hwnd) } != 0 {
        return false;
    }
    if unsafe { IsIconic(hwnd) } != 0 {
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
    }
    if let Some(outer) = get_window_rect(hwnd) {
        let visible = get_extended_frame_bounds(hwnd).unwrap_or(outer);
        let swp = inflate_for_insets(target, compute_insets(outer, visible));
        let _ = unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOP,
                swp.x,
                swp.y,
                swp.width.max(120),
                swp.height.max(90),
                SWP_NOACTIVATE,
            )
        };
    }
    focus_window(hwnd_id)
}

/// Focus `hwnd_id` without injecting synthetic Alt keystrokes (anti-cheat & menu-bar safe).
pub fn focus_window(hwnd_id: u32) -> bool {
    let hwnd = hwnd_from_u32(hwnd_id);
    if unsafe { IsWindow(hwnd) } == 0 {
        return false;
    }
    if unsafe { IsIconic(hwnd) } != 0 {
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
    }
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if SetForegroundWindow(hwnd) != 0 {
            return true;
        }
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg.is_null() {
            GetWindowThreadProcessId(fg, std::ptr::null_mut())
        } else {
            0
        };
        let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, TRUE) != 0;
        let _ = BringWindowToTop(hwnd);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let ok = SetForegroundWindow(hwnd) != 0;
        if attached {
            let _ = AttachThreadInput(cur_tid, fg_tid, FALSE);
        }
        ok
    }
}

#[must_use]
pub fn foreground_hwnd() -> Option<u32> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_null() {
        None
    } else {
        Some(u32_from_hwnd(fg))
    }
}

#[must_use]
pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt: POINT = unsafe { zeroed() };
    if unsafe { GetCursorPos(&mut pt) } != 0 {
        Some((pt.x, pt.y))
    } else {
        None
    }
}

pub fn warp_cursor(x: i32, y: i32) {
    if !any_mouse_button_down() {
        unsafe {
            let _ = SetCursorPos(x, y);
        }
    }
}

#[must_use]
pub fn left_mouse_down() -> bool {
    let swapped = unsafe { GetSystemMetrics(SM_SWAPBUTTON) } != 0;
    let vk = if swapped { VK_RBUTTON } else { VK_LBUTTON };
    unsafe { GetAsyncKeyState(vk as i32) < 0 }
}

#[must_use]
pub fn any_mouse_button_down() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON, VK_XBUTTON1, VK_XBUTTON2]
        .into_iter()
        .any(|vk| unsafe { GetAsyncKeyState(vk as i32) < 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwm_border_compensation_roundtrips_exact_visible_rect() {
        // Typical Win11 window at 150% DPI: 11px invisible border on L/R/B, 0px on top
        let outer = Rect::new(89, 100, 1022, 811);
        let visible = Rect::new(100, 100, 1000, 800);
        let insets = compute_insets(outer, visible);
        assert_eq!(insets, BorderInsets { left: 11, top: 0, right: 11, bottom: 11 });

        let target = Rect::new(0, 32, 1920, 2128);
        let swp = inflate_for_insets(target, insets);
        assert_eq!(swp, Rect::new(-11, 32, 1942, 2139));
        // Visible frame resulting from swp:
        let landed = Rect::new(
            swp.x + insets.left,
            swp.y + insets.top,
            swp.width - insets.left - insets.right,
            swp.height - insets.top - insets.bottom,
        );
        assert_eq!(landed, target);
    }
}
