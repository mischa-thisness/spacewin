//! Out-of-context WinEvent hook monitor (`SetWinEventHook`).
//!
//! Strictly filters `EVENT_OBJECT_*` to `OBJID_WINDOW && CHILDID_SELF` inside the callback so
//! noisy child-control/caret events never wake the auto-reframe engine.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CREATE, EVENT_OBJECT_DESTROY,
    EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE, EVENT_OBJECT_SHOW,
    EVENT_OBJECT_UNCLOAKED, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, OBJID_WINDOW,
    PostMessageW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
};

use crate::win32::apply::left_mouse_down;
use crate::win32::window::u32_from_hwnd;

pub const WM_WINEVENT_WAKE: u32 = WM_APP + 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WinEventKind {
    Foreground(u32),
    MoveSizeStart(u32),
    MoveSizeEnd(u32),
    MinimizeStart(u32),
    MinimizeEnd(u32),
    Show(u32),
    Hide(u32),
    Destroy(u32),
    LocationChange(u32),
    NameChange(u32),
    Cloaked(u32),
    Uncloaked(u32),
}

thread_local! {
    static EVENT_QUEUE: RefCell<Vec<WinEventKind>> = const { RefCell::new(Vec::new()) };
    static NOTIFY_HWND: Cell<isize> = const { Cell::new(0) };
    static WAKE_POSTED: Cell<bool> = const { Cell::new(false) };
    static DRAGGING_HINT: Cell<bool> = const { Cell::new(false) };
    static LOCATION_WATCH: RefCell<HashSet<u32>> = RefCell::new(HashSet::new());
}

pub fn set_dragging_hint(dragging: bool) {
    DRAGGING_HINT.with(|d| d.set(dragging));
}

/// Windows whose `LocationChange` is delivered even without a drag in progress, so the engine
/// sees keyboard snaps (Win+Arrow), app-initiated moves and maximise of the windows it manages.
pub fn set_location_watch(hwnds: HashSet<u32>) {
    LOCATION_WATCH.with(|w| *w.borrow_mut() = hwnds);
}

pub fn drain_win_events() -> Vec<WinEventKind> {
    WAKE_POSTED.with(|w| w.set(false));
    let raw = EVENT_QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()));
    if raw.len() <= 1 {
        return raw;
    }
    // Coalesce consecutive duplicate events to eliminate WinEvent burst churn.
    let mut out = Vec::with_capacity(raw.len());
    for ev in raw {
        if out.last() != Some(&ev) {
            out.push(ev);
        }
    }
    out
}

pub struct WinEventHooks {
    hooks: Vec<HWINEVENTHOOK>,
}

impl WinEventHooks {
    pub fn install(notify_hwnd: HWND) -> Result<Self, String> {
        NOTIFY_HWND.with(|h| h.set(notify_hwnd as isize));
        WAKE_POSTED.with(|w| w.set(false));
        let ranges: &[(u32, u32)] = &[
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
            (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE),
            (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
        ];

        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let mut hooks = Vec::with_capacity(ranges.len());
        for &(min_ev, max_ev) in ranges {
            let h = unsafe {
                SetWinEventHook(min_ev, max_ev, std::ptr::null_mut(), Some(win_event_proc), 0, 0, flags)
            };
            if h.is_null() {
                for existing in hooks {
                    unsafe {
                        let _ = UnhookWinEvent(existing);
                    }
                }
                return Err(format!("SetWinEventHook failed for range {min_ev:#x}..={max_ev:#x}"));
            }
            hooks.push(h);
        }
        Ok(Self { hooks })
    }
}

impl Drop for WinEventHooks {
    fn drop(&mut self) {
        for h in self.hooks.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.is_null() {
        return;
    }
    // Filter out every non-window child control / caret / menu item event immediately.
    if id_object != OBJID_WINDOW || id_child != CHILDID_SELF as i32 {
        return;
    }
    let id = u32_from_hwnd(hwnd);
    let kind = match event {
        EVENT_SYSTEM_FOREGROUND => WinEventKind::Foreground(id),
        EVENT_SYSTEM_MOVESIZESTART => WinEventKind::MoveSizeStart(id),
        EVENT_SYSTEM_MOVESIZEEND => WinEventKind::MoveSizeEnd(id),
        EVENT_SYSTEM_MINIMIZESTART => WinEventKind::MinimizeStart(id),
        EVENT_SYSTEM_MINIMIZEEND => WinEventKind::MinimizeEnd(id),
        EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW => WinEventKind::Show(id),
        EVENT_OBJECT_HIDE => WinEventKind::Hide(id),
        EVENT_OBJECT_DESTROY => WinEventKind::Destroy(id),
        EVENT_OBJECT_LOCATIONCHANGE => {
            // Drop background scroll/animation LocationChange floods unless user is dragging or
            // holding the mouse, or the window is one the engine manages.
            if !DRAGGING_HINT.with(Cell::get)
                && !left_mouse_down()
                && !LOCATION_WATCH.with(|w| w.borrow().contains(&id))
            {
                return;
            }
            WinEventKind::LocationChange(id)
        }
        EVENT_OBJECT_NAMECHANGE => {
            // Skip invisible helper window title churn so idle CPU stays at 0%.
            if unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd) } == 0 {
                return;
            }
            WinEventKind::NameChange(id)
        }
        EVENT_OBJECT_CLOAKED => WinEventKind::Cloaked(id),
        EVENT_OBJECT_UNCLOAKED => WinEventKind::Uncloaked(id),
        _ => return,
    };
    let urgent = matches!(
        kind,
        WinEventKind::MoveSizeStart(_)
            | WinEventKind::MoveSizeEnd(_)
            | WinEventKind::Show(_)
            | WinEventKind::Hide(_)
            | WinEventKind::Destroy(_)
            | WinEventKind::MinimizeStart(_)
            | WinEventKind::MinimizeEnd(_)
            | WinEventKind::Foreground(_)
            | WinEventKind::Cloaked(_)
            | WinEventKind::Uncloaked(_)
            | WinEventKind::LocationChange(_)
            | WinEventKind::NameChange(_)
    );
    EVENT_QUEUE.with(|q| {
        let mut queue = q.borrow_mut();
        // Bound memory if system floods events while thread is blocked.
        if queue.len() < 2048 {
            queue.push(kind);
        }
    });
    if urgent {
        WAKE_POSTED.with(|posted| {
            if !posted.replace(true) {
                let target = NOTIFY_HWND.with(Cell::get);
                if target != 0 {
                    unsafe {
                        let _ = PostMessageW(target as HWND, WM_WINEVENT_WAKE, 0, 0);
                    }
                }
            }
        });
    }
}
