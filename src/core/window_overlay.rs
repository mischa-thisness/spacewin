//! Pure Hold-`Alt+Shift` Window Action Overlay state machine (`[labs] window_overlay`).
//!
//! Adapted directly from Spaceman's MIT-licensed `window_overlay.rs`:
//! holding `Alt+Shift` alone for `HOLD_DELAY` (180 ms) displays quick-action cards centered over
//! every visible window (workspace pills, Float, Pin, Fullscreen, Swap, Next Monitor). Any hotkey,
//! non-modifier key press, extra modifier, or drag interrupts the hold so chords like `Alt+Shift+H`
//! or `Alt+Shift+2` never flash the overlay.

use std::time::{Duration, Instant};

use crate::core::{Direction, Rect};

pub const HOLD_DELAY: Duration = Duration::from_millis(180);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HoldModifiers {
    pub alt: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub win: bool,
}

impl HoldModifiers {
    pub const ALT_SHIFT: Self = Self {
        alt: true,
        shift: true,
        ctrl: false,
        win: false,
    };

    #[must_use]
    pub const fn contains(self, required: Self) -> bool {
        (!required.alt || self.alt)
            && (!required.shift || self.shift)
            && (!required.ctrl || self.ctrl)
            && (!required.win || self.win)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HoldChange {
    Show,
    Hide,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Armed(Instant),
    Shown,
    Spent,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayHold {
    phase: Phase,
}

impl OverlayHold {
    #[must_use]
    pub const fn new() -> Self {
        Self { phase: Phase::Idle }
    }

    #[must_use]
    pub const fn is_shown(self) -> bool {
        matches!(self.phase, Phase::Shown)
    }

    #[must_use]
    pub const fn is_armed(self) -> bool {
        matches!(self.phase, Phase::Armed(_))
    }

    #[must_use]
    pub const fn is_idle(self) -> bool {
        matches!(self.phase, Phase::Idle)
    }

    #[must_use]
    pub fn next_deadline(self) -> Option<Instant> {
        match self.phase {
            Phase::Armed(since) => Some(since + HOLD_DELAY),
            _ => None,
        }
    }

    pub fn sample(
        &mut self,
        now: Instant,
        enabled: bool,
        chord: HoldModifiers,
        held: HoldModifiers,
        mouse_down: bool,
    ) -> Option<HoldChange> {
        let was_shown = self.is_shown();
        self.phase = match self.phase {
            _ if !enabled || !held.contains(chord) => Phase::Idle,
            Phase::Idle if held == chord && !mouse_down => Phase::Armed(now),
            Phase::Idle => Phase::Spent,
            Phase::Armed(_) if held != chord || mouse_down => Phase::Spent,
            Phase::Armed(since) if now.duration_since(since) >= HOLD_DELAY => Phase::Shown,
            phase @ (Phase::Armed(_) | Phase::Shown | Phase::Spent) => phase,
        };
        change(was_shown, self.is_shown())
    }

    pub fn interrupt(&mut self) -> Option<HoldChange> {
        let was_shown = self.is_shown();
        self.phase = Phase::Spent;
        change(was_shown, false)
    }

    pub fn reset(&mut self) -> Option<HoldChange> {
        let was_shown = self.is_shown();
        self.phase = Phase::Idle;
        change(was_shown, false)
    }
}

const fn change(was_shown: bool, shown: bool) -> Option<HoldChange> {
    match (was_shown, shown) {
        (false, true) => Some(HoldChange::Show),
        (true, false) => Some(HoldChange::Hide),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverlayCardModel {
    pub hwnd: u32,
    pub exe: String,
    pub title: String,
    pub frame: Rect,
    pub dpi: u32,
    pub monitor_id: String,
    pub workspace: u8,
    pub workspaces: Vec<u8>,
    pub occupied_workspaces: Vec<u8>,
    pub floated: bool,
    pub pinned: bool,
    pub monocle: bool,
    pub focused: bool,
    pub can_swap_left: bool,
    pub can_swap_right: bool,
    pub monitor_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayAction {
    MoveWorkspace { hwnd: u32, workspace: u8 },
    ToggleFloat(u32),
    TogglePin(u32),
    ToggleFullscreen(u32),
    Swap(u32, Direction),
    MoveNextMonitor(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_alt_shift_shows_after_delay_and_interrupts_on_hotkey() {
        let t0 = Instant::now();
        let mut hold = OverlayHold::new();
        assert_eq!(
            hold.sample(t0, true, HoldModifiers::ALT_SHIFT, HoldModifiers::ALT_SHIFT, false),
            None
        );
        assert!(hold.is_armed());
        assert_eq!(
            hold.sample(
                t0 + Duration::from_millis(179),
                true,
                HoldModifiers::ALT_SHIFT,
                HoldModifiers::ALT_SHIFT,
                false
            ),
            None
        );
        assert_eq!(
            hold.sample(
                t0 + Duration::from_millis(180),
                true,
                HoldModifiers::ALT_SHIFT,
                HoldModifiers::ALT_SHIFT,
                false
            ),
            Some(HoldChange::Show)
        );
        assert!(hold.is_shown());

        // Clicking a card holds mouse button without hiding.
        assert_eq!(
            hold.sample(
                t0 + Duration::from_millis(250),
                true,
                HoldModifiers::ALT_SHIFT,
                HoldModifiers::ALT_SHIFT,
                true
            ),
            None
        );
        assert!(hold.is_shown());

        // Releasing Shift hides immediately.
        let alt_only = HoldModifiers {
            alt: true,
            ..Default::default()
        };
        assert_eq!(
            hold.sample(t0 + Duration::from_millis(300), true, HoldModifiers::ALT_SHIFT, alt_only, false),
            Some(HoldChange::Hide)
        );
        assert!(hold.is_idle());

        // Hotkey inside delay spends the hold.
        hold.sample(t0 + Duration::from_millis(400), true, HoldModifiers::ALT_SHIFT, HoldModifiers::ALT_SHIFT, false);
        assert_eq!(hold.interrupt(), None);
        assert_eq!(
            hold.sample(t0 + Duration::from_millis(700), true, HoldModifiers::ALT_SHIFT, HoldModifiers::ALT_SHIFT, false),
            None
        );
    }
}
