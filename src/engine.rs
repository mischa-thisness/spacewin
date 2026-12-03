//! SpaceWin auto-reframing engine: per-monitor Dwindle/Columns trees, learned min-size
//! arbitration, live drag-to-reorder/nest/edge-dock previews, and edge-seam resizing.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::agent_server::insert_agent_title;
use crate::config::{self, Config};
use crate::core::drag::{
    DragMonitorView, DragTileView, DropTarget, PointerBounds, preview_rect_for_target,
    resolve_drop_target,
};
use crate::core::navigation::{self, NavTile};
use crate::core::{
    Axis, Direction, LayoutMode, LayoutTree, MIN_TILE_EXTENT, Minimums, Rect, ResizeDirection,
    SlotId, Spacing,
};
use crate::session::{
    self, SESSION_VERSION, SavedHomeMonitor, SavedMonitor, SavedOriginalFrame, SavedSlot,
    SavedWindowSig, SessionState,
};
use crate::sw_log;
use crate::win32::apply::{
    ApplyOutcome, ApplyResult, apply_placements, cursor_pos, focus_window, foreground_hwnd,
    normal_placement_rect, restore_window_frame, restore_window_maximized, warp_cursor,
};
use crate::win32::displays::{DisplayInfo, display_at_point, enumerate_displays};
use crate::win32::events::{WinEventKind, set_dragging_hint, set_location_watch};
use crate::win32::hud::{HudGlyph, HudTone};
use crate::win32::preview::PreviewOverlay;
use crate::win32::window::{
    ProcessCache, WindowEligibility, WindowInfo, get_extended_frame_bounds, get_window_rect,
    hwnd_from_u32, inspect_single_window, is_any_fullscreen_active, is_foreign_top_level_window,
    is_own_process_hwnd, is_shell_hwnd, is_window_shown_uncloaked, is_window_zoomed,
    snapshot_windows_cached,
};

const RECONCILE_DEBOUNCE: Duration = Duration::from_millis(45);
const DISPLAY_SETTLE_DEBOUNCE: Duration = Duration::from_millis(450);
const WAKE_SETTLE_DEBOUNCE: Duration = Duration::from_millis(1400);
const DROP_CONFIRM_DEBOUNCE: Duration = Duration::from_millis(650);
const ASYNC_SETTLE_DELAY: Duration = Duration::from_millis(26);
const SESSION_SAVE_DEBOUNCE: Duration = Duration::from_secs(2);
const NEW_WINDOW_MINSIZE_GRACE: Duration = Duration::from_millis(500);
const SELF_APPLY_GRACE: Duration = Duration::from_millis(160);
const LIVE_RESIZE_INTERVAL: Duration = Duration::from_millis(28);
const MIN_TOLERANCE: i32 = 2;
/// Least time between two reconciles caused by one window moving on its own, so a window that
/// keeps nudging itself after every placement cannot drive a reconcile loop.
const EXTERNAL_MOVE_COOLDOWN: Duration = Duration::from_secs(2);

/// Earliest of the engine's one-shot debounce deadlines that `tick()` will actually service.
///
/// While paused, `tick()` returns before it services (and clears) the reconcile, settle and
/// display-settle deadlines, so arming a timer for them would make an already-past deadline
/// re-arm the 16 ms timer forever. They stay recorded and are serviced once the engine resumes;
/// only the session save, which `tick()` flushes even while paused, is honoured.
fn earliest_engine_deadline(
    paused: bool,
    reconcile_due: Option<Instant>,
    settle_due: Option<Instant>,
    display_settle_until: Option<Instant>,
    session_save_due: Option<Instant>,
) -> Option<Instant> {
    let engine_deadlines = if paused {
        [None, None, None]
    } else {
        [reconcile_due, settle_due, display_settle_until]
    };
    engine_deadlines
        .into_iter()
        .chain([session_save_due])
        .flatten()
        .min()
}

/// May a window that moved on its own trigger another reconcile now?
fn external_move_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.duration_since(t) >= EXTERNAL_MOVE_COOLDOWN)
}

/// True when the monitor set or any monitor's bounds, work area or DPI differs.
/// Ephemeral handles (`hmonitor`, `gdi_name`) are ignored.
fn display_geometry_changed(prev: &[DisplayInfo], next: &[DisplayInfo]) -> bool {
    prev.len() != next.len()
        || prev.iter().zip(next).any(|(a, b)| {
            a.id != b.id || a.bounds != b.bounds || a.work_area != b.work_area || a.dpi != b.dpi
        })
}

/// Monitors whose learned window minimums no longer hold: those that went away or whose DPI
/// changed (minimums are physical pixels at the monitor's scale).
fn monitors_with_stale_minimums(prev: &[DisplayInfo], next: &[DisplayInfo]) -> HashSet<String> {
    prev.iter()
        .filter(|old| {
            !next
                .iter()
                .any(|new| new.id == old.id && new.dpi == old.dpi)
        })
        .map(|old| old.id.clone())
        .collect()
}

/// Drop the slot mapping of every window `keep` rejects, keeping both maps in step.
///
/// `hwnd_to_slot` must hold only windows that are tiled right now: a floated, minimised,
/// UIPI-skipped or ignored-monitor window that kept its slot would be reported, counted and
/// dragged as a tile. Returns the untracked windows.
fn prune_slot_maps(
    hwnd_to_slot: &mut HashMap<u32, SlotId>,
    slot_to_hwnd: &mut HashMap<SlotId, u32>,
    keep: impl Fn(u32) -> bool,
) -> Vec<u32> {
    let dropped: Vec<u32> = hwnd_to_slot
        .keys()
        .copied()
        .filter(|&h| !keep(h))
        .collect();
    for h in &dropped {
        if let Some(slot) = hwnd_to_slot.remove(h) {
            slot_to_hwnd.remove(&slot);
        }
    }
    dropped
}

#[derive(Clone, Debug, Default)]
struct MonitorState {
    tree: LayoutTree,
    shown_tree: Option<LayoutTree>,
    monocle_hwnd: Option<u32>,
    last_focused_slot: Option<SlotId>,
    last_placements: HashMap<u32, Rect>,
    exact_next_apply: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GestureKind {
    Pending,
    Move,
    Resize,
}

#[derive(Clone, Debug)]
struct ActiveGesture {
    hwnd: u32,
    slot: SlotId,
    source_monitor_id: String,
    pre_drag_tree: LayoutTree,
    start_frame: Rect,
    kind: GestureKind,
    pointer_bounds: PointerBounds,
    last_target: Option<DropTarget>,
    last_live_resize: Option<Rect>,
    last_live_resize_at: Option<Instant>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiCommand {
    Toggle,
    Show(Option<u8>),
    Hide,
}

#[derive(Clone, Debug)]
pub struct HudNotice {
    pub title: String,
    pub subtitle: Option<String>,
    pub tone: HudTone,
    pub glyph: HudGlyph,
}

#[derive(Clone, Debug)]
pub struct FlyoutDisplayEntry {
    pub name: String,
    pub match_key: String,
    pub width: i32,
    pub height: i32,
    pub scale_pct: i32,
    pub layout: LayoutMode,
    pub tile_count: usize,
    pub monocle: bool,
    pub ignored: bool,
}

#[derive(Clone, Debug)]
pub struct FlyoutWindowEntry {
    pub hwnd: u32,
    pub exe: String,
    pub title: String,
    pub monitor_name: String,
    pub floated: bool,
    pub focused: bool,
}

#[derive(Clone, Debug)]
pub struct FlyoutSnapshot {
    pub version: &'static str,
    pub paused: bool,
    pub fullscreen_suppressed: bool,
    pub layout: LayoutMode,
    pub gaps_inner: i32,
    pub gaps_outer: i32,
    pub single_window_max_width: i32,
    pub auto_pause_fullscreen: bool,
    pub restore_on_quit: bool,
    pub focus_follows_mouse: bool,
    pub show_hud: bool,
    pub tiled_count: usize,
    pub manual_float_count: usize,
    pub user_rule_count: usize,
    pub user_rules: Vec<String>,
    pub hotkey_count: usize,
    pub hotkey_conflicts: usize,
    pub hotkey_warnings: Vec<String>,
    pub config_error: Option<String>,
    /// Summary of `Config::warnings` (unknown keys, out-of-range values) for the flyout banner.
    pub config_warning: Option<String>,
    pub displays: Vec<FlyoutDisplayEntry>,
    pub windows: Vec<FlyoutWindowEntry>,
    pub hotkeys: Vec<(String, String)>,
    pub status_notice: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CommandReply {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(skip)]
    pub request_quit: bool,
    #[serde(skip)]
    pub reload_hotkeys: bool,
    #[serde(skip)]
    pub ui_command: Option<UiCommand>,
    #[serde(skip)]
    pub hud: Option<HudNotice>,
}

impl CommandReply {
    fn ok(msg: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: msg.into(),
            data: None,
            request_quit: false,
            reload_hotkeys: false,
            ui_command: None,
            hud: None,
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: msg.into(),
            data: None,
            request_quit: false,
            reload_hotkeys: false,
            ui_command: None,
            hud: None,
        }
    }

    fn with_hud(
        mut self,
        title: impl Into<String>,
        subtitle: Option<String>,
        tone: HudTone,
        glyph: HudGlyph,
    ) -> Self {
        self.hud = Some(HudNotice {
            title: title.into(),
            subtitle,
            tone,
            glyph,
        });
        self
    }
}

pub struct Engine {
    pub config: Config,
    pub paused: bool,
    pub displays_asleep: bool,
    displays: Vec<DisplayInfo>,
    monitors: HashMap<String, MonitorState>,
    hwnd_to_slot: HashMap<u32, SlotId>,
    slot_to_hwnd: HashMap<SlotId, u32>,
    hwnd_to_monitor: HashMap<u32, String>,
    home_monitor: HashMap<u32, String>,
    routed_hwnds: HashSet<u32>,
    window_sigs: HashMap<u32, SavedWindowSig>,
    window_first_seen: HashMap<u32, Instant>,
    proc_cache: ProcessCache,
    next_slot_id: u64,
    manual_floats: HashSet<u32>,
    /// Tiles the user or the app maximised; left maximised (untiled) until restored.
    user_maximized: HashSet<u32>,
    external_move_at: HashMap<u32, Instant>,
    access_denied_hwnds: HashSet<u32>,
    original_frames: HashMap<u32, Rect>,
    /// Restored ("normal") rect of windows that were maximised before tiling.
    original_maximized: HashMap<u32, Rect>,
    minimum_sizes: HashMap<u32, (i32, i32)>,
    active_gesture: Option<ActiveGesture>,
    reconcile_due: Option<Instant>,
    settle_due: Option<Instant>,
    settle_retries: u8,
    display_settle_until: Option<Instant>,
    pending_topology_drop: Option<Vec<String>>,
    session_save_due: Option<Instant>,
    self_apply_until: Option<Instant>,
    last_focused_hwnd: Option<u32>,
    fullscreen_suppressed: bool,
    last_hover_hwnd: Option<u32>,
}

impl Engine {
    #[must_use]
    pub fn new(config: Config, start_paused: bool) -> Self {
        let displays = enumerate_displays();
        sw_log!(
            "SpaceWin engine initialized: {} display(s), layout={}, start_paused={}",
            displays.len(),
            config.settings.layout,
            start_paused
        );
        let mut engine = Self {
            config,
            paused: start_paused,
            displays_asleep: false,
            displays,
            monitors: HashMap::new(),
            hwnd_to_slot: HashMap::new(),
            slot_to_hwnd: HashMap::new(),
            hwnd_to_monitor: HashMap::new(),
            home_monitor: HashMap::new(),
            routed_hwnds: HashSet::new(),
            window_sigs: HashMap::new(),
            window_first_seen: HashMap::new(),
            proc_cache: ProcessCache::default(),
            next_slot_id: 1,
            manual_floats: HashSet::new(),
            user_maximized: HashSet::new(),
            external_move_at: HashMap::new(),
            access_denied_hwnds: HashSet::new(),
            original_frames: HashMap::new(),
            original_maximized: HashMap::new(),
            minimum_sizes: HashMap::new(),
            active_gesture: None,
            reconcile_due: if start_paused {
                None
            } else {
                Some(Instant::now())
            },
            settle_due: None,
            settle_retries: 0,
            display_settle_until: None,
            pending_topology_drop: None,
            session_save_due: None,
            self_apply_until: None,
            last_focused_hwnd: foreground_hwnd(),
            fullscreen_suppressed: false,
            last_hover_hwnd: None,
        };
        engine.hydrate_from_session();
        engine
    }

    fn hydrate_from_session(&mut self) {
        let path = config::session_path();
        let Some(saved) = session::load_session(&path) else {
            return;
        };
        let live = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let live_by_hwnd: HashMap<u32, &WindowInfo> = live.iter().map(|w| (w.hwnd, w)).collect();

        let mut restored_frames = 0usize;
        for entry in &saved.original_frames {
            if let Some(w) = live_by_hwnd.get(&entry.sig.hwnd)
                && entry.sig.matches_live(w.hwnd, &w.exe, w.launched_at)
            {
                self.original_frames.insert(w.hwnd, entry.rect);
                if let Some(normal) = entry.maximized_normal {
                    self.original_maximized.insert(w.hwnd, normal);
                }
                restored_frames += 1;
            }
        }
        for sig in &saved.manual_floats {
            if let Some(w) = live_by_hwnd.get(&sig.hwnd)
                && sig.matches_live(w.hwnd, &w.exe, w.launched_at)
            {
                self.manual_floats.insert(w.hwnd);
            }
        }
        for entry in &saved.home_monitors {
            if let Some(w) = live_by_hwnd.get(&entry.sig.hwnd)
                && entry.sig.matches_live(w.hwnd, &w.exe, w.launched_at)
            {
                self.home_monitor.insert(w.hwnd, entry.monitor_id.clone());
            }
        }

        let mut restored_trees = 0usize;
        // A live window belongs to at most one monitor tree, even if the file lists it twice.
        let mut claimed_hwnds: HashSet<u32> = HashSet::new();
        for (mon_id, saved_mon) in saved.monitors {
            let mut slot_remap: HashMap<SlotId, SlotId> = HashMap::new();
            for s in &saved_mon.slots {
                if let Some(w) = live_by_hwnd.get(&s.sig.hwnd)
                    && s.sig.matches_live(w.hwnd, &w.exe, w.launched_at)
                    && !slot_remap.contains_key(&SlotId(s.slot_id))
                    && claimed_hwnds.insert(w.hwnd)
                {
                    let new_slot = self.ensure_slot(w.hwnd, &mon_id);
                    slot_remap.insert(SlotId(s.slot_id), new_slot);
                }
            }
            if !slot_remap.is_empty() {
                // Prune saved leaves whose window is gone before renaming, so a stale saved
                // ID cannot collide with a newly assigned one and duplicate a tile. A tree
                // that fails validation is dropped; reconcile then tiles that monitor fresh.
                let tree = match saved_mon.tree.restore(&slot_remap) {
                    Ok(tree) => tree,
                    Err(err) => {
                        sw_log!("session.json: discarded saved layout for monitor {mon_id}: {err}");
                        continue;
                    }
                };
                let mon_state = self.monitors.entry(mon_id).or_default();
                mon_state.tree = tree;
                restored_trees += 1;
            }
        }

        if restored_frames > 0 || restored_trees > 0 {
            sw_log!(
                "hydrated session.json: {restored_trees} monitor tree(s), {restored_frames} saved original frame(s)"
            );
        }
    }

    fn mark_session_dirty(&mut self) {
        if self.session_save_due.is_none() {
            self.session_save_due = Some(Instant::now() + SESSION_SAVE_DEBOUNCE);
        }
    }

    /// Delete the saved session (window handles, executables, launch times) and cancel any
    /// pending save, used when frames were restored so nothing should be rehydrated.
    pub fn discard_session(&mut self) {
        self.session_save_due = None;
        session::clear_session();
    }

    pub fn flush_session(&mut self) {
        self.session_save_due = None;
        let mut monitors = HashMap::new();
        for (mon_id, mon) in &self.monitors {
            if mon.tree.is_empty() {
                continue;
            }
            let mut slots = Vec::new();
            for slot in mon.tree.slots() {
                if let Some(&hwnd) = self.slot_to_hwnd.get(&slot)
                    && let Some(sig) = self.window_sigs.get(&hwnd)
                {
                    slots.push(SavedSlot {
                        slot_id: slot.0,
                        sig: sig.clone(),
                    });
                }
            }
            if !slots.is_empty() {
                monitors.insert(
                    mon_id.clone(),
                    SavedMonitor {
                        tree: mon.tree.clone(),
                        slots,
                    },
                );
            }
        }
        let original_frames = self
            .original_frames
            .iter()
            .filter_map(|(&hwnd, &rect)| {
                self.window_sigs.get(&hwnd).map(|sig| SavedOriginalFrame {
                    sig: sig.clone(),
                    rect,
                    maximized_normal: self.original_maximized.get(&hwnd).copied(),
                })
            })
            .collect();
        let manual_floats = self
            .manual_floats
            .iter()
            .filter_map(|hwnd| self.window_sigs.get(hwnd).cloned())
            .collect();
        let home_monitors = self
            .home_monitor
            .iter()
            .filter_map(|(&hwnd, mon_id)| {
                self.window_sigs.get(&hwnd).map(|sig| SavedHomeMonitor {
                    sig: sig.clone(),
                    monitor_id: mon_id.clone(),
                })
            })
            .collect();
        let state = SessionState {
            version: SESSION_VERSION,
            monitors,
            original_frames,
            manual_floats,
            home_monitors,
        };
        if let Err(err) = session::save_session(&config::session_path(), &state) {
            sw_log!("session save warning: {err}");
        }
    }

    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.active_gesture.is_some()
    }

    #[must_use]
    pub fn tiled_count(&self) -> usize {
        self.hwnd_to_slot
            .keys()
            .filter(|&&h| self.tiled_slot(h).is_some())
            .count()
    }

    /// The window's slot if it is tiled right now: mapped, a leaf of its monitor's tree, and
    /// neither manually floated nor skipped for UIPI.
    fn tiled_slot(&self, hwnd: u32) -> Option<SlotId> {
        if self.manual_floats.contains(&hwnd) || self.access_denied_hwnds.contains(&hwnd) {
            return None;
        }
        let slot = *self.hwnd_to_slot.get(&hwnd)?;
        let mon = self.monitors.get(self.hwnd_to_monitor.get(&hwnd)?)?;
        mon.tree.contains(slot).then_some(slot)
    }

    /// Is `rect` exactly where SpaceWin last placed this tracked tile? A lone captionless tile
    /// on a zero-gap, auto-hide-taskbar monitor covers the monitor bounds only because of our
    /// own placement, and must not be mistaken for a borderless-fullscreen app.
    fn is_own_tile_placement(&self, hwnd: u32, rect: Rect) -> bool {
        self.hwnd_to_slot.contains_key(&hwnd)
            && !self.manual_floats.contains(&hwnd)
            && self
                .hwnd_to_monitor
                .get(&hwnd)
                .and_then(|id| self.monitors.get(id))
                .and_then(|m| m.last_placements.get(&hwnd))
                .is_some_and(|&placed| placed.approximately_equals(rect, MIN_TOLERANCE))
    }

    /// Stop treating a window as a tile (floated, minimised, skipped or on an ignored monitor).
    fn untrack_tiled(&mut self, hwnd: u32) {
        if let Some(slot) = self.hwnd_to_slot.remove(&hwnd) {
            self.slot_to_hwnd.remove(&slot);
        }
        self.forget_tile_placement(hwnd);
    }

    fn forget_tile_placement(&mut self, hwnd: u32) {
        if let Some(mon) = self
            .hwnd_to_monitor
            .get(&hwnd)
            .and_then(|id| self.monitors.get_mut(id))
        {
            mon.last_placements.remove(&hwnd);
            if mon.monocle_hwnd == Some(hwnd) {
                mon.monocle_hwnd = None;
            }
        }
    }

    /// Earliest future timer wakeup required by the engine (`None` = true 0% idle sleep!).
    #[must_use]
    pub fn next_timer_deadline(&self) -> Option<Instant> {
        if self.displays_asleep {
            return None;
        }
        if self.active_gesture.is_some() {
            return Some(Instant::now() + Duration::from_millis(16));
        }
        let mut earliest = earliest_engine_deadline(
            self.paused,
            self.reconcile_due,
            self.settle_due,
            self.display_settle_until,
            self.session_save_due,
        );
        if !self.paused && self.config.settings.focus_follows_mouse {
            let hover_tick = Instant::now() + Duration::from_millis(220);
            earliest = Some(match earliest {
                Some(prev) if prev <= hover_tick => prev,
                _ => hover_tick,
            });
        }
        earliest
    }

    /// Resolve active monitor's `(work_area, dpi, short_name)` for Action HUD placement.
    #[must_use]
    pub fn active_display_for_hud(&self) -> (Rect, u32, String) {
        let mon = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h))
            .and_then(|id| self.displays.iter().find(|d| &d.id == id))
            .or_else(|| {
                cursor_pos().and_then(|(x, y)| display_at_point(&self.displays, x, y))
            })
            .or_else(|| self.displays.first());
        match mon {
            Some(d) => (d.work_area, d.dpi, display_short_name(d).to_owned()),
            None => (Rect::new(0, 0, 1920, 1080), 96, "Display".to_owned()),
        }
    }

    pub fn on_display_topology_change(&mut self, preview: &mut PreviewOverlay) {
        if self.active_gesture.is_some() {
            self.active_gesture = None;
            set_dragging_hint(false);
            preview.hide();
        }
        // Keep wake hysteresis if a longer post-wake settle deadline is already armed.
        let target = Instant::now() + DISPLAY_SETTLE_DEBOUNCE;
        self.display_settle_until = Some(match self.display_settle_until {
            Some(existing) if existing > target => existing,
            _ => target,
        });
        self.reconcile_due = self.display_settle_until;
        self.pending_topology_drop = None;
        sw_log!("display topology change detected; debouncing before retile");
    }

    pub fn on_display_sleep_state(&mut self, asleep: bool, preview: &mut PreviewOverlay) {
        if self.displays_asleep == asleep {
            return;
        }
        self.displays_asleep = asleep;
        if asleep {
            self.active_gesture = None;
            set_dragging_hint(false);
            preview.hide();
            self.pending_topology_drop = None;
            sw_log!("displays asleep; pausing reconciliation until wake");
        } else {
            let wake_due = Instant::now() + WAKE_SETTLE_DEBOUNCE;
            self.display_settle_until = Some(wake_due);
            self.reconcile_due = Some(wake_due);
            self.pending_topology_drop = None;
            sw_log!("displays woke; holding 1400ms wake hysteresis before topology refresh");
        }
    }

    /// Process batched WinEvents from the Win32 message loop.
    pub fn handle_win_events(&mut self, events: Vec<WinEventKind>, preview: &mut PreviewOverlay) {
        if events.is_empty() {
            return;
        }
        let now = Instant::now();
        let in_self_apply = self.self_apply_until.is_some_and(|until| now < until);

        for ev in events {
            match ev {
                WinEventKind::Foreground(hwnd) => {
                    if !is_own_process_hwnd(hwnd) && !is_shell_hwnd(hwnd) {
                        self.last_focused_hwnd = Some(hwnd);
                    }
                    if let (Some(&slot), Some(mon_id)) =
                        (self.hwnd_to_slot.get(&hwnd), self.hwnd_to_monitor.get(&hwnd))
                        && let Some(mon) = self.monitors.get_mut(mon_id)
                    {
                        mon.last_focused_slot = Some(slot);
                    }
                    // Fast-path fullscreen transition check without enumerating all windows on every Alt+Tab.
                    if !self.paused && self.config.settings.auto_pause_fullscreen {
                        let fs = is_any_fullscreen_active(&self.displays, |h, r| {
                            self.is_own_tile_placement(h, r)
                        });
                        if fs && !self.fullscreen_suppressed {
                            sw_log!("fullscreen app/game active; suspending auto-reframe");
                            self.fullscreen_suppressed = true;
                        } else if !fs && self.fullscreen_suppressed {
                            sw_log!("fullscreen app exited; resuming auto-reframe");
                            self.fullscreen_suppressed = false;
                            self.schedule_reconcile(RECONCILE_DEBOUNCE);
                        }
                    }
                }
                WinEventKind::MoveSizeStart(hwnd) => {
                    if !self.paused {
                        self.begin_gesture(hwnd, preview);
                    }
                }
                WinEventKind::MoveSizeEnd(hwnd) => {
                    if self
                        .active_gesture
                        .as_ref()
                        .is_some_and(|g| g.hwnd == hwnd)
                    {
                        self.finish_gesture(hwnd, preview);
                    } else if !self.paused && !in_self_apply {
                        self.schedule_reconcile(RECONCILE_DEBOUNCE);
                    }
                }
                WinEventKind::LocationChange(hwnd) => {
                    if let Some(gesture) = self.active_gesture.as_mut()
                        && gesture.hwnd == hwnd
                    {
                        self.update_gesture_kind(hwnd);
                    } else if self.paused || in_self_apply || self.active_gesture.is_some() {
                        // Our own placements, or nothing to track.
                    } else if self.tiled_slot(hwnd).is_some()
                        && crate::win32::apply::left_mouse_down()
                        && !is_window_zoomed(hwnd)
                    {
                        // Fallback for custom-chrome (Electron/Chromium) drags that resize/move
                        // before or without firing MoveSizeStart.
                        self.begin_gesture(hwnd, preview);
                        self.update_gesture_kind(hwnd);
                    } else {
                        self.note_external_geometry_change(hwnd, now);
                    }
                }
                WinEventKind::Show(_)
                | WinEventKind::Hide(_)
                | WinEventKind::Destroy(_)
                | WinEventKind::MinimizeStart(_)
                | WinEventKind::MinimizeEnd(_)
                | WinEventKind::Cloaked(_)
                | WinEventKind::Uncloaked(_) => {
                    if let WinEventKind::Destroy(hwnd) = ev {
                        self.forget_closed_window(hwnd);
                    }
                    if !self.paused && self.active_gesture.is_none() {
                        self.schedule_reconcile(RECONCILE_DEBOUNCE);
                    }
                }
                WinEventKind::NameChange(hwnd) => {
                    // Late-titled apps (Discord, Electron, Steam) may transition into tileability.
                    if !self.paused
                        && self.active_gesture.is_none()
                        && !self.hwnd_to_slot.contains_key(&hwnd)
                    {
                        self.schedule_reconcile(Duration::from_millis(120));
                    }
                }
            }
        }
    }

    /// Event-driven tick: 16 ms while dragging, exact one-shot deadlines otherwise (0% idle CPU).
    pub fn tick(&mut self, preview: &mut PreviewOverlay) {
        if self.displays_asleep {
            preview.hide();
            return;
        }

        // 1. Live drag-preview update while user is actively moving a tiled window.
        if self.active_gesture.is_some() {
            if !crate::win32::apply::left_mouse_down()
                && !crate::win32::apply::any_mouse_button_down()
            {
                // Safety net: if MoveSizeEnd was ever dropped by an app, finish cleanly!
                if let Some(hwnd) = self.active_gesture.as_ref().map(|g| g.hwnd) {
                    self.finish_gesture(hwnd, preview);
                }
            } else {
                self.poll_drag_preview(preview);
            }
            return;
        }

        // Guarantee OLED VRR/MPO purity whenever not actively dragging.
        preview.hide();

        let now = Instant::now();

        // Flush debounced session.json persistence even while paused.
        if let Some(save_due) = self.session_save_due
            && now >= save_due
        {
            self.flush_session();
        }

        if self.paused {
            return;
        }

        // 2. Optional focus-follows-mouse (strictly disabled during drags & mouse button down).
        if self.config.settings.focus_follows_mouse
            && !crate::win32::apply::any_mouse_button_down()
            && let Some((cx, cy)) = cursor_pos()
        {
            self.maybe_focus_under_cursor(cx, cy);
        }

        // 3. Non-blocking cross-DPI / unmaximize second settle pass.
        if let Some(due) = self.settle_due
            && now >= due
        {
            self.settle_due = None;
            self.reconcile_all(true);
        }

        // 4. Debounced reconciliation & wake-hysteresis display topology settle.
        if let Some(due) = self.reconcile_due
            && now >= due
        {
            self.reconcile_due = None;
            if self.display_settle_until.is_some_and(|u| now >= u) {
                self.display_settle_until = None;
                if !self.refresh_display_topology_with_hysteresis() {
                    return;
                }
            }
            self.reconcile_all(false);
        }
    }

    /// Refresh display topology with two-sample drop confirmation (prevents DisplayPort sleep/wake
    /// link-training flaps from collapsing a 2-monitor layout onto 1 monitor) and automatic
    /// home-monitor restoration when a previously disconnected CCD display returns.
    fn refresh_display_topology_with_hysteresis(&mut self) -> bool {
        let prev_ids: HashSet<String> = self.displays.iter().map(|d| d.id.clone()).collect();
        let next = enumerate_displays();
        let next_ids: Vec<String> = next.iter().map(|d| d.id.clone()).collect();

        if next.len() < self.displays.len()
            && self.pending_topology_drop.as_ref() != Some(&next_ids)
        {
            self.pending_topology_drop = Some(next_ids);
            let confirm_at = Instant::now() + DROP_CONFIRM_DEBOUNCE;
            self.display_settle_until = Some(confirm_at);
            self.reconcile_due = Some(confirm_at);
            sw_log!(
                "display count dipped {} -> {}; confirming stability for 650ms before collapsing",
                self.displays.len(),
                next.len()
            );
            return false;
        }
        self.pending_topology_drop = None;

        // Detect returning CCD monitors so windows migrate back to their saved home monitor!
        let returning: Vec<DisplayInfo> = next
            .iter()
            .filter(|d| !prev_ids.contains(&d.id))
            .cloned()
            .collect();

        // Learned minimums are physical pixels at a monitor's DPI: forget them only for windows
        // on monitors whose DPI changed or that went away, so unrelated refreshes do not force
        // a relearning retile (windows briefly placed at sizes they refuse, then refit).
        let geometry_changed = display_geometry_changed(&self.displays, &next);
        let stale_monitors = monitors_with_stale_minimums(&self.displays, &next);
        if !stale_monitors.is_empty() {
            let hwnd_to_monitor = &self.hwnd_to_monitor;
            self.minimum_sizes.retain(|hwnd, _| {
                hwnd_to_monitor
                    .get(hwnd)
                    .is_some_and(|mon| !stale_monitors.contains(mon))
            });
        }
        self.displays = next;
        if geometry_changed {
            sw_log!(
                "refreshed display topology: {} display(s)",
                self.displays.len()
            );
        }

        for ret_disp in &returning {
            if self
                .config
                .ignores_monitor(&ret_disp.friendly_name, &ret_disp.id, ret_disp.is_builtin)
            {
                continue;
            }
            let home_hwnds: Vec<u32> = self
                .home_monitor
                .iter()
                .filter(|(hwnd, home_id)| {
                    *home_id == &ret_disp.id
                        && self
                            .hwnd_to_monitor
                            .get(hwnd)
                            .is_some_and(|cur| cur != &ret_disp.id)
                        && !self.manual_floats.contains(hwnd)
                })
                .map(|(&h, _)| h)
                .collect();
            if !home_hwnds.is_empty() {
                sw_log!(
                    "monitor {} returned; restoring {} window(s) to home monitor",
                    display_short_name(ret_disp),
                    home_hwnds.len()
                );
                let spacing = self
                    .config
                    .spacing_for_monitor(
                        &ret_disp.friendly_name,
                        &ret_disp.id,
                        ret_disp.is_builtin,
                    )
                    .scaled(ret_disp.scale());
                let target_rect = spacing.single(spacing.usable(ret_disp.work_area));
                for h in home_hwnds {
                    self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE);
                    let _ = apply_placements(&[(h, target_rect)], ret_disp.dpi, true, false);
                    self.hwnd_to_monitor.insert(h, ret_disp.id.clone());
                    // Its minimum was learned on another monitor, possibly at another DPI.
                    self.minimum_sizes.remove(&h);
                }
                self.schedule_async_settle();
            }
        }
        true
    }

    fn schedule_async_settle(&mut self) {
        if self.settle_retries >= 3 {
            return;
        }
        self.settle_retries += 1;
        let due = Instant::now() + ASYNC_SETTLE_DELAY;
        self.settle_due = Some(match self.settle_due {
            Some(prev) if prev < due => prev,
            _ => due,
        });
    }

    fn schedule_reconcile(&mut self, delay: Duration) {
        let target = Instant::now() + delay;
        self.reconcile_due = Some(match self.reconcile_due {
            Some(existing) if existing > target => existing,
            _ => target,
        });
    }

    fn forget_closed_window(&mut self, hwnd: u32) {
        self.manual_floats.remove(&hwnd);
        self.user_maximized.remove(&hwnd);
        self.external_move_at.remove(&hwnd);
        self.access_denied_hwnds.remove(&hwnd);
        self.original_frames.remove(&hwnd);
        self.original_maximized.remove(&hwnd);
        self.minimum_sizes.remove(&hwnd);
        self.home_monitor.remove(&hwnd);
        self.routed_hwnds.remove(&hwnd);
        self.window_sigs.remove(&hwnd);
        self.window_first_seen.remove(&hwnd);
        if let Some(slot) = self.hwnd_to_slot.remove(&hwnd) {
            self.slot_to_hwnd.remove(&slot);
        }
        if let Some(mon_id) = self.hwnd_to_monitor.remove(&hwnd)
            && let Some(mon) = self.monitors.get_mut(&mon_id)
        {
            if mon.monocle_hwnd == Some(hwnd) {
                mon.monocle_hwnd = None;
            }
            mon.last_placements.remove(&hwnd);
        }
        self.mark_session_dirty();
    }

    /// Core automatic reframing pass across every active, non-ignored monitor.
    pub fn reconcile_all(&mut self, force_exact: bool) {
        if self.paused || self.displays_asleep || self.active_gesture.is_some() {
            return;
        }

        if self.displays.is_empty() {
            self.displays = enumerate_displays();
        }

        if self.config.settings.auto_pause_fullscreen
            && is_any_fullscreen_active(&self.displays, |h, r| self.is_own_tile_placement(h, r))
        {
            if !self.fullscreen_suppressed {
                sw_log!("fullscreen app/game active; suspending auto-reframe");
                self.fullscreen_suppressed = true;
            }
            return;
        }
        if self.fullscreen_suppressed {
            sw_log!("fullscreen app exited; resuming auto-reframe");
            self.fullscreen_suppressed = false;
        }

        let windows = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let now = Instant::now();
        let live_set: HashSet<u32> = windows.iter().map(|w| w.hwnd).collect();

        // Update signatures and first-seen timestamps for smarter min-size grace & session persistence.
        for w in &windows {
            self.window_first_seen.entry(w.hwnd).or_insert(now);
            self.window_sigs.insert(
                w.hwnd,
                SavedWindowSig {
                    hwnd: w.hwnd,
                    exe: w.exe.clone(),
                    launched_at: w.launched_at,
                },
            );
        }

        // Prune closed/minimized/hidden windows from slot maps (keeping original_frames while open).
        let stale: Vec<u32> = self
            .hwnd_to_slot
            .keys()
            .copied()
            .filter(|h| !live_set.contains(h))
            .collect();
        for h in stale {
            self.minimum_sizes.remove(&h);
            if let Some(slot) = self.hwnd_to_slot.remove(&h) {
                self.slot_to_hwnd.remove(&slot);
            }
            self.hwnd_to_monitor.remove(&h);
        }

        // One-time app routing rules (`[[rules]] monitor = "..."`) on newly discovered windows.
        let mut routed_any = false;
        let active_displays_clone = self.displays.clone();
        for win in &windows {
            if win.eligibility != WindowEligibility::Tileable
                || self.manual_floats.contains(&win.hwnd)
                || self.routed_hwnds.contains(&win.hwnd)
            {
                continue;
            }
            if let Some(target_needle) = self.config.route_monitor_for(
                &win.exe,
                &win.class,
                &win.title,
                win.aumid.as_deref(),
            ) {
                self.routed_hwnds.insert(win.hwnd);
                if let Some(dest) = find_display_by_query(&active_displays_clone, target_needle)
                    && win.monitor_id.as_deref() != Some(dest.id.as_str())
                {
                    sw_log!(
                        "routing {} ({:#x}) -> {}",
                        win.exe,
                        win.hwnd,
                        display_short_name(dest)
                    );
                    let spacing = self
                        .config
                        .spacing_for_monitor(&dest.friendly_name, &dest.id, dest.is_builtin)
                        .scaled(dest.scale());
                    let target_rect = spacing.single(spacing.usable(dest.work_area));
                    self.self_apply_until = Some(now + SELF_APPLY_GRACE);
                    let res = apply_placements(&[(win.hwnd, target_rect)], dest.dpi, true, false);
                    self.record_access_denied(&res);
                    self.home_monitor.insert(win.hwnd, dest.id.clone());
                    self.hwnd_to_monitor.insert(win.hwnd, dest.id.clone());
                    routed_any = true;
                }
            }
        }
        if routed_any {
            self.schedule_async_settle();
            self.mark_session_dirty();
        }

        // Group currently tileable windows by active monitor ID.
        let active_mon_ids: HashSet<&str> =
            self.displays.iter().map(|d| d.id.as_str()).collect();
        let mut by_monitor: HashMap<String, Vec<&WindowInfo>> = HashMap::new();
        for d in &self.displays {
            if !self
                .config
                .ignores_monitor(&d.friendly_name, &d.id, d.is_builtin)
            {
                by_monitor.insert(d.id.clone(), Vec::new());
            }
        }

        let mut state_mutated = false;
        for win in &windows {
            // A tile that looks fullscreen only because of our own placement stays a tile.
            let own_fullscreen_tile = win.eligibility == WindowEligibility::Fullscreen
                && self.is_own_tile_placement(win.hwnd, win.visible_rect);
            if win.eligibility != WindowEligibility::Tileable && !own_fullscreen_tile {
                continue;
            }
            if self.user_maximized.contains(&win.hwnd) {
                if win.is_maximized {
                    continue;
                }
                self.user_maximized.remove(&win.hwnd);
            }
            if self.manual_floats.contains(&win.hwnd)
                || self.access_denied_hwnds.contains(&win.hwnd)
            {
                continue;
            }
            let Some(mon_id) = win.monitor_id.as_deref() else {
                continue;
            };
            if !active_mon_ids.contains(mon_id) {
                continue;
            }
            if let Some(bucket) = by_monitor.get_mut(mon_id) {
                if let std::collections::hash_map::Entry::Vacant(e) =
                    self.original_frames.entry(win.hwnd)
                {
                    e.insert(win.visible_rect);
                    // Tiling un-maximises it; keep what restore needs to maximise it again.
                    if win.is_maximized
                        && let Some(normal) = normal_placement_rect(win.hwnd)
                    {
                        self.original_maximized.insert(win.hwnd, normal);
                    }
                    state_mutated = true;
                }
                self.home_monitor
                    .entry(win.hwnd)
                    .or_insert_with(|| mon_id.to_owned());
                bucket.push(win);
            }
        }

        // Windows still open but no longer tileable here (floated, minimised, UIPI-skipped,
        // on an ignored or vanished monitor) leave the slot maps; sync_shown below drops their
        // leaves, so they get a fresh slot if they come back.
        let tiled_now: HashSet<u32> = by_monitor
            .values()
            .flat_map(|wins| wins.iter().map(|w| w.hwnd))
            .collect();
        let untiled = prune_slot_maps(&mut self.hwnd_to_slot, &mut self.slot_to_hwnd, |h| {
            tiled_now.contains(&h)
        });
        for &h in &untiled {
            self.forget_tile_placement(h);
        }
        if !untiled.is_empty() {
            state_mutated = true;
        }

        let mut any_pending_settle = false;

        // Update & apply each active monitor independently using per-monitor overrides.
        let displays = self.displays.clone();
        for display in &displays {
            let Some(wins) = by_monitor.get(&display.id) else {
                continue;
            };

            let mut slots_for_mon = Vec::with_capacity(wins.len());
            for w in wins {
                let slot = self.ensure_slot(w.hwnd, &display.id);
                slots_for_mon.push(slot);
            }

            let spacing = self
                .config
                .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
                .scaled(display.scale());
            let usable = spacing.usable(display.work_area);
            let canvas = spacing.canvas(usable);
            let fallback_axis = if usable.height > usable.width {
                Axis::Vertical
            } else {
                Axis::Horizontal
            };

            let mode = self.config.layout_for_monitor(
                &display.friendly_name,
                &display.id,
                display.is_builtin,
            );
            let mon_state = self.monitors.entry(display.id.clone()).or_default();

            if let Some(mh) = mon_state.monocle_hwnd
                && !wins.iter().any(|w| w.hwnd == mh)
            {
                mon_state.monocle_hwnd = None;
            }

            let anchor = mon_state
                .last_focused_slot
                .filter(|s| slots_for_mon.contains(s));
            let shown_clone = mon_state.shown_tree.clone();
            let tree_changed = mon_state.tree.sync_shown(
                fallback_axis,
                &slots_for_mon,
                anchor,
                mode,
                canvas,
                shown_clone.as_ref(),
            );
            if tree_changed {
                mon_state.shown_tree = None;
                state_mutated = true;
            }

            if self.apply_monitor(&display.id, display, spacing, usable, canvas, force_exact) {
                any_pending_settle = true;
            }
        }

        if any_pending_settle {
            self.schedule_async_settle();
        } else {
            self.settle_retries = 0;
        }
        if state_mutated {
            self.mark_session_dirty();
        }
        self.sync_location_watch();
    }

    /// Ask the WinEvent hook to report moves of the windows we manage, not only during drags.
    fn sync_location_watch(&self) {
        let watched = self
            .hwnd_to_slot
            .keys()
            .chain(self.user_maximized.iter())
            .copied()
            .collect();
        set_location_watch(watched);
    }

    /// A managed window moved or changed size without a drag: a keyboard snap (Win+Arrow),
    /// Win+Shift+Arrow, or the app itself. A maximised tile is left maximised (and untiled)
    /// until it is restored; any other move is reconciled so the layout and the tree agree.
    fn note_external_geometry_change(&mut self, hwnd: u32, now: Instant) {
        let zoomed = is_window_zoomed(hwnd);
        if self.user_maximized.contains(&hwnd) {
            if !zoomed {
                self.user_maximized.remove(&hwnd);
                self.schedule_reconcile(RECONCILE_DEBOUNCE);
            }
            return;
        }
        if self.tiled_slot(hwnd).is_none() {
            return;
        }
        if zoomed {
            sw_log!("tile {hwnd:#x} was maximised; leaving it maximised until it is restored");
            self.user_maximized.insert(hwnd);
            self.untrack_tiled(hwnd);
            self.sync_location_watch();
            self.schedule_reconcile(RECONCILE_DEBOUNCE);
            return;
        }
        let Some(placed) = self
            .hwnd_to_monitor
            .get(&hwnd)
            .and_then(|id| self.monitors.get(id))
            .and_then(|m| m.last_placements.get(&hwnd))
            .copied()
        else {
            return;
        };
        let h = hwnd_from_u32(hwnd);
        let Some(cur) = get_extended_frame_bounds(h).or_else(|| get_window_rect(h)) else {
            return;
        };
        if cur.approximately_equals(placed, MIN_TOLERANCE)
            || !external_move_due(self.external_move_at.get(&hwnd).copied(), now)
        {
            return;
        }
        self.external_move_at.insert(hwnd, now);
        self.schedule_reconcile(RECONCILE_DEBOUNCE);
    }

    fn ensure_slot(&mut self, hwnd: u32, monitor_id: &str) -> SlotId {
        if let Some(&slot) = self.hwnd_to_slot.get(&hwnd) {
            self.hwnd_to_monitor.insert(hwnd, monitor_id.to_owned());
            return slot;
        }
        let slot = SlotId(self.next_slot_id);
        self.next_slot_id += 1;
        self.hwnd_to_slot.insert(hwnd, slot);
        self.slot_to_hwnd.insert(slot, hwnd);
        self.hwnd_to_monitor.insert(hwnd, monitor_id.to_owned());
        slot
    }

    /// Apply layout on one monitor with Spaceman's bounded learned min-size refit loop.
    /// Returns `true` if any window requires a non-blocking 26 ms DPI/unmaximize settle pass.
    fn apply_monitor(
        &mut self,
        monitor_id: &str,
        display: &DisplayInfo,
        spacing: Spacing,
        usable: Rect,
        canvas: Rect,
        force_exact: bool,
    ) -> bool {
        let Some(mon_state) = self.monitors.get_mut(monitor_id) else {
            return false;
        };
        if mon_state.tree.is_empty() {
            mon_state.last_placements.clear();
            return false;
        }

        // Fullscreen / Monocle layout on this monitor: expand active window cleanly to `spacing.single(usable)`.
        if let Some(mh) = mon_state.monocle_hwnd {
            let target = spacing.single(usable);
            mon_state.last_placements.clear();
            mon_state.last_placements.insert(mh, target);
            self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE);
            let res = apply_placements(&[(mh, target)], display.dpi, force_exact, false);
            self.record_access_denied(&res);
            return res.iter().any(|r| r.outcome == ApplyOutcome::PendingSettle);
        }

        let tiles = mon_state.tree.slots().len();
        let max_rounds = 3.max(tiles + 1);
        let mut exact = force_exact || mon_state.exact_next_apply;
        mon_state.exact_next_apply = false;
        let mut needs_settle = false;

        for _round in 0..max_rounds {
            let slot_mins = self.slot_minimums_for_monitor(monitor_id, spacing);
            let (placements, used_fitted) = {
                let mon = self.monitors.get_mut(monitor_id).unwrap();
                let fitted = mon.tree.fitted(canvas, &slot_mins);
                let active_tree = fitted.as_ref().unwrap_or(&mon.tree);
                let cells = active_tree.placements(canvas);
                let placed = spacing.place(usable, cells);
                mon.shown_tree = fitted;
                (placed, mon.shown_tree.is_some())
            };

            let mut hwnd_placements = Vec::with_capacity(placements.len());
            if let Some(mon) = self.monitors.get_mut(monitor_id) {
                mon.last_placements.clear();
                for (slot, rect) in placements {
                    if let Some(&hwnd) = self.slot_to_hwnd.get(&slot) {
                        mon.last_placements.insert(hwnd, rect);
                        hwnd_placements.push((hwnd, rect));
                    }
                }
            }

            if hwnd_placements.is_empty() {
                return needs_settle;
            }

            self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE);
            let results = apply_placements(&hwnd_placements, display.dpi, exact, false);
            self.record_access_denied(&results);
            if results
                .iter()
                .any(|r| r.outcome == ApplyOutcome::PendingSettle)
            {
                needs_settle = true;
            }

            // Learn refused minimum sizes (mirroring Spaceman's `src/app/minimums.rs`), capped at
            // 70% of usable span and ignoring cold-start windows seen < 500 ms ago.
            let max_plausible_w = (usable.width * 7) / 10;
            let max_plausible_h = (usable.height * 7) / 10;
            let now = Instant::now();
            let mut learned_new = false;
            for r in &results {
                let ApplyOutcome::Constrained { actual } = r.outcome else {
                    continue;
                };
                if self
                    .window_first_seen
                    .get(&r.hwnd)
                    .is_some_and(|seen| now.duration_since(*seen) < NEW_WINDOW_MINSIZE_GRACE)
                {
                    continue;
                }
                let wider = actual.width > r.target.width + MIN_TOLERANCE
                    && actual.width <= max_plausible_w;
                let taller = actual.height > r.target.height + MIN_TOLERANCE
                    && actual.height <= max_plausible_h;
                if !wider && !taller {
                    continue;
                }
                let entry = self.minimum_sizes.entry(r.hwnd).or_insert((0, 0));
                if wider && actual.width > entry.0 {
                    entry.0 = actual.width;
                    learned_new = true;
                }
                if taller && actual.height > entry.1 {
                    entry.1 = actual.height;
                    learned_new = true;
                }
            }

            if !learned_new {
                let _ = used_fitted;
                break;
            }
            sw_log!(
                "learned minimum size refusal on monitor {}; refitting seams",
                display_short_name(display)
            );
            exact = true;
        }
        needs_settle
    }

    fn record_access_denied(&mut self, results: &[ApplyResult]) {
        for r in results {
            if r.outcome == ApplyOutcome::AccessDenied && self.access_denied_hwnds.insert(r.hwnd) {
                sw_log!(
                    "UIPI access denied on hwnd {:#x} (elevated window); auto-floating cleanly",
                    r.hwnd
                );
            }
        }
    }

    fn slot_minimums_for_monitor(
        &self,
        monitor_id: &str,
        spacing: Spacing,
    ) -> HashMap<SlotId, (i32, i32)> {
        let mut out = HashMap::new();
        let Some(mon) = self.monitors.get(monitor_id) else {
            return out;
        };
        for slot in mon.tree.slots() {
            if let Some(&hwnd) = self.slot_to_hwnd.get(&slot)
                && let Some(&(min_w, min_h)) = self.minimum_sizes.get(&hwnd)
            {
                // Convert visible frame minimums into canvas-cell minimums (including inner gap).
                let cell = spacing.untile(Rect::new(0, 0, min_w.max(1), min_h.max(1)));
                let w = if min_w > 0 { cell.width } else { 0 };
                let h = if min_h > 0 { cell.height } else { 0 };
                out.insert(slot, (w, h));
            }
        }
        out
    }

    // -----------------------------------------------------------------------
    // Pointer Drag-to-Reorder / Nest / Edge-Dock & Edge-Seam Resize
    // -----------------------------------------------------------------------

    fn begin_gesture(&mut self, hwnd: u32, preview: &mut PreviewOverlay) {
        preview.hide();
        // Only tiles take part in drag-to-reorder; a floating window moves freely.
        let (Some(slot), Some(mon_id)) = (self.tiled_slot(hwnd), self.hwnd_to_monitor.get(&hwnd))
        else {
            return;
        };
        let Some(mon) = self.monitors.get(mon_id) else {
            return;
        };
        if mon.monocle_hwnd.is_some() {
            return;
        }
        let h = hwnd_from_u32(hwnd);
        // Use the tile's known pre-drag layout frame first so fast edge drags always measure
        // the exact seam delta even if the OS already began resizing before our tick ran.
        let Some(start_frame) = mon
            .last_placements
            .get(&hwnd)
            .copied()
            .or_else(|| get_extended_frame_bounds(h).or_else(|| get_window_rect(h)))
        else {
            return;
        };
        let (cx, cy) = cursor_pos().unwrap_or_else(|| start_frame.center());
        set_dragging_hint(true);
        self.active_gesture = Some(ActiveGesture {
            hwnd,
            slot,
            source_monitor_id: mon_id.clone(),
            pre_drag_tree: mon.tree.clone(),
            start_frame,
            kind: GestureKind::Pending,
            pointer_bounds: PointerBounds::new(cx, cy),
            last_target: None,
            last_live_resize: None,
            last_live_resize_at: None,
        });
    }

    fn update_gesture_kind(&mut self, hwnd: u32) {
        let Some(g) = self.active_gesture.as_mut() else {
            return;
        };
        if g.hwnd != hwnd || g.kind != GestureKind::Pending {
            return;
        }
        let h = hwnd_from_u32(hwnd);
        let Some(cur) = get_extended_frame_bounds(h).or_else(|| get_window_rect(h)) else {
            return;
        };
        let dw = (cur.width - g.start_frame.width).abs();
        let dh = (cur.height - g.start_frame.height).abs();
        let dx = (cur.x - g.start_frame.x).abs();
        let dy = (cur.y - g.start_frame.y).abs();
        if dw > 2 || dh > 2 {
            g.kind = GestureKind::Resize;
        } else if dx > 6 || dy > 6 {
            g.kind = GestureKind::Move;
        }
    }

    fn poll_drag_preview(&mut self, preview: &mut PreviewOverlay) {
        let Some((cx, cy)) = cursor_pos() else {
            return;
        };
        let Some(g) = self.active_gesture.as_mut() else {
            preview.hide();
            return;
        };
        g.pointer_bounds.extend(cx, cy);

        // Classify pending gesture if LocationChange hasn't arrived yet.
        if g.kind == GestureKind::Pending {
            let h = hwnd_from_u32(g.hwnd);
            if let Some(cur) = get_extended_frame_bounds(h).or_else(|| get_window_rect(h)) {
                if (cur.width - g.start_frame.width).abs() > 2
                    || (cur.height - g.start_frame.height).abs() > 2
                {
                    g.kind = GestureKind::Resize;
                } else if (cur.x - g.start_frame.x).abs() > 6
                    || (cur.y - g.start_frame.y).abs() > 6
                {
                    g.kind = GestureKind::Move;
                }
            }
        }

        if g.kind == GestureKind::Resize {
            preview.hide();
            self.poll_live_sibling_resize();
            return;
        }
        if g.kind != GestureKind::Move {
            preview.hide();
            return;
        }

        let (dragged_slot, source_mon_id, pre_drag_tree, bounds) = (
            g.slot,
            g.source_monitor_id.clone(),
            g.pre_drag_tree.clone(),
            g.pointer_bounds,
        );

        let (mon_views, tile_views) = self.build_drag_views();
        let target = resolve_drop_target(
            dragged_slot,
            &source_mon_id,
            (cx, cy),
            bounds,
            &mon_views,
            &tile_views,
        );

        if let Some(g) = self.active_gesture.as_mut() {
            g.last_target = Some(target.clone());
        }

        let Some(src_display) = self.displays.iter().find(|d| d.id == source_mon_id) else {
            preview.hide();
            return;
        };
        let spacing = self
            .config
            .spacing_for_monitor(&src_display.friendly_name, &src_display.id, src_display.is_builtin)
            .scaled(src_display.scale());
        let usable = spacing.usable(src_display.work_area);

        if let Some(rect) = preview_rect_for_target(
            dragged_slot,
            &pre_drag_tree,
            usable,
            spacing,
            &target,
            &mon_views,
        ) {
            preview.show(
                rect,
                self.config.settings.preview_rgb(),
                self.config.settings.preview_opacity,
            );
        } else {
            preview.hide();
        }
    }

    /// Smoothly resize sibling tiles in real time (~35 Hz async) as the user drags a tile's
    /// border/corner, without ever touching the actively dragged window itself.
    fn poll_live_sibling_resize(&mut self) {
        let now = Instant::now();
        let (hwnd, slot, mon_id, pre_drag_tree, last_rect, last_at) = {
            let Some(g) = self.active_gesture.as_ref() else {
                return;
            };
            (
                g.hwnd,
                g.slot,
                g.source_monitor_id.clone(),
                g.pre_drag_tree.clone(),
                g.last_live_resize,
                g.last_live_resize_at,
            )
        };
        if last_at.is_some_and(|t| now.duration_since(t) < LIVE_RESIZE_INTERVAL) {
            return;
        }
        let h = hwnd_from_u32(hwnd);
        let Some(cur) = get_extended_frame_bounds(h).or_else(|| get_window_rect(h)) else {
            return;
        };
        if last_rect.is_some_and(|prev| prev.approximately_equals(cur, 3)) {
            return;
        }

        let Some(display) = self.displays.iter().find(|d| d.id == mon_id).cloned() else {
            return;
        };
        let spacing = self
            .config
            .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
            .scaled(display.scale());
        let usable = spacing.usable(display.work_area);
        let canvas = spacing.canvas(usable);

        // Relax known minimum for the dragged tile if the user is actively shrinking it.
        let mut slot_mins = self.slot_minimums_for_monitor(&display.id, spacing);
        if let Some(m) = slot_mins.get_mut(&slot) {
            let untiled = spacing.untile(cur);
            m.0 = m.0.min(untiled.width);
            m.1 = m.1.min(untiled.height);
        }
        let mins = Minimums {
            known: Some(&slot_mins),
            floor: (MIN_TILE_EXTENT as f32 * display.scale()).round() as i32,
        };

        let mut candidate = pre_drag_tree;
        if !candidate.resize_within(slot, spacing.untile(cur), canvas, mins) {
            return;
        }
        let cells = candidate.placements(canvas);
        let placed = spacing.place(usable, cells);

        let mut siblings = Vec::new();
        for (s, rect) in placed {
            if let Some(&sib_hwnd) = self.slot_to_hwnd.get(&s)
                && sib_hwnd != hwnd
            {
                siblings.push((sib_hwnd, rect));
            }
        }

        if let Some(g) = self.active_gesture.as_mut() {
            g.last_live_resize = Some(cur);
            g.last_live_resize_at = Some(now);
        }
        if !siblings.is_empty() {
            self.self_apply_until = Some(now + SELF_APPLY_GRACE);
            let _ = apply_placements(&siblings, display.dpi, false, true);
        }
    }

    fn finish_gesture(&mut self, hwnd: u32, preview: &mut PreviewOverlay) {
        preview.hide();
        set_dragging_hint(false);
        let Some(gesture) = self.active_gesture.take() else {
            return;
        };
        if gesture.hwnd != hwnd {
            return;
        }

        let h = hwnd_from_u32(hwnd);
        let final_frame = get_extended_frame_bounds(h).or_else(|| get_window_rect(h));

        // Finalize classification if still Pending.
        let kind = if gesture.kind == GestureKind::Pending {
            if let Some(cur) = final_frame {
                if (cur.width - gesture.start_frame.width).abs() > 2
                    || (cur.height - gesture.start_frame.height).abs() > 2
                {
                    GestureKind::Resize
                } else if (cur.x - gesture.start_frame.x).abs() > 6
                    || (cur.y - gesture.start_frame.y).abs() > 6
                {
                    GestureKind::Move
                } else {
                    GestureKind::Pending
                }
            } else {
                GestureKind::Pending
            }
        } else {
            gesture.kind
        };

        match kind {
            GestureKind::Resize => {
                if let (Some(actual), Some(display)) = (
                    final_frame,
                    self.displays
                        .iter()
                        .find(|d| d.id == gesture.source_monitor_id)
                        .cloned(),
                ) {
                    // The user just proved the dragged window can fit at `actual`: relax any
                    // stale learned minimum on it (and on siblings whose new target will be
                    // freshly verified synchronously on apply).
                    if let Some(entry) = self.minimum_sizes.get_mut(&gesture.hwnd) {
                        entry.0 = entry.0.min(actual.width);
                        entry.1 = entry.1.min(actual.height);
                        if entry.0 <= 0 && entry.1 <= 0 {
                            self.minimum_sizes.remove(&gesture.hwnd);
                        }
                    }

                    let spacing = self
                        .config
                        .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
                        .scaled(display.scale());
                    let usable = spacing.usable(display.work_area);
                    let canvas = spacing.canvas(usable);
                    let slot_mins = self.slot_minimums_for_monitor(&display.id, spacing);
                    let mins = Minimums {
                        known: Some(&slot_mins),
                        floor: (MIN_TILE_EXTENT as f32 * display.scale()).round() as i32,
                    };
                    let mut tree = gesture.pre_drag_tree;
                    let untiled = spacing.untile(actual);
                    let changed = tree.resize_within(gesture.slot, untiled, canvas, mins);
                    if let Some(mon) = self.monitors.get_mut(&display.id) {
                        if changed {
                            mon.tree = tree;
                        }
                        mon.shown_tree = None;
                        mon.exact_next_apply = true;
                    }
                    sw_log!(
                        "resize commit hwnd={:#x} actual={}x{}@{},{} changed={changed}",
                        gesture.hwnd,
                        actual.width,
                        actual.height,
                        actual.x,
                        actual.y
                    );
                    if self.apply_monitor(&display.id, &display, spacing, usable, canvas, true) {
                        self.schedule_async_settle();
                    }
                    if changed {
                        self.mark_session_dirty();
                    }
                }
            }
            GestureKind::Move => {
                let point = cursor_pos().unwrap_or_else(|| {
                    final_frame
                        .unwrap_or(gesture.start_frame)
                        .center()
                });
                let (mon_views, tile_views) = self.build_drag_views();
                let mut bounds = gesture.pointer_bounds;
                bounds.extend(point.0, point.1);
                let target = resolve_drop_target(
                    gesture.slot,
                    &gesture.source_monitor_id,
                    point,
                    bounds,
                    &mon_views,
                    &tile_views,
                );
                self.commit_drop(gesture, target);
            }
            GestureKind::Pending => {
                // Click without move/resize: leave layout alone.
            }
        }
    }

    fn commit_drop(&mut self, gesture: ActiveGesture, target: DropTarget) {
        match target {
            DropTarget::DisplayEdge(dir) => {
                let mut tree = gesture.pre_drag_tree;
                if tree.create_implicit_split(gesture.slot, dir)
                    && let Some(mon) = self.monitors.get_mut(&gesture.source_monitor_id)
                {
                    mon.tree = tree;
                    mon.shown_tree = None;
                    mon.exact_next_apply = true;
                }
                self.reconcile_all(true);
            }
            DropTarget::LocalTile {
                target: target_slot,
                direction,
            } => {
                let mut tree = gesture.pre_drag_tree;
                let changed = match direction {
                    Some(dir) => tree.move_relative(gesture.slot, target_slot, dir),
                    None => tree.swap(gesture.slot, target_slot),
                };
                if changed && let Some(mon) = self.monitors.get_mut(&gesture.source_monitor_id) {
                    mon.tree = tree;
                    mon.shown_tree = None;
                    mon.exact_next_apply = true;
                }
                self.reconcile_all(true);
            }
            DropTarget::OtherDisplay(dest_id) => {
                self.move_hwnd_to_monitor(gesture.hwnd, &dest_id);
            }
            DropTarget::None => {
                // Snap back to exact pre-drag slot.
                if let Some(mon) = self.monitors.get_mut(&gesture.source_monitor_id) {
                    mon.exact_next_apply = true;
                }
                self.reconcile_all(true);
            }
        }
    }

    fn move_hwnd_to_monitor(&mut self, hwnd: u32, dest_monitor_id: &str) {
        let Some(dest_display) = self
            .displays
            .iter()
            .find(|d| d.id == dest_monitor_id)
            .cloned()
        else {
            return;
        };
        let spacing = self
            .config
            .spacing_for_monitor(
                &dest_display.friendly_name,
                &dest_display.id,
                dest_display.is_builtin,
            )
            .scaled(dest_display.scale());
        let dest_usable = spacing.usable(dest_display.work_area);
        let target_rect = spacing.single(dest_usable);

        // Move window onto destination monitor first (non-blocking cross-DPI settle), then retile!
        self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE);
        let res = apply_placements(&[(hwnd, target_rect)], dest_display.dpi, true, false);
        self.record_access_denied(&res);
        self.hwnd_to_monitor.insert(hwnd, dest_display.id.clone());
        self.home_monitor.insert(hwnd, dest_display.id.clone());
        self.routed_hwnds.insert(hwnd);
        self.mark_session_dirty();
        self.reconcile_all(true);
        if res.iter().any(|r| r.outcome == ApplyOutcome::PendingSettle) {
            self.schedule_async_settle();
        }
    }

    fn build_drag_views(&self) -> (Vec<DragMonitorView>, Vec<DragTileView>) {
        let mut mon_views = Vec::new();
        let mut tile_views = Vec::new();
        for d in &self.displays {
            if self
                .config
                .ignores_monitor(&d.friendly_name, &d.id, d.is_builtin)
            {
                continue;
            }
            let spacing = self
                .config
                .spacing_for_monitor(&d.friendly_name, &d.id, d.is_builtin)
                .scaled(d.scale());
            let usable = spacing.usable(d.work_area);
            mon_views.push(DragMonitorView {
                id: d.id.clone(),
                bounds: d.bounds,
                work_area: d.work_area,
                usable,
                scale: d.scale(),
            });
            if let Some(mon) = self.monitors.get(&d.id) {
                for (&hwnd, &frame) in &mon.last_placements {
                    if let Some(&slot) = self.hwnd_to_slot.get(&hwnd) {
                        tile_views.push(DragTileView {
                            monitor_id: d.id.clone(),
                            slot,
                            frame,
                        });
                    }
                }
            }
        }
        (mon_views, tile_views)
    }

    fn build_nav_tiles(&self) -> Vec<NavTile> {
        let mut tiles = Vec::new();
        for d in &self.displays {
            if let Some(mon) = self.monitors.get(&d.id) {
                for (&hwnd, &frame) in &mon.last_placements {
                    if let Some(&slot) = self.hwnd_to_slot.get(&hwnd) {
                        tiles.push(NavTile {
                            monitor_id: d.id.clone(),
                            slot,
                            hwnd,
                            frame,
                            monitor_bounds: d.bounds,
                        });
                    }
                }
            }
        }
        tiles
    }

    fn maybe_focus_under_cursor(&mut self, cx: i32, cy: i32) {
        let tiles = self.build_nav_tiles();
        let hit = tiles
            .into_iter()
            .find(|t| t.frame.contains(cx, cy))
            .map(|t| t.hwnd);
        if let Some(hwnd) = hit
            && self.last_hover_hwnd != Some(hwnd)
        {
            self.last_hover_hwnd = Some(hwnd);
            if foreground_hwnd() != Some(hwnd) {
                let _ = focus_window(hwnd);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Unified Command Dispatcher (Hotkeys + Tray + Named Pipe CLI)
    // -----------------------------------------------------------------------

    pub fn execute_command(&mut self, raw: &str, preview: &mut PreviewOverlay) -> CommandReply {
        let parts: Vec<&str> = raw.split_whitespace().collect();
        let Some(&verb) = parts.first() else {
            return CommandReply::err("empty command");
        };

        match verb.to_ascii_lowercase().as_str() {
            "status" => self.cmd_status(),
            "windows" => CommandReply {
                ok: true,
                message: "windows".into(),
                data: Some(self.agent_windows_json(None, None, None, false)),
                request_quit: false,
                reload_hotkeys: false,
                ui_command: None,
                hud: None,
            },
            "displays" => CommandReply {
                ok: true,
                message: "displays".into(),
                data: Some(self.agent_displays_json()),
                request_quit: false,
                reload_hotkeys: false,
                ui_command: None,
                hud: None,
            },
            "tree" => CommandReply {
                ok: true,
                message: "layout tree".into(),
                data: Some(self.agent_layout_tree_json(None)),
                request_quit: false,
                reload_hotkeys: false,
                ui_command: None,
                hud: None,
            },
            "pause" => {
                self.paused = true;
                self.active_gesture = None;
                set_dragging_hint(false);
                preview.hide();
                sw_log!("paused via command");
                CommandReply::ok("paused").with_hud(
                    "SpaceWin Paused",
                    Some("Auto-reframing off".into()),
                    HudTone::Amber,
                    HudGlyph::Dot,
                )
            }
            "resume" => {
                self.paused = false;
                self.displays = enumerate_displays();
                self.reconcile_all(true);
                sw_log!("resumed via command");
                CommandReply::ok("resumed").with_hud(
                    "SpaceWin Active",
                    Some(format!("{} tiles", self.tiled_count())),
                    HudTone::Green,
                    if self.config.settings.layout == LayoutMode::Columns {
                        HudGlyph::Columns
                    } else {
                        HudGlyph::Dwindle
                    },
                )
            }
            "toggle-pause" => {
                if self.paused {
                    self.execute_command("resume", preview)
                } else {
                    self.execute_command("pause", preview)
                }
            }
            "retile" => {
                self.paused = false;
                self.displays = enumerate_displays();
                self.minimum_sizes.clear();
                self.reconcile_all(true);
                CommandReply::ok("retiled all monitors").with_hud(
                    "Retiled All Monitors",
                    Some(format!("{} tiles", self.tiled_count())),
                    HudTone::Sky,
                    if self.config.settings.layout == LayoutMode::Columns {
                        HudGlyph::Columns
                    } else {
                        HudGlyph::Dwindle
                    },
                )
            }
            "restore" => {
                let count = self.restore_original_frames();
                self.paused = true;
                preview.hide();
                CommandReply::ok(format!("restored {count} window(s) and paused")).with_hud(
                    "Restored Frames",
                    Some(format!("{count} window(s) · Paused")),
                    HudTone::Amber,
                    HudGlyph::Dot,
                )
            }
            "layout" => {
                let arg = parts.get(1).copied().unwrap_or("toggle");
                let next = if arg.eq_ignore_ascii_case("toggle") {
                    self.config.settings.layout.toggle()
                } else {
                    match LayoutMode::from_str(arg) {
                        Ok(m) => m,
                        Err(e) => return CommandReply::err(e),
                    }
                };
                let before = self.config.settings.clone();
                self.config.settings.layout = next;
                for mon in self.monitors.values_mut() {
                    mon.monocle_hwnd = None;
                    mon.shown_tree = None;
                }
                if !self.paused {
                    self.reconcile_all(true);
                }
                let saved = config::save_settings(&config::config_path(), &before, &self.config.settings);
                if let Err(err) = &saved {
                    sw_log!("failed to persist config.toml: {err}");
                }
                let message = match saved {
                    Ok(()) => format!("layout set to {}", next.as_str()),
                    Err(err) => format!("layout set to {} (not saved: {err})", next.as_str()),
                };
                CommandReply::ok(message).with_hud(
                    format!(
                        "Layout: {}",
                        if next == LayoutMode::Dwindle {
                            "Dwindle"
                        } else {
                            "Columns"
                        }
                    ),
                    None,
                    HudTone::Sky,
                    if next == LayoutMode::Columns {
                        HudGlyph::Columns
                    } else {
                        HudGlyph::Dwindle
                    },
                )
            }
            "promote" => self.cmd_promote(),
            "rotate" => self.cmd_rotate(),
            "focus-monitor" => {
                let prev = parts
                    .get(1)
                    .is_some_and(|s| s.eq_ignore_ascii_case("prev") || s.eq_ignore_ascii_case("previous"));
                self.cmd_focus_monitor(prev)
            }
            "flip-axis" => self.cmd_flip_axis(),
            "focus" => {
                let Some(dir_s) = parts.get(1) else {
                    return CommandReply::err("usage: focus <left|down|up|right>");
                };
                let dir = match Direction::from_str(dir_s) {
                    Ok(d) => d,
                    Err(e) => return CommandReply::err(e),
                };
                self.cmd_focus(dir)
            }
            "move" => {
                let Some(dir_s) = parts.get(1) else {
                    return CommandReply::err("usage: move <left|down|up|right>");
                };
                let dir = match Direction::from_str(dir_s) {
                    Ok(d) => d,
                    Err(e) => return CommandReply::err(e),
                };
                self.cmd_move(dir)
            }
            "resize" => {
                let Some(arg) = parts.get(1) else {
                    return CommandReply::err("usage: resize <grow|shrink|width <dips>|height <dips>>");
                };
                if arg.eq_ignore_ascii_case("width") || arg.eq_ignore_ascii_case("height") {
                    let axis = if arg.eq_ignore_ascii_case("width") {
                        Axis::Horizontal
                    } else {
                        Axis::Vertical
                    };
                    let Some(val_s) = parts.get(2) else {
                        return CommandReply::err("usage: resize width|height <dips>");
                    };
                    let Ok(dips) = val_s.parse::<i32>() else {
                        return CommandReply::err(format!("invalid pixel/DIP value {val_s:?}"));
                    };
                    return self.cmd_resize_to(axis, dips);
                }
                let dir = match ResizeDirection::from_str(arg) {
                    Ok(d) => d,
                    Err(e) => return CommandReply::err(e),
                };
                self.cmd_resize(dir)
            }
            "balance" => self.cmd_balance(),
            "float" => self.cmd_toggle_float(),
            "float-remember" => self.cmd_float_and_remember(),
            "fullscreen" => self.cmd_toggle_fullscreen(),
            "reload" => self.cmd_reload(),
            "ui" | "toggle-ui" => {
                let mut reply = CommandReply::ok("toggled SpaceWin panel");
                reply.ui_command = Some(UiCommand::Toggle);
                reply
            }
            "show-ui" => {
                let tab = parts.get(1).and_then(|s| match s.to_ascii_lowercase().as_str() {
                    "control" | "0" => Some(0),
                    "windows" | "1" => Some(1),
                    "keys" | "hotkeys" | "2" => Some(2),
                    _ => None,
                });
                let mut reply = CommandReply::ok("opened SpaceWin panel");
                reply.ui_command = Some(UiCommand::Show(tab));
                reply
            }
            "hide-ui" => {
                let mut reply = CommandReply::ok("hid SpaceWin panel");
                reply.ui_command = Some(UiCommand::Hide);
                reply
            }
            "quit" => {
                preview.hide();
                if self.config.settings.restore_on_quit {
                    let count = self.restore_original_frames();
                    sw_log!("restored {count} window(s) on quit");
                    self.discard_session();
                } else {
                    self.flush_session();
                }
                let mut reply = CommandReply::ok("quitting SpaceWin");
                reply.request_quit = true;
                reply
            }
            other => CommandReply::err(format!("unknown command {other:?}")),
        }
    }

    fn target_hwnd(&self) -> Option<u32> {
        if let Some(fg) = foreground_hwnd()
            && !is_own_process_hwnd(fg)
            && (self.hwnd_to_slot.contains_key(&fg) || !is_shell_hwnd(fg))
        {
            return Some(fg);
        }
        self.last_focused_hwnd
    }

    fn cmd_status(&self) -> CommandReply {
        let data = self.agent_status_json();
        CommandReply {
            ok: true,
            message: if self.paused { "paused" } else { "active" }.into(),
            data: Some(data),
            request_quit: false,
            reload_hotkeys: false,
            ui_command: None,
            hud: None,
        }
    }

    fn cmd_focus(&mut self, dir: Direction) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let tiles = self.build_nav_tiles();
        if let Some(hit) = navigation::target(&tiles, fg, dir) {
            let hwnd = hit.hwnd;
            let center = hit.frame.center();
            let _ = focus_window(hwnd);
            if self.config.settings.mouse_follows_focus {
                warp_cursor(center.0, center.1);
            }
            return CommandReply::ok(format!("focused {dir}"));
        }
        CommandReply::ok(format!("no tile {dir}"))
    }

    fn cmd_move(&mut self, dir: Direction) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let (Some(&slot), Some(mon_id)) = (
            self.tiled_slot(fg).as_ref(),
            self.hwnd_to_monitor.get(&fg).cloned(),
        ) else {
            return CommandReply::err("focused window is not tiled");
        };

        let tiles = self.build_nav_tiles();
        if let Some(hit) = navigation::target(&tiles, fg, dir) {
            if hit.monitor_id == mon_id {
                let target_slot = hit.slot;
                if let Some(mon) = self.monitors.get_mut(&mon_id) {
                    mon.monocle_hwnd = None;
                    mon.tree.swap(slot, target_slot);
                    mon.shown_tree = None;
                    mon.exact_next_apply = true;
                }
                self.reconcile_all(true);
                let _ = focus_window(fg);
                return CommandReply::ok(format!("swapped {dir}"));
            }
            let dest = hit.monitor_id.clone();
            self.move_hwnd_to_monitor(fg, &dest);
            let _ = focus_window(fg);
            return CommandReply::ok(format!("moved to adjacent monitor {dir}"));
        }

        // At edge of current monitor: check for an empty adjacent monitor in `dir`!
        let mon_rects: Vec<(String, Rect)> = self
            .displays
            .iter()
            .filter(|d| !self.config.ignores_monitor(&d.friendly_name, &d.id, d.is_builtin))
            .map(|d| (d.id.clone(), d.bounds))
            .collect();
        if let Some(dest_id) = navigation::adjacent_monitor(&mon_rects, &mon_id, dir) {
            let dest = dest_id.to_owned();
            self.move_hwnd_to_monitor(fg, &dest);
            let _ = focus_window(fg);
            return CommandReply::ok(format!("moved to empty monitor {dir}"));
        }

        // Perpendicular split inside current monitor (matches Spaceman's `create_implicit_split`).
        if let Some(mon) = self.monitors.get_mut(&mon_id)
            && mon.tree.slots().len() > 1
            && mon.tree.create_implicit_split(slot, dir)
        {
            mon.shown_tree = None;
            mon.exact_next_apply = true;
            self.reconcile_all(true);
            let _ = focus_window(fg);
            return CommandReply::ok(format!("docked tile to {dir} edge"));
        }

        CommandReply::ok(format!("already at {dir} boundary"))
    }

    /// Promote the focused tile into the primary (first/largest) slot of its monitor.
    fn cmd_promote(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let (Some(&slot), Some(mon_id)) = (
            self.tiled_slot(fg).as_ref(),
            self.hwnd_to_monitor.get(&fg).cloned(),
        ) else {
            return CommandReply::err("focused window is not tiled");
        };
        let primary = self
            .monitors
            .get(&mon_id)
            .and_then(|m| m.tree.slots().first().copied());
        let Some(primary_slot) = primary else {
            return CommandReply::err("monitor has no tiled windows");
        };
        if primary_slot == slot {
            return CommandReply::ok("already in primary slot").with_hud(
                "Primary Slot",
                Some("Already in main tile".into()),
                HudTone::Sky,
                HudGlyph::Dwindle,
            );
        }
        if let Some(mon) = self.monitors.get_mut(&mon_id) {
            mon.monocle_hwnd = None;
            mon.tree.swap(slot, primary_slot);
            mon.shown_tree = None;
            mon.exact_next_apply = true;
        }
        self.mark_session_dirty();
        self.reconcile_all(true);
        let _ = focus_window(fg);
        CommandReply::ok("promoted tile to primary slot").with_hud(
            "Promoted to Primary",
            None,
            HudTone::Sky,
            HudGlyph::Dwindle,
        )
    }

    /// Rotate all tiles one position forward on the active monitor.
    fn cmd_rotate(&mut self) -> CommandReply {
        let mon_id = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h).cloned())
            .or_else(|| {
                cursor_pos()
                    .and_then(|(x, y)| display_at_point(&self.displays, x, y))
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.displays.first().map(|d| d.id.clone()));
        let Some(mon_id) = mon_id else {
            return CommandReply::err("no active monitor");
        };
        let rotated = if let Some(mon) = self.monitors.get_mut(&mon_id) {
            mon.monocle_hwnd = None;
            let ok = mon.tree.rotate_slots();
            if ok {
                mon.shown_tree = None;
                mon.exact_next_apply = true;
            }
            ok
        } else {
            false
        };
        if !rotated {
            return CommandReply::ok("need at least 2 tiles to rotate");
        }
        self.mark_session_dirty();
        self.reconcile_all(true);
        CommandReply::ok("rotated tiles").with_hud(
            "Rotated Tiles",
            None,
            HudTone::Sky,
            HudGlyph::Dwindle,
        )
    }

    /// Jump keyboard focus to the next or previous active monitor's most-recent tile.
    fn cmd_focus_monitor(&mut self, previous: bool) -> CommandReply {
        let active: Vec<DisplayInfo> = self
            .displays
            .iter()
            .filter(|d| !self.config.ignores_monitor(&d.friendly_name, &d.id, d.is_builtin))
            .cloned()
            .collect();
        if active.len() < 2 {
            return CommandReply::ok("only one active display");
        }
        let cur_mon_id = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h).cloned())
            .or_else(|| {
                cursor_pos()
                    .and_then(|(x, y)| display_at_point(&active, x, y))
                    .map(|d| d.id.clone())
            });
        let cur_idx = cur_mon_id
            .as_deref()
            .and_then(|id| active.iter().position(|d| d.id == id))
            .unwrap_or(0);
        let next_idx = if previous {
            (cur_idx + active.len() - 1) % active.len()
        } else {
            (cur_idx + 1) % active.len()
        };
        let dest = &active[next_idx];
        let target_hwnd = self.monitors.get(&dest.id).and_then(|m| {
            m.last_focused_slot
                .and_then(|s| self.slot_to_hwnd.get(&s).copied())
                .or_else(|| {
                    m.tree
                        .slots()
                        .first()
                        .and_then(|s| self.slot_to_hwnd.get(s).copied())
                })
        });
        if let Some(h) = target_hwnd {
            let _ = focus_window(h);
            self.last_focused_hwnd = Some(h);
            if self.config.settings.mouse_follows_focus {
                let c = dest.work_area.center();
                warp_cursor(c.0, c.1);
            }
            let name = display_short_name(dest).to_owned();
            CommandReply::ok(format!("focused {name}")).with_hud(
                format!("Focus: {name}"),
                None,
                HudTone::Sky,
                HudGlyph::Dot,
            )
        } else {
            CommandReply::ok(format!("no tiled windows on {}", display_short_name(dest)))
        }
    }

    fn cmd_flip_axis(&mut self) -> CommandReply {
        let mon_id = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h).cloned())
            .or_else(|| {
                cursor_pos()
                    .and_then(|(x, y)| display_at_point(&self.displays, x, y))
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.displays.first().map(|d| d.id.clone()));
        let Some(mon_id) = mon_id else {
            return CommandReply::err("no active monitor");
        };
        if let Some(mon) = self.monitors.get_mut(&mon_id) {
            mon.monocle_hwnd = None;
            mon.tree.toggle_root_axis();
            mon.shown_tree = None;
            mon.exact_next_apply = true;
        }
        self.mark_session_dirty();
        self.reconcile_all(true);
        CommandReply::ok("flipped root split axis").with_hud(
            "Flipped Root Axis",
            None,
            HudTone::Sky,
            HudGlyph::Dwindle,
        )
    }

    fn cmd_resize(&mut self, dir: ResizeDirection) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let (Some(&slot), Some(mon_id)) = (
            self.tiled_slot(fg).as_ref(),
            self.hwnd_to_monitor.get(&fg).cloned(),
        ) else {
            return CommandReply::err("focused window is not tiled");
        };
        let Some(display) = self.displays.iter().find(|d| d.id == mon_id).cloned() else {
            return CommandReply::err("monitor unavailable");
        };
        let spacing = self
            .config
            .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
            .scaled(display.scale());
        let usable = spacing.usable(display.work_area);
        let canvas = spacing.canvas(usable);
        let step = ((self.config.settings.resize_step.max(10) as f32) * display.scale()).round() as i32;
        let slot_mins = self.slot_minimums_for_monitor(&mon_id, spacing);
        let mins = Minimums {
            known: Some(&slot_mins),
            floor: (MIN_TILE_EXTENT as f32 * display.scale()).round() as i32,
        };
        let changed = self
            .monitors
            .get_mut(&mon_id)
            .is_some_and(|m| m.tree.resize_by_within(slot, dir, step, canvas, mins));
        if changed {
            if let Some(mon) = self.monitors.get_mut(&mon_id) {
                mon.shown_tree = None;
                mon.exact_next_apply = true;
            }
            if self.apply_monitor(&mon_id, &display, spacing, usable, canvas, true) {
                self.schedule_async_settle();
            }
            self.mark_session_dirty();
            CommandReply::ok("resized tile")
        } else {
            CommandReply::ok("tile cannot resize further")
        }
    }

    fn cmd_resize_to(&mut self, axis: Axis, dips: i32) -> CommandReply {
        if !(50..=16_384).contains(&dips) {
            return CommandReply::err("resize target must be between 50 and 16384 DIPs");
        }
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let (Some(&slot), Some(mon_id)) = (
            self.tiled_slot(fg).as_ref(),
            self.hwnd_to_monitor.get(&fg).cloned(),
        ) else {
            return CommandReply::err("focused window is not tiled");
        };
        let Some(display) = self.displays.iter().find(|d| d.id == mon_id).cloned() else {
            return CommandReply::err("monitor unavailable");
        };
        let spacing = self
            .config
            .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
            .scaled(display.scale());
        let usable = spacing.usable(display.work_area);
        let canvas = spacing.canvas(usable);
        let px = ((dips as f32) * display.scale()).round() as i32;
        let slot_mins = self.slot_minimums_for_monitor(&mon_id, spacing);
        let mins = Minimums {
            known: Some(&slot_mins),
            floor: (MIN_TILE_EXTENT as f32 * display.scale()).round() as i32,
        };
        let changed = self
            .monitors
            .get_mut(&mon_id)
            .is_some_and(|m| m.tree.resize_to_within(slot, axis, px, canvas, mins));
        if changed {
            if let Some(mon) = self.monitors.get_mut(&mon_id) {
                mon.shown_tree = None;
                mon.exact_next_apply = true;
            }
            if self.apply_monitor(&mon_id, &display, spacing, usable, canvas, true) {
                self.schedule_async_settle();
            }
            self.mark_session_dirty();
            CommandReply::ok(format!("resized tile to {dips} DIPs"))
        } else {
            CommandReply::ok("tile size unchanged")
        }
    }

    fn cmd_balance(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let (Some(&slot), Some(mon_id)) = (
            self.tiled_slot(fg).as_ref(),
            self.hwnd_to_monitor.get(&fg).cloned(),
        ) else {
            return CommandReply::err("focused window is not tiled");
        };
        let Some(display) = self.displays.iter().find(|d| d.id == mon_id).cloned() else {
            return CommandReply::err("monitor unavailable");
        };
        let spacing = self
            .config
            .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
            .scaled(display.scale());
        let usable = spacing.usable(display.work_area);
        let canvas = spacing.canvas(usable);
        let slot_mins = self.slot_minimums_for_monitor(&mon_id, spacing);
        let mins = Minimums {
            known: Some(&slot_mins),
            floor: (MIN_TILE_EXTENT as f32 * display.scale()).round() as i32,
        };
        if let Some(mon) = self.monitors.get_mut(&mon_id)
            && mon.tree.balance_within(slot, canvas, mins)
        {
            mon.shown_tree = None;
            mon.exact_next_apply = true;
            if self.apply_monitor(&mon_id, &display, spacing, usable, canvas, true) {
                self.schedule_async_settle();
            }
            self.mark_session_dirty();
            return CommandReply::ok("balanced split").with_hud(
                "Balanced Split",
                None,
                HudTone::Sky,
                HudGlyph::Dwindle,
            );
        }
        CommandReply::ok("split already balanced")
    }

    fn cmd_toggle_float(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        self.toggle_float_hwnd(fg)
    }

    pub fn toggle_float_hwnd(&mut self, hwnd: u32) -> CommandReply {
        if self.manual_floats.remove(&hwnd) {
            self.mark_session_dirty();
            self.reconcile_all(true);
            CommandReply::ok("tiled window").with_hud(
                "Tiled Window",
                None,
                HudTone::Sky,
                HudGlyph::Dwindle,
            )
        } else {
            self.manual_floats.insert(hwnd);
            self.untrack_tiled(hwnd);
            if let Some(&orig) = self.original_frames.get(&hwnd) {
                let _ = self.restore_original_frame(hwnd, orig);
            }
            self.mark_session_dirty();
            self.reconcile_all(true);
            CommandReply::ok("floated window").with_hud(
                "Floated Window",
                None,
                HudTone::Amber,
                HudGlyph::Dot,
            )
        }
    }

    fn cmd_float_and_remember(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        self.float_and_remember_hwnd(fg)
    }

    pub fn float_and_remember_hwnd(&mut self, hwnd: u32) -> CommandReply {
        let Some(info) = inspect_single_window(hwnd, &self.config, &self.displays) else {
            return CommandReply::err("unable to inspect window");
        };
        if info.exe.is_empty() {
            return CommandReply::err("could not resolve executable name for window");
        }
        let path = config::config_path();
        let added = match config::append_float_rule(&path, &info.exe) {
            Ok(a) => a,
            Err(e) => return CommandReply::err(e),
        };
        if let Ok(reloaded) = config::load_config(&path) {
            self.config = reloaded;
        }
        self.manual_floats.insert(hwnd);
        self.untrack_tiled(hwnd);
        if let Some(&orig) = self.original_frames.get(&hwnd) {
            let _ = self.restore_original_frame(hwnd, orig);
        }
        self.mark_session_dirty();
        self.reconcile_all(true);
        sw_log!("float-remember: {} (added={added})", info.exe);
        CommandReply::ok(if added {
            format!("floated & saved rule for {}", info.exe)
        } else {
            format!("floated {} (rule already saved)", info.exe)
        })
        .with_hud(
            format!("Floated {}", info.exe),
            Some(if added {
                "Saved to config.toml".into()
            } else {
                "Rule already saved".into()
            }),
            HudTone::Amber,
            HudGlyph::Dot,
        )
    }

    fn cmd_toggle_fullscreen(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let Some(mon_id) = self.hwnd_to_monitor.get(&fg).cloned() else {
            return CommandReply::err("focused window is not tiled");
        };
        let enabled = if let Some(mon) = self.monitors.get_mut(&mon_id) {
            if mon.monocle_hwnd == Some(fg) {
                mon.monocle_hwnd = None;
                false
            } else {
                mon.monocle_hwnd = Some(fg);
                true
            }
        } else {
            return CommandReply::err("monitor not tracked");
        };
        self.reconcile_all(true);
        let _ = focus_window(fg);
        CommandReply::ok(if enabled {
            "fullscreen layout on"
        } else {
            "fullscreen layout off"
        })
        .with_hud(
            if enabled { "Monocle On" } else { "Monocle Off" },
            None,
            if enabled { HudTone::Violet } else { HudTone::Sky },
            HudGlyph::Dwindle,
        )
    }

    fn cmd_reload(&mut self) -> CommandReply {
        let path = config::config_path();
        match config::load_or_create_config(&path) {
            Ok(cfg) => {
                for warning in &cfg.warnings {
                    crate::sw_log!("config warning: {warning}");
                }
                self.config = cfg;
                self.displays = enumerate_displays();
                self.minimum_sizes.clear();
                self.routed_hwnds.clear();
                if !self.paused {
                    self.reconcile_all(true);
                }
                let mut r = CommandReply::ok(format!("reloaded {}", path.display())).with_hud(
                    "Config Reloaded",
                    None,
                    HudTone::Green,
                    HudGlyph::Dot,
                );
                r.reload_hotkeys = true;
                r
            }
            Err(e) => CommandReply::err(e).with_hud(
                "Config Error",
                Some("Kept previous config".into()),
                HudTone::Coral,
                HudGlyph::Dot,
            ),
        }
    }

    pub fn restore_original_frames(&mut self) -> usize {
        let displays: Vec<Rect> = self.displays.iter().map(|d| d.work_area).collect();
        let fallback = displays
            .first()
            .copied()
            .unwrap_or_else(|| Rect::new(0, 0, 1920, 1080));
        let mut restored = 0;
        // Maximising activates a window; give focus back to whatever had it.
        let focused = foreground_hwnd();
        let mut maximized_any = false;
        let snapshot: Vec<(u32, Rect)> = self.original_frames.iter().map(|(&h, &r)| (h, r)).collect();
        for (hwnd, orig) in snapshot {
            let safe = crate::core::geometry::onto_displays(orig, &displays, fallback);
            maximized_any |= self.original_maximized.contains_key(&hwnd);
            if matches!(
                self.restore_original_frame(hwnd, safe),
                ApplyOutcome::Applied | ApplyOutcome::Constrained { .. }
            ) {
                restored += 1;
            }
        }
        if maximized_any && let Some(fg) = focused {
            let _ = focus_window(fg);
        }
        restored
    }

    /// Put a window back as it was before tiling: maximised again if it was maximised (with its
    /// old restore size), otherwise at its saved visible rect.
    ///
    /// Maximising shows and activates the window, so a hidden window (an app closed to the
    /// tray keeps its frame entry) or a cloaked one (another virtual desktop) only gets its
    /// rect back instead of popping up or switching desktops.
    fn restore_original_frame(&self, hwnd: u32, rect: Rect) -> ApplyOutcome {
        match self.original_maximized.get(&hwnd) {
            Some(&normal) if is_window_shown_uncloaked(hwnd) => {
                restore_window_maximized(hwnd, normal)
            }
            _ => restore_window_frame(hwnd, rect),
        }
    }

    /// Build a live, self-contained UI snapshot for the SpaceWin tray flyout.
    #[must_use]
    pub fn flyout_snapshot(
        &mut self,
        hotkey_count: usize,
        hotkey_conflicts: usize,
        hotkey_warnings: Vec<String>,
        config_error: Option<String>,
        status_notice: Option<String>,
    ) -> FlyoutSnapshot {
        let mut displays_out = Vec::with_capacity(self.displays.len());
        let mut display_names: HashMap<String, String> = HashMap::new();
        for d in &self.displays {
            let short = display_short_name(d).to_owned();
            let match_key = if d.is_builtin {
                "Built-in".to_owned()
            } else {
                short.clone()
            };
            display_names.insert(d.id.clone(), short.clone());
            let mon = self.monitors.get(&d.id);
            let tile_count = mon.map_or(0, |m| m.tree.slots().len());
            let monocle = mon.is_some_and(|m| m.monocle_hwnd.is_some());
            let ignored = self
                .config
                .ignores_monitor(&d.friendly_name, &d.id, d.is_builtin);
            let layout = self
                .config
                .layout_for_monitor(&d.friendly_name, &d.id, d.is_builtin);
            displays_out.push(FlyoutDisplayEntry {
                name: short,
                match_key,
                width: d.bounds.width,
                height: d.bounds.height,
                scale_pct: (d.scale() * 100.0).round() as i32,
                layout,
                tile_count,
                monocle,
                ignored,
            });
        }

        let focused_target = self.target_hwnd();
        let live_windows = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let mut windows_out = Vec::new();
        for w in live_windows {
            let is_tiled = self.tiled_slot(w.hwnd).is_some();
            let is_manual_float = self.manual_floats.contains(&w.hwnd);
            if !is_tiled && !is_manual_float {
                continue;
            }
            let mon_name = w
                .monitor_id
                .as_deref()
                .and_then(|id| display_names.get(id).cloned())
                .unwrap_or_else(|| "Display".to_owned());
            windows_out.push(FlyoutWindowEntry {
                hwnd: w.hwnd,
                exe: w.exe,
                title: w.title,
                monitor_name: mon_name,
                floated: is_manual_float && !is_tiled,
                focused: focused_target == Some(w.hwnd),
            });
        }
        // Tiled windows first, grouped by monitor, then manually floated windows.
        windows_out.sort_by(|a, b| {
            a.floated
                .cmp(&b.floated)
                .then_with(|| a.monitor_name.cmp(&b.monitor_name))
                .then_with(|| a.exe.to_ascii_lowercase().cmp(&b.exe.to_ascii_lowercase()))
        });

        let hotkeys = build_hotkey_rows(&self.config);
        let user_rules = self
            .config
            .rules
            .iter()
            .map(config::WindowRule::display_summary)
            .collect();

        FlyoutSnapshot {
            version: env!("CARGO_PKG_VERSION"),
            paused: self.paused,
            fullscreen_suppressed: self.fullscreen_suppressed,
            layout: self.config.settings.layout,
            gaps_inner: self.config.settings.gaps.inner,
            gaps_outer: self.config.settings.gaps.outer,
            single_window_max_width: self.config.settings.single_window_max_width,
            auto_pause_fullscreen: self.config.settings.auto_pause_fullscreen,
            restore_on_quit: self.config.settings.restore_on_quit,
            focus_follows_mouse: self.config.settings.focus_follows_mouse,
            show_hud: self.config.settings.show_hud,
            tiled_count: self.tiled_count(),
            manual_float_count: self.manual_floats.len(),
            user_rule_count: self.config.rules.len(),
            user_rules,
            hotkey_count,
            hotkey_conflicts,
            hotkey_warnings,
            config_error,
            config_warning: match self.config.warnings.as_slice() {
                [] => None,
                [only] => Some(only.clone()),
                [first, rest @ ..] => Some(format!("{first} (+{} more)", rest.len())),
            },
            displays: displays_out,
            windows: windows_out,
            hotkeys,
            status_notice,
        }
    }

    pub fn toggle_show_hud(&mut self) -> String {
        let before = self.config.settings.clone();
        self.config.settings.show_hud = !self.config.settings.show_hud;
        let state = if self.config.settings.show_hud { "on" } else { "off" };
        self.persist_settings_notice(&before, format!("Action HUD: {state}"))
    }

    pub fn cycle_monitor_layout(&mut self, match_key: &str, current: LayoutMode) -> String {
        let next = current.toggle();
        let path = config::config_path();
        if let Err(err) = config::upsert_monitor_override(&path, match_key, Some(next), None) {
            return format!("Monitor save failed: {err}");
        }
        if let Ok(reloaded) = config::load_config(&path) {
            self.config = reloaded;
        }
        for mon in self.monitors.values_mut() {
            mon.monocle_hwnd = None;
            mon.shown_tree = None;
        }
        if !self.paused {
            self.reconcile_all(true);
        }
        format!("{match_key}: {}", next.as_str())
    }

    pub fn toggle_monitor_ignore(&mut self, match_key: &str, currently_ignored: bool) -> String {
        let next = !currently_ignored;
        let path = config::config_path();
        if let Err(err) = config::upsert_monitor_override(&path, match_key, None, Some(next)) {
            return format!("Monitor save failed: {err}");
        }
        if let Ok(reloaded) = config::load_config(&path) {
            self.config = reloaded;
        }
        if !self.paused {
            self.reconcile_all(true);
        }
        if next {
            format!("Ignored {match_key}")
        } else {
            format!("Tiling {match_key}")
        }
    }

    pub fn remove_user_rule(&mut self, index: usize) -> String {
        let path = config::config_path();
        match config::remove_rule_at(&path, index) {
            Ok(true) => {
                if let Ok(reloaded) = config::load_config(&path) {
                    self.config = reloaded;
                }
                if !self.paused {
                    self.reconcile_all(true);
                }
                "Removed rule".to_owned()
            }
            Ok(false) => "Rule not found".to_owned(),
            Err(err) => format!("Rule remove failed: {err}"),
        }
    }

    /// Save the `[settings]` keys changed since `before` (see `config::save_settings`).
    fn persist_settings_notice(&self, before: &config::SettingsConfig, ok_msg: String) -> String {
        let path = config::config_path();
        if let Err(err) = config::save_settings(&path, before, &self.config.settings) {
            sw_log!("failed to persist config.toml: {err}");
            return format!("{ok_msg} (save failed)");
        }
        ok_msg
    }

    pub fn set_layout_and_persist(&mut self, mode: LayoutMode) -> String {
        let before = self.config.settings.clone();
        self.config.settings.layout = mode;
        for mon in self.monitors.values_mut() {
            mon.monocle_hwnd = None;
            mon.shown_tree = None;
        }
        if !self.paused {
            self.reconcile_all(true);
        }
        self.persist_settings_notice(&before, format!("Layout: {}", mode.as_str()))
    }

    pub fn adjust_inner_gap(&mut self, delta: i32) -> String {
        let before = self.config.settings.clone();
        let next =
            (self.config.settings.gaps.inner + delta).clamp(0, crate::core::spacing::INNER_MAX);
        self.config.settings.gaps.inner = next;
        if !self.paused {
            self.reconcile_all(true);
        }
        self.persist_settings_notice(&before, format!("Inner gap: {next} px"))
    }

    pub fn adjust_outer_gap(&mut self, delta: i32) -> String {
        let before = self.config.settings.clone();
        let next =
            (self.config.settings.gaps.outer + delta).clamp(0, crate::core::spacing::EDGE_MAX);
        self.config.settings.gaps.outer = next;
        if !self.paused {
            self.reconcile_all(true);
        }
        self.persist_settings_notice(&before, format!("Outer gap: {next} px"))
    }

    pub fn set_single_window_max_width(&mut self, width: i32) -> String {
        let before = self.config.settings.clone();
        let next = width.clamp(0, 3840);
        self.config.settings.single_window_max_width = next;
        if !self.paused {
            self.reconcile_all(true);
        }
        let label = if next == 0 {
            "Lone window: Full width".to_owned()
        } else {
            format!("Lone window max: {next} DIP")
        };
        self.persist_settings_notice(&before, label)
    }

    pub fn toggle_auto_pause_fullscreen(&mut self) -> String {
        let before = self.config.settings.clone();
        self.config.settings.auto_pause_fullscreen = !self.config.settings.auto_pause_fullscreen;
        if !self.config.settings.auto_pause_fullscreen {
            self.fullscreen_suppressed = false;
        }
        let state = if self.config.settings.auto_pause_fullscreen {
            "on"
        } else {
            "off"
        };
        self.persist_settings_notice(&before, format!("Auto-pause games: {state}"))
    }

    pub fn toggle_restore_on_quit(&mut self) -> String {
        let before = self.config.settings.clone();
        self.config.settings.restore_on_quit = !self.config.settings.restore_on_quit;
        let state = if self.config.settings.restore_on_quit {
            "on"
        } else {
            "off"
        };
        self.persist_settings_notice(&before, format!("Restore on quit: {state}"))
    }

    pub fn toggle_focus_follows_mouse(&mut self) -> String {
        let before = self.config.settings.clone();
        self.config.settings.focus_follows_mouse = !self.config.settings.focus_follows_mouse;
        let state = if self.config.settings.focus_follows_mouse {
            "on"
        } else {
            "off"
        };
        self.persist_settings_notice(&before, format!("Focus follows mouse: {state}"))
    }

    pub fn focus_specific_hwnd(&mut self, hwnd: u32) -> String {
        if focus_window(hwnd) {
            self.last_focused_hwnd = Some(hwnd);
            "Focused window".to_owned()
        } else {
            "Could not focus window".to_owned()
        }
    }

    // -----------------------------------------------------------------------
    // AI-Native MCP / REST Engine Surface (10 Full Read & Write Tools)
    // -----------------------------------------------------------------------

    #[must_use]
    pub fn agent_status_json(&self) -> serde_json::Value {
        let monitors: Vec<serde_json::Value> = self
            .displays
            .iter()
            .map(|d| {
                let mon = self.monitors.get(&d.id);
                let tile_count = mon.map_or(0, |m| m.tree.slots().len());
                let monocle_hwnd = mon.and_then(|m| m.monocle_hwnd);
                let layout = self
                    .config
                    .layout_for_monitor(&d.friendly_name, &d.id, d.is_builtin);
                let ignored = self
                    .config
                    .ignores_monitor(&d.friendly_name, &d.id, d.is_builtin);
                let spacing =
                    self.config
                        .spacing_for_monitor(&d.friendly_name, &d.id, d.is_builtin);
                serde_json::json!({
                    "id": d.id,
                    "name": display_short_name(d),
                    "friendly_name": d.friendly_name,
                    "gdi_name": d.gdi_name,
                    "is_primary": d.is_primary,
                    "is_builtin": d.is_builtin,
                    "is_virtual": d.is_virtual,
                    "dpi": d.dpi,
                    "scale": d.scale(),
                    "bounds": d.bounds,
                    "work_area": d.work_area,
                    "layout": layout.as_str(),
                    "ignored": ignored,
                    "tile_count": tile_count,
                    "monocle_hwnd": monocle_hwnd,
                    "gaps": {
                        "inner": spacing.inner,
                        "top": spacing.top,
                        "bottom": spacing.bottom,
                        "left": spacing.left,
                        "right": spacing.right,
                    },
                    "single_window_max_width": spacing.single_window_max_width,
                    "single_window_max_height": spacing.single_window_max_height,
                })
            })
            .collect();

        serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "daemon_running": true,
            "paused": self.paused,
            "fullscreen_suppressed": self.fullscreen_suppressed,
            "displays_asleep": self.displays_asleep,
            "layout": self.config.settings.layout.as_str(),
            "displays": self.displays.len(),
            "tiled_windows": self.tiled_count(),
            "managed_windows": self.tiled_count() + self.manual_floats.len(),
            "manual_floats": self.manual_floats.len(),
            "learned_minimums": self.minimum_sizes.len(),
            "uipi_skipped": self.access_denied_hwnds.len(),
            "proc_cache_entries": self.proc_cache.len(),
            "show_hud": self.config.settings.show_hud,
            "auto_pause_fullscreen": self.config.settings.auto_pause_fullscreen,
            "restore_on_quit": self.config.settings.restore_on_quit,
            "focus_follows_mouse": self.config.settings.focus_follows_mouse,
            "mouse_follows_focus": self.config.settings.mouse_follows_focus,
            "single_window_max_width": self.config.settings.single_window_max_width,
            "single_window_max_height": self.config.settings.single_window_max_height,
            "gaps": self.config.settings.gaps,
            "monitor_overrides": self.config.monitors.len(),
            "user_rules": self.config.rules.len(),
            "monitors": monitors,
            "agent_guardrails": {
                "mcp_enabled": self.config.settings.agent_mcp_enabled,
                "port": self.config.settings.effective_mcp_port(),
                "bind_host": self.config.settings.effective_bind_host(),
                "token_required": true,
                "remote_token_configured": !self.config.settings.effective_remote_token().is_empty(),
                "origin_csrf_protected": true,
                "titles_exposed": self.config.settings.agent_expose_titles,
            },
            "config_path": config::display_path(&config::config_path()),
            "config_warnings": self.config.warnings,
            "session_path": config::display_path(&config::session_path()),
            "pipe_name": crate::win32::ipc::pipe_name().ok(),
        })
    }

    pub fn agent_windows_json(
        &mut self,
        monitor_filter: Option<&str>,
        exe_filter: Option<&str>,
        state_filter: Option<&str>,
        include_filtered: bool,
    ) -> serde_json::Value {
        let display_names: HashMap<String, String> = self
            .displays
            .iter()
            .map(|d| (d.id.clone(), display_short_name(d).to_owned()))
            .collect();
        let focused_hwnd = self.target_hwnd();
        let live = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);

        let mon_q = monitor_filter.map(|s| s.trim().to_ascii_lowercase());
        let exe_q = exe_filter.map(|s| s.trim().to_ascii_lowercase());
        let state_q = state_filter
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "all".to_owned());

        let expose_titles = self.config.settings.agent_expose_titles;
        let mut items = Vec::new();
        for w in &live {
            let slot_id = self.tiled_slot(w.hwnd).map(|s| s.0);
            let tiled = slot_id.is_some();
            let manual_float = self.manual_floats.contains(&w.hwnd);
            let uipi_skipped = self.access_denied_hwnds.contains(&w.hwnd);
            let mon_id = w
                .monitor_id
                .as_deref()
                .or_else(|| self.hwnd_to_monitor.get(&w.hwnd).map(String::as_str));
            let mon_name = mon_id
                .and_then(|id| display_names.get(id))
                .cloned()
                .unwrap_or_else(|| "Unknown".to_owned());
            let monocle = mon_id
                .and_then(|id| self.monitors.get(id))
                .is_some_and(|m| m.monocle_hwnd == Some(w.hwnd));

            let state_label = if tiled {
                "tiled"
            } else if manual_float || w.eligibility == WindowEligibility::RuleFloat {
                "floating"
            } else if w.eligibility == WindowEligibility::RuleIgnore {
                "ignored"
            } else if w.eligibility == WindowEligibility::Fullscreen {
                "fullscreen"
            } else {
                "unmanaged"
            };

            if !include_filtered
                && !tiled
                && !manual_float
                && matches!(
                    w.eligibility,
                    WindowEligibility::StyleFiltered { .. } | WindowEligibility::RuleIgnore
                )
            {
                continue;
            }
            if state_q != "all" && state_q != state_label {
                continue;
            }
            if let Some(mq) = mon_q.as_deref()
                && !mq.is_empty()
                && !mon_name.to_ascii_lowercase().contains(mq)
                && !mon_id.is_some_and(|id| id.to_ascii_lowercase().contains(mq))
            {
                continue;
            }
            if let Some(eq) = exe_q.as_deref()
                && !eq.is_empty()
                && !w.exe.to_ascii_lowercase().contains(eq)
                && !config::contains_ignore_case(&w.title, eq)
            {
                continue;
            }

            let rule_match =
                self.config
                    .rule_for(&w.exe, &w.class, &w.title, w.aumid.as_deref());
            let mut item = serde_json::json!({
                "hwnd": w.hwnd,
                "hwnd_hex": format!("{:#010x}", w.hwnd),
                "exe": w.exe,
                "class": w.class,
                "aumid": w.aumid,
                "monitor_id": mon_id,
                "monitor_name": mon_name,
                "rect": w.visible_rect,
                "outer_rect": w.outer_rect,
                "slot_id": slot_id,
                "state": state_label,
                "tiled": tiled,
                "floating": !tiled && (manual_float || w.eligibility == WindowEligibility::RuleFloat),
                "manual_float": manual_float,
                "monocle": monocle,
                "uipi_skipped": uipi_skipped,
                "focused": focused_hwnd == Some(w.hwnd),
                "is_minimized": w.is_minimized,
                "is_maximized": w.is_maximized,
                "is_topmost": w.is_topmost,
                "is_resizable": w.is_resizable,
                "eligibility": w.eligibility,
                "matched_rule": rule_match,
            });
            insert_agent_title(&mut item, &w.title, expose_titles);
            items.push(item);
        }

        serde_json::json!({
            "ok": true,
            "count": items.len(),
            "focused_hwnd": focused_hwnd,
            "windows": items,
        })
    }

    pub fn agent_layout_tree_json(&mut self, monitor_filter: Option<&str>) -> serde_json::Value {
        let live = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let by_hwnd: HashMap<u32, &WindowInfo> = live.iter().map(|w| (w.hwnd, w)).collect();
        let focused_hwnd = self.target_hwnd();
        let expose_titles = self.config.settings.agent_expose_titles;
        let mon_q = monitor_filter.map(|s| s.trim().to_ascii_lowercase());

        let mut trees = Vec::new();
        for d in &self.displays {
            let short = display_short_name(d).to_owned();
            if let Some(mq) = mon_q.as_deref()
                && !mq.is_empty()
                && !short.to_ascii_lowercase().contains(mq)
                && !d.friendly_name.to_ascii_lowercase().contains(mq)
                && !d.id.to_ascii_lowercase().contains(mq)
                && !d.gdi_name.to_ascii_lowercase().contains(mq)
            {
                continue;
            }
            let layout_mode = self
                .config
                .layout_for_monitor(&d.friendly_name, &d.id, d.is_builtin);
            let ignored = self
                .config
                .ignores_monitor(&d.friendly_name, &d.id, d.is_builtin);
            let spacing = self
                .config
                .spacing_for_monitor(&d.friendly_name, &d.id, d.is_builtin)
                .scaled(d.scale());
            let usable = spacing.usable(d.work_area);
            let canvas = spacing.canvas(usable);

            let resolver = |slot: SlotId| -> serde_json::Value {
                if let Some(&hwnd) = self.slot_to_hwnd.get(&slot) {
                    if let Some(w) = by_hwnd.get(&hwnd) {
                        let mut leaf = serde_json::json!({
                            "hwnd": hwnd,
                            "hwnd_hex": format!("{:#010x}", hwnd),
                            "exe": w.exe,
                            "focused": focused_hwnd == Some(hwnd),
                            "rect": w.visible_rect,
                        });
                        insert_agent_title(&mut leaf, &w.title, expose_titles);
                        leaf
                    } else {
                        serde_json::json!({
                            "hwnd": hwnd,
                            "hwnd_hex": format!("{:#010x}", hwnd),
                            "focused": focused_hwnd == Some(hwnd),
                        })
                    }
                } else {
                    serde_json::Value::Null
                }
            };

            let (tree_json, shown_json, monocle_hwnd, tile_count) =
                if let Some(mon) = self.monitors.get(&d.id) {
                    let main_tree = mon.tree.describe_json(canvas, &resolver);
                    let shown = mon
                        .shown_tree
                        .as_ref()
                        .map(|st| st.describe_json(canvas, &resolver));
                    (
                        main_tree,
                        shown,
                        mon.monocle_hwnd,
                        mon.tree.slots().len(),
                    )
                } else {
                    (serde_json::Value::Null, None, None, 0)
                };

            trees.push(serde_json::json!({
                "monitor_id": d.id,
                "monitor_name": short,
                "gdi_name": d.gdi_name,
                "is_primary": d.is_primary,
                "is_builtin": d.is_builtin,
                "dpi": d.dpi,
                "scale": d.scale(),
                "layout_mode": layout_mode.as_str(),
                "ignored": ignored,
                "tile_count": tile_count,
                "monocle_hwnd": monocle_hwnd,
                "work_area": d.work_area,
                "usable": usable,
                "canvas": canvas,
                "tree": tree_json,
                "shown_tree": shown_json,
            }));
        }

        serde_json::json!({
            "ok": true,
            "default_layout": self.config.settings.layout.as_str(),
            "paused": self.paused,
            "monitors": trees,
        })
    }

    pub fn agent_displays_json(&mut self) -> serde_json::Value {
        let tree_data = self.agent_layout_tree_json(None);
        serde_json::json!({
            "ok": true,
            "count": self.displays.len(),
            "displays": self.displays,
            "monitor_overrides": self.config.monitors,
            "layout_trees": tree_data["monitors"],
        })
    }

    /// Resolve an agent's window target for a read-only diagnostic (any window may be named).
    fn resolve_agent_target_hwnd(&mut self, args: &serde_json::Value) -> Option<u32> {
        self.resolve_agent_target(args, false).ok()
    }

    /// Resolve an agent's window target for an action that moves, resizes, floats or focuses it.
    /// Only windows SpaceWin manages (tiled or floating) or would manage are accepted, so an
    /// agent cannot push dialogs, child controls, the taskbar or windows SpaceWin ignores around,
    /// including higher-integrity windows when the daemon runs elevated.
    fn resolve_agent_action_target(
        &mut self,
        args: &serde_json::Value,
    ) -> Result<u32, serde_json::Value> {
        self.resolve_agent_target(args, true)
    }

    /// May an agent act on this window? It must be a live top-level window of another process
    /// that is tiled, manually floated, or classified `Tileable` / `RuleFloat`.
    fn agent_may_act_on(&self, hwnd: u32) -> bool {
        if !is_foreign_top_level_window(hwnd) {
            return false;
        }
        if self.hwnd_to_slot.contains_key(&hwnd) || self.manual_floats.contains(&hwnd) {
            return true;
        }
        inspect_single_window(hwnd, &self.config, &self.displays)
            .is_some_and(|w| agent_actionable_eligibility(&w.eligibility))
    }

    fn resolve_agent_target(
        &mut self,
        args: &serde_json::Value,
        actionable_only: bool,
    ) -> Result<u32, serde_json::Value> {
        let not_found = || serde_json::json!({ "ok": false, "error": "window_not_found" });
        let not_managed = |hwnd: u32| {
            serde_json::json!({
                "ok": false,
                "error": "window_not_managed",
                "hwnd": hwnd,
                "hint": "Agents can only act on top-level windows SpaceWin tiles or floats (state tiled or floating in spacewin_list_windows).",
            })
        };
        if let Some(h) = parse_hwnd_arg(args.get("hwnd")) {
            if actionable_only && !self.agent_may_act_on(h) {
                return Err(not_managed(h));
            }
            return Ok(h);
        }
        let app_q = args
            .get("app")
            .or_else(|| args.get("exe"))
            .and_then(serde_json::Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        let title_q = args
            .get("title_contains")
            .and_then(serde_json::Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        if app_q.is_some() || title_q.is_some() {
            let live = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
            let mut first_unmanaged = None;
            for w in &live {
                let exe_ok = app_q.as_deref().is_none_or(|q| {
                    w.exe.to_ascii_lowercase().contains(q)
                        || w.exe
                            .strip_suffix(".exe")
                            .is_some_and(|stem| stem.to_ascii_lowercase().contains(q))
                });
                let title_ok = title_q
                    .as_deref()
                    .is_none_or(|q| config::contains_ignore_case(&w.title, q));
                if !(exe_ok && title_ok) {
                    continue;
                }
                // Snapshot entries are already foreign top-level windows.
                if !actionable_only
                    || self.hwnd_to_slot.contains_key(&w.hwnd)
                    || self.manual_floats.contains(&w.hwnd)
                    || agent_actionable_eligibility(&w.eligibility)
                {
                    return Ok(w.hwnd);
                }
                first_unmanaged.get_or_insert(w.hwnd);
            }
            return Err(first_unmanaged.map_or_else(not_found, not_managed));
        }
        let Some(h) = self.target_hwnd() else {
            return Err(not_found());
        };
        if actionable_only && !self.agent_may_act_on(h) {
            return Err(not_managed(h));
        }
        Ok(h)
    }

    fn resolve_monitor_id(&self, query: Option<&str>) -> Option<String> {
        if let Some(q) = query
            && !q.trim().is_empty()
        {
            return find_display_by_query(&self.displays, q).map(|d| d.id.clone());
        }
        self.target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h).cloned())
            .or_else(|| {
                cursor_pos()
                    .and_then(|(x, y)| display_at_point(&self.displays, x, y))
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.displays.first().map(|d| d.id.clone()))
    }

    /// Execute any of the 10 AI-native MCP tools directly against the live SpaceWin engine.
    /// Returns `(ok, structured_json_payload, reload_hotkeys)`.
    pub fn execute_agent_tool(
        &mut self,
        tool: &str,
        args: &serde_json::Value,
        preview: &mut PreviewOverlay,
    ) -> (bool, serde_json::Value, bool) {
        match tool {
            "spacewin_status" => (true, self.agent_status_json(), false),

            "spacewin_list_windows" => {
                let monitor = args.get("monitor").and_then(serde_json::Value::as_str);
                let exe = args
                    .get("exe")
                    .or_else(|| args.get("app"))
                    .and_then(serde_json::Value::as_str);
                let state = args.get("state").and_then(serde_json::Value::as_str);
                let include_filtered = args
                    .get("include_filtered")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                (
                    true,
                    self.agent_windows_json(monitor, exe, state, include_filtered),
                    false,
                )
            }

            "spacewin_layout_tree" => {
                let monitor = args.get("monitor").and_then(serde_json::Value::as_str);
                (true, self.agent_layout_tree_json(monitor), false)
            }

            "spacewin_focus_or_swap" => self.tool_focus_or_swap(args),

            "spacewin_window_action" => self.tool_window_action(args),

            "spacewin_layout_mode" => self.tool_layout_mode(args),

            "spacewin_reframe" => self.tool_reframe(args, preview),

            "spacewin_pause_resume" => self.tool_pause_resume(args, preview),

            "spacewin_rules" => self.tool_rules(args),

            "spacewin_config" => self.tool_config(args),

            other => (
                false,
                serde_json::json!({
                    "ok": false,
                    "error": "unknown_tool",
                    "tool": other,
                }),
                false,
            ),
        }
    }

    fn tool_focus_or_swap(&mut self, args: &serde_json::Value) -> (bool, serde_json::Value, bool) {
        let op = args
            .get("operation")
            .or_else(|| args.get("action"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("focus")
            .trim()
            .to_ascii_lowercase();
        let dir_raw = args
            .get("direction")
            .and_then(serde_json::Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase());

        if op == "rotate" {
            let reply = self.cmd_rotate();
            return (
                reply.ok,
                serde_json::json!({ "ok": reply.ok, "operation": "rotate", "message": reply.message }),
                false,
            );
        }

        let explicit_hwnd = parse_hwnd_arg(args.get("hwnd"));
        let target_hwnd_arg = parse_hwnd_arg(args.get("target_hwnd"));
        let has_app_query = args
            .get("app")
            .or_else(|| args.get("exe"))
            .or_else(|| args.get("title_contains"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());

        if op == "focus" {
            if explicit_hwnd.is_some() || has_app_query {
                let hwnd = match self.resolve_agent_action_target(args) {
                    Ok(hwnd) => hwnd,
                    Err(err) => return (false, err, false),
                };
                let msg = self.focus_specific_hwnd(hwnd);
                let ok = msg.starts_with("Focused");
                return (
                    ok,
                    serde_json::json!({
                        "ok": ok,
                        "operation": "focus",
                        "hwnd": hwnd,
                        "hwnd_hex": format!("{:#010x}", hwnd),
                        "message": msg,
                    }),
                    false,
                );
            }
            if let Some(dir_s) = dir_raw.as_deref() {
                if dir_s == "next" || dir_s == "prev" || dir_s == "previous" {
                    let prev = dir_s != "next";
                    if args.get("monitor").is_some()
                        || args
                            .get("scope")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|s| s.eq_ignore_ascii_case("monitor"))
                    {
                        let reply = self.cmd_focus_monitor(prev);
                        return (
                            reply.ok,
                            serde_json::json!({ "ok": reply.ok, "operation": "focus_monitor", "direction": dir_s, "message": reply.message }),
                            false,
                        );
                    }
                    return self.cycle_focus_in_monitor(prev);
                }
                match Direction::from_str(dir_s) {
                    Ok(dir) => {
                        let reply = self.cmd_focus(dir);
                        return (
                            reply.ok,
                            serde_json::json!({
                                "ok": reply.ok,
                                "operation": "focus",
                                "direction": dir.as_str(),
                                "message": reply.message,
                                "focused_hwnd": self.target_hwnd(),
                            }),
                            false,
                        );
                    }
                    Err(e) => {
                        return (
                            false,
                            serde_json::json!({ "ok": false, "error": "invalid_direction", "detail": e }),
                            false,
                        );
                    }
                }
            }
            return (
                false,
                serde_json::json!({ "ok": false, "error": "missing_target", "hint": "Provide direction (left/right/up/down/next/prev), hwnd, or app." }),
                false,
            );
        }

        if op == "swap" || op == "move" {
            // Direct two-window swap when both hwnd/app and target_hwnd are specified.
            if let Some(second_hwnd) = target_hwnd_arg {
                let first_hwnd = match self.resolve_agent_action_target(args) {
                    Ok(hwnd) => hwnd,
                    Err(err) => return (false, err, false),
                };
                return self.swap_two_hwnds(first_hwnd, second_hwnd);
            }

            if explicit_hwnd.is_some() || has_app_query {
                let hwnd = match self.resolve_agent_action_target(args) {
                    Ok(hwnd) => hwnd,
                    Err(err) => return (false, err, false),
                };
                if dir_raw.is_none() {
                    // Swap currently focused window with the resolved app/hwnd!
                    if let Some(fg) = self.target_hwnd()
                        && fg != hwnd
                    {
                        return self.swap_two_hwnds(fg, hwnd);
                    }
                }
                let _ = self.focus_specific_hwnd(hwnd);
            }

            let Some(dir_s) = dir_raw.as_deref() else {
                return (
                    false,
                    serde_json::json!({ "ok": false, "error": "missing_direction", "hint": "Provide direction (left/right/up/down/next/prev) or target_hwnd." }),
                    false,
                );
            };
            if dir_s == "next" || dir_s == "prev" || dir_s == "previous" {
                return self.swap_adjacent_in_tree(dir_s != "next");
            }
            match Direction::from_str(dir_s) {
                Ok(dir) => {
                    let reply = self.cmd_move(dir);
                    return (
                        reply.ok,
                        serde_json::json!({
                            "ok": reply.ok,
                            "operation": op,
                            "direction": dir.as_str(),
                            "message": reply.message,
                        }),
                        false,
                    );
                }
                Err(e) => {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "invalid_direction", "detail": e }),
                        false,
                    );
                }
            }
        }

        (
            false,
            serde_json::json!({ "ok": false, "error": "invalid_operation", "operation": op, "expected": ["focus", "swap", "move", "rotate"] }),
            false,
        )
    }

    fn cycle_focus_in_monitor(&mut self, previous: bool) -> (bool, serde_json::Value, bool) {
        let Some(mon_id) = self.resolve_monitor_id(None) else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "no_active_monitor" }),
                false,
            );
        };
        let slots = self
            .monitors
            .get(&mon_id)
            .map(|m| m.tree.slots())
            .unwrap_or_default();
        if slots.is_empty() {
            return (
                true,
                serde_json::json!({ "ok": true, "message": "no tiled windows on active monitor" }),
                false,
            );
        }
        let cur_slot = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_slot.get(&h).copied());
        let idx = cur_slot
            .and_then(|s| slots.iter().position(|&cand| cand == s))
            .unwrap_or(0);
        let next_idx = if previous {
            (idx + slots.len() - 1) % slots.len()
        } else {
            (idx + 1) % slots.len()
        };
        if let Some(&hwnd) = self.slot_to_hwnd.get(&slots[next_idx]) {
            let msg = self.focus_specific_hwnd(hwnd);
            return (
                true,
                serde_json::json!({
                    "ok": true,
                    "operation": "focus",
                    "direction": if previous { "prev" } else { "next" },
                    "hwnd": hwnd,
                    "hwnd_hex": format!("{:#010x}", hwnd),
                    "message": msg,
                }),
                false,
            );
        }
        (
            false,
            serde_json::json!({ "ok": false, "error": "slot_hwnd_missing" }),
            false,
        )
    }

    fn swap_adjacent_in_tree(&mut self, previous: bool) -> (bool, serde_json::Value, bool) {
        let Some(fg) = self.target_hwnd() else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "no_focused_window" }),
                false,
            );
        };
        let (Some(&slot), Some(mon_id)) = (
            self.tiled_slot(fg).as_ref(),
            self.hwnd_to_monitor.get(&fg).cloned(),
        ) else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "window_not_tiled" }),
                false,
            );
        };
        let slots = self
            .monitors
            .get(&mon_id)
            .map(|m| m.tree.slots())
            .unwrap_or_default();
        if slots.len() < 2 {
            return (
                true,
                serde_json::json!({ "ok": true, "message": "need at least 2 tiled windows to swap" }),
                false,
            );
        }
        let idx = slots.iter().position(|&s| s == slot).unwrap_or(0);
        let target_idx = if previous {
            (idx + slots.len() - 1) % slots.len()
        } else {
            (idx + 1) % slots.len()
        };
        let target_slot = slots[target_idx];
        if let Some(mon) = self.monitors.get_mut(&mon_id) {
            mon.monocle_hwnd = None;
            mon.tree.swap(slot, target_slot);
            mon.shown_tree = None;
            mon.exact_next_apply = true;
        }
        self.mark_session_dirty();
        self.reconcile_all(true);
        let _ = focus_window(fg);
        (
            true,
            serde_json::json!({
                "ok": true,
                "operation": "swap",
                "direction": if previous { "prev" } else { "next" },
                "hwnd": fg,
                "message": "swapped slot in tree order",
            }),
            false,
        )
    }

    fn swap_two_hwnds(&mut self, first: u32, second: u32) -> (bool, serde_json::Value, bool) {
        let (Some(&slot_a), Some(mon_a)) = (
            self.tiled_slot(first).as_ref(),
            self.hwnd_to_monitor.get(&first).cloned(),
        ) else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "first_window_not_tiled", "hwnd": first }),
                false,
            );
        };
        let (Some(&slot_b), Some(mon_b)) = (
            self.tiled_slot(second).as_ref(),
            self.hwnd_to_monitor.get(&second).cloned(),
        ) else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "target_window_not_tiled", "target_hwnd": second }),
                false,
            );
        };
        if mon_a == mon_b {
            if let Some(mon) = self.monitors.get_mut(&mon_a) {
                mon.monocle_hwnd = None;
                mon.tree.swap(slot_a, slot_b);
                mon.shown_tree = None;
                mon.exact_next_apply = true;
            }
            self.mark_session_dirty();
            self.reconcile_all(true);
            return (
                true,
                serde_json::json!({
                    "ok": true,
                    "operation": "swap",
                    "hwnd": first,
                    "target_hwnd": second,
                    "message": "swapped two tiled windows",
                }),
                false,
            );
        }
        // Cross-monitor swap: exchange monitors cleanly.
        self.move_hwnd_to_monitor(first, &mon_b);
        self.move_hwnd_to_monitor(second, &mon_a);
        (
            true,
            serde_json::json!({
                "ok": true,
                "operation": "swap",
                "hwnd": first,
                "target_hwnd": second,
                "message": "swapped windows across monitors",
            }),
            false,
        )
    }

    fn tool_window_action(&mut self, args: &serde_json::Value) -> (bool, serde_json::Value, bool) {
        let action = args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        // close_excluded_check is a read-only diagnostic and may inspect any window; every other
        // action changes a window and is limited to windows SpaceWin manages.
        let target = if action == "close_excluded_check" {
            self.resolve_agent_target_hwnd(args)
                .ok_or_else(|| serde_json::json!({ "ok": false, "error": "window_not_found" }))
        } else {
            self.resolve_agent_action_target(args)
        };
        let hwnd = match target {
            Ok(hwnd) => hwnd,
            Err(err) => return (false, err, false),
        };

        match action.as_str() {
            "float" => {
                let remember = args
                    .get("remember")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if remember {
                    let reply = self.float_and_remember_hwnd(hwnd);
                    return (
                        reply.ok,
                        serde_json::json!({ "ok": reply.ok, "action": "float", "remembered": true, "hwnd": hwnd, "message": reply.message }),
                        false,
                    );
                }
                if self.manual_floats.contains(&hwnd) {
                    return (
                        true,
                        serde_json::json!({ "ok": true, "action": "float", "hwnd": hwnd, "message": "already floating" }),
                        false,
                    );
                }
                let reply = self.toggle_float_hwnd(hwnd);
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "float", "hwnd": hwnd, "message": reply.message }),
                    false,
                )
            }
            "unfloat" => {
                if !self.manual_floats.contains(&hwnd) {
                    return (
                        true,
                        serde_json::json!({ "ok": true, "action": "unfloat", "hwnd": hwnd, "message": "window is already tiled/unfloated" }),
                        false,
                    );
                }
                let reply = self.toggle_float_hwnd(hwnd);
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "unfloat", "hwnd": hwnd, "message": reply.message }),
                    false,
                )
            }
            "toggle_float" => {
                let reply = self.toggle_float_hwnd(hwnd);
                (
                    reply.ok,
                    serde_json::json!({
                        "ok": reply.ok,
                        "action": "toggle_float",
                        "hwnd": hwnd,
                        "floating": self.manual_floats.contains(&hwnd),
                        "message": reply.message,
                    }),
                    false,
                )
            }
            "move_to_monitor" => {
                let Some(mon_q) = args.get("monitor").and_then(serde_json::Value::as_str) else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "missing_monitor", "hint": "Provide target monitor name, GDI name, CCD id, or 'Built-in'." }),
                        false,
                    );
                };
                let Some(dest) = find_display_by_query(&self.displays, mon_q).cloned() else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "monitor_not_found", "monitor": mon_q }),
                        false,
                    );
                };
                self.move_hwnd_to_monitor(hwnd, &dest.id);
                let _ = focus_window(hwnd);
                (
                    true,
                    serde_json::json!({
                        "ok": true,
                        "action": "move_to_monitor",
                        "hwnd": hwnd,
                        "monitor_id": dest.id,
                        "monitor_name": display_short_name(&dest),
                        "message": format!("moved window to {}", display_short_name(&dest)),
                    }),
                    false,
                )
            }
            "resize_ratio" => {
                let (Some(&slot), Some(mon_id)) = (
                    self.tiled_slot(hwnd).as_ref(),
                    self.hwnd_to_monitor.get(&hwnd).cloned(),
                ) else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "window_not_tiled", "hwnd": hwnd }),
                        false,
                    );
                };
                let Some(display) = self.displays.iter().find(|d| d.id == mon_id).cloned() else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "monitor_unavailable" }),
                        false,
                    );
                };
                let spacing = self
                    .config
                    .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
                    .scaled(display.scale());
                let usable = spacing.usable(display.work_area);
                let canvas = spacing.canvas(usable);
                let slot_mins = self.slot_minimums_for_monitor(&mon_id, spacing);
                let mins = Minimums {
                    known: Some(&slot_mins),
                    floor: (MIN_TILE_EXTENT as f32 * display.scale()).round() as i32,
                };

                let axis_override = args.get("axis").and_then(serde_json::Value::as_str).and_then(
                    |a| match a.trim().to_ascii_lowercase().as_str() {
                        "horizontal" | "h" | "width" => Some(Axis::Horizontal),
                        "vertical" | "v" | "height" => Some(Axis::Vertical),
                        _ => None,
                    },
                );

                let changed = if let Some(ratio) =
                    args.get("ratio").and_then(serde_json::Value::as_f64)
                {
                    self.monitors.get_mut(&mon_id).is_some_and(|m| {
                        m.tree
                            .resize_ratio_within(slot, ratio, axis_override, canvas, mins)
                    })
                } else if let Some(w_dips) =
                    args.get("width_dips").and_then(serde_json::Value::as_i64)
                {
                    let px = ((w_dips.clamp(50, 16_384) as f32) * display.scale()).round() as i32;
                    self.monitors.get_mut(&mon_id).is_some_and(|m| {
                        m.tree
                            .resize_to_within(slot, Axis::Horizontal, px, canvas, mins)
                    })
                } else if let Some(h_dips) =
                    args.get("height_dips").and_then(serde_json::Value::as_i64)
                {
                    let px = ((h_dips.clamp(50, 16_384) as f32) * display.scale()).round() as i32;
                    self.monitors.get_mut(&mon_id).is_some_and(|m| {
                        m.tree
                            .resize_to_within(slot, Axis::Vertical, px, canvas, mins)
                    })
                } else if let Some(dir_s) =
                    args.get("direction").and_then(serde_json::Value::as_str)
                {
                    let Ok(dir) = ResizeDirection::from_str(dir_s) else {
                        return (
                            false,
                            serde_json::json!({ "ok": false, "error": "invalid_resize_direction", "direction": dir_s }),
                            false,
                        );
                    };
                    let step =
                        ((self.config.settings.resize_step.max(10) as f32) * display.scale())
                            .round() as i32;
                    self.monitors
                        .get_mut(&mon_id)
                        .is_some_and(|m| m.tree.resize_by_within(slot, dir, step, canvas, mins))
                } else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "missing_resize_param", "hint": "Provide ratio (0.15..0.85), width_dips, height_dips, or direction (grow/shrink)." }),
                        false,
                    );
                };

                if changed {
                    if let Some(mon) = self.monitors.get_mut(&mon_id) {
                        mon.shown_tree = None;
                        mon.exact_next_apply = true;
                    }
                    if self.apply_monitor(&mon_id, &display, spacing, usable, canvas, true) {
                        self.schedule_async_settle();
                    }
                    self.mark_session_dirty();
                }
                (
                    true,
                    serde_json::json!({
                        "ok": true,
                        "action": "resize_ratio",
                        "hwnd": hwnd,
                        "changed": changed,
                        "message": if changed { "resized window split" } else { "split size unchanged (min-size or boundary limit)" },
                    }),
                    false,
                )
            }
            "promote_master" => {
                let _ = self.focus_specific_hwnd(hwnd);
                let reply = self.cmd_promote();
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "promote_master", "hwnd": hwnd, "message": reply.message }),
                    false,
                )
            }
            "toggle_fullscreen" => {
                let _ = self.focus_specific_hwnd(hwnd);
                let reply = self.cmd_toggle_fullscreen();
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "toggle_fullscreen", "hwnd": hwnd, "message": reply.message }),
                    false,
                )
            }
            "close_excluded_check" => {
                let info = inspect_single_window(hwnd, &self.config, &self.displays);
                let Some(w) = info else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "window_inspection_failed", "hwnd": hwnd }),
                        false,
                    );
                };
                let user_rule = self
                    .config
                    .rules
                    .iter()
                    .enumerate()
                    .find(|(_, r)| r.matches(&w.exe, &w.class, &w.title, w.aumid.as_deref()))
                    .map(|(idx, r)| {
                        serde_json::json!({
                            "index": idx,
                            "summary": r.display_summary(),
                            "rule": r,
                        })
                    });
                let builtin_rule = crate::defaults::default_rule_for(
                    &w.exe,
                    &w.class,
                    &w.title,
                    w.aumid.as_deref(),
                );
                let is_tiled = self.tiled_slot(hwnd).is_some();
                let is_manual_float = self.manual_floats.contains(&hwnd);
                let is_uipi_skipped = self.access_denied_hwnds.contains(&hwnd);
                let excluded = !is_tiled
                    || is_manual_float
                    || is_uipi_skipped
                    || w.eligibility != WindowEligibility::Tileable;
                let mut report = serde_json::json!({
                    "ok": true,
                    "action": "close_excluded_check",
                    "non_destructive": true,
                    "hwnd": w.hwnd,
                    "hwnd_hex": format!("{:#010x}", w.hwnd),
                    "exe": w.exe,
                    "class": w.class,
                    "aumid": w.aumid,
                    "eligibility": w.eligibility,
                    "is_tiled": is_tiled,
                    "is_manual_float": is_manual_float,
                    "is_uipi_skipped": is_uipi_skipped,
                    "excluded_from_tiling": excluded,
                    "matched_user_rule": user_rule,
                    "matched_builtin_rule": builtin_rule,
                    "monitor_id": w.monitor_id,
                });
                insert_agent_title(
                    &mut report,
                    &w.title,
                    self.config.settings.agent_expose_titles,
                );
                (true, report, false)
            }
            other => (
                false,
                serde_json::json!({
                    "ok": false,
                    "error": "invalid_action",
                    "action": other,
                    "expected": [
                        "float",
                        "unfloat",
                        "toggle_float",
                        "move_to_monitor",
                        "resize_ratio",
                        "promote_master",
                        "toggle_fullscreen",
                        "close_excluded_check"
                    ]
                }),
                false,
            ),
        }
    }

    fn tool_layout_mode(&mut self, args: &serde_json::Value) -> (bool, serde_json::Value, bool) {
        let before = self.config.settings.clone();
        let mut actions_taken: Vec<String> = Vec::new();
        let monitor_q = args
            .get("monitor")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let Some(mode_raw) = args.get("mode").and_then(serde_json::Value::as_str) {
            let trimmed = mode_raw.trim();
            if let Some(mq) = monitor_q {
                let target_display = find_display_by_query(&self.displays, mq).cloned();
                let match_key = target_display.as_ref().map_or_else(
                    || mq.to_owned(),
                    |d| {
                        if d.is_builtin {
                            "Built-in".to_owned()
                        } else {
                            display_short_name(d).to_owned()
                        }
                    },
                );
                let current_mode = target_display.as_ref().map_or(self.config.settings.layout, |d| {
                    self.config
                        .layout_for_monitor(&d.friendly_name, &d.id, d.is_builtin)
                });
                let next_mode = if trimmed.eq_ignore_ascii_case("toggle") {
                    current_mode.toggle()
                } else {
                    match LayoutMode::from_str(trimmed) {
                        Ok(m) => m,
                        Err(e) => {
                            return (
                                false,
                                serde_json::json!({ "ok": false, "error": "invalid_layout_mode", "detail": e }),
                                false,
                            );
                        }
                    }
                };
                let path = config::config_path();
                if let Err(e) =
                    config::upsert_monitor_override(&path, &match_key, Some(next_mode), None)
                {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "config_save_failed", "detail": e }),
                        false,
                    );
                }
                if let Ok(reloaded) = config::load_config(&path) {
                    self.config = reloaded;
                }
                actions_taken.push(format!("monitor {match_key} layout={}", next_mode.as_str()));
            } else {
                let next_mode = if trimmed.eq_ignore_ascii_case("toggle") {
                    self.config.settings.layout.toggle()
                } else {
                    match LayoutMode::from_str(trimmed) {
                        Ok(m) => m,
                        Err(e) => {
                            return (
                                false,
                                serde_json::json!({ "ok": false, "error": "invalid_layout_mode", "detail": e }),
                                false,
                            );
                        }
                    }
                };
                self.config.settings.layout = next_mode;
                actions_taken.push(format!("layout={}", next_mode.as_str()));
            }
            for mon in self.monitors.values_mut() {
                mon.monocle_hwnd = None;
                mon.shown_tree = None;
            }
        }

        let mut settings_dirty = !actions_taken.is_empty() && monitor_q.is_none();
        if let Some(inner) = args.get("inner_gap").and_then(serde_json::Value::as_i64) {
            self.config.settings.gaps.inner = (inner as i32).clamp(0, crate::core::spacing::INNER_MAX);
            settings_dirty = true;
            actions_taken.push(format!("inner_gap={}", self.config.settings.gaps.inner));
        }
        if let Some(outer) = args.get("outer_gap").and_then(serde_json::Value::as_i64) {
            self.config.settings.gaps.outer = (outer as i32).clamp(0, crate::core::spacing::EDGE_MAX);
            settings_dirty = true;
            actions_taken.push(format!("outer_gap={}", self.config.settings.gaps.outer));
        }
        for (key, slot) in [
            ("top_gap", &mut self.config.settings.gaps.top),
            ("bottom_gap", &mut self.config.settings.gaps.bottom),
            ("left_gap", &mut self.config.settings.gaps.left),
            ("right_gap", &mut self.config.settings.gaps.right),
        ] {
            if let Some(val) = args.get(key) {
                if val.is_null() {
                    *slot = None;
                    settings_dirty = true;
                    actions_taken.push(format!("{key}=inherit"));
                } else if let Some(n) = val.as_i64() {
                    let clamped = (n as i32).clamp(0, crate::core::spacing::EDGE_MAX);
                    *slot = Some(clamped);
                    settings_dirty = true;
                    actions_taken.push(format!("{key}={clamped}"));
                }
            }
        }
        if let Some(max_w) = args
            .get("single_window_max_width")
            .and_then(serde_json::Value::as_i64)
        {
            self.config.settings.single_window_max_width = (max_w as i32).clamp(0, 3840);
            settings_dirty = true;
            actions_taken.push(format!(
                "single_window_max_width={}",
                self.config.settings.single_window_max_width
            ));
        }
        if let Some(max_h) = args
            .get("single_window_max_height")
            .and_then(serde_json::Value::as_i64)
        {
            self.config.settings.single_window_max_height = (max_h as i32).clamp(0, 2160);
            settings_dirty = true;
            actions_taken.push(format!(
                "single_window_max_height={}",
                self.config.settings.single_window_max_height
            ));
        }

        if args
            .get("flip_axis")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            && let Some(mon_id) = self.resolve_monitor_id(monitor_q)
            && let Some(mon) = self.monitors.get_mut(&mon_id)
        {
            mon.monocle_hwnd = None;
            mon.tree.toggle_root_axis();
            mon.shown_tree = None;
            mon.exact_next_apply = true;
            self.mark_session_dirty();
            actions_taken.push("flipped_root_axis".to_owned());
        }

        if args
            .get("equalize")
            .or_else(|| args.get("balance"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            && let Some(mon_id) = self.resolve_monitor_id(monitor_q)
            && let Some(mon) = self.monitors.get_mut(&mon_id)
        {
            mon.tree.equalize_all();
            mon.shown_tree = None;
            mon.exact_next_apply = true;
            self.mark_session_dirty();
            actions_taken.push("equalized_splits".to_owned());
        }

        if settings_dirty
            && let Err(e) =
                config::save_settings(&config::config_path(), &before, &self.config.settings)
        {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "config_save_failed", "detail": e }),
                false,
            );
        }

        if !self.paused && !actions_taken.is_empty() {
            self.reconcile_all(true);
        }

        (
            true,
            serde_json::json!({
                "ok": true,
                "layout": self.config.settings.layout.as_str(),
                "gaps": self.config.settings.gaps,
                "single_window_max_width": self.config.settings.single_window_max_width,
                "single_window_max_height": self.config.settings.single_window_max_height,
                "changes": actions_taken,
            }),
            false,
        )
    }

    fn tool_reframe(
        &mut self,
        args: &serde_json::Value,
        preview: &mut PreviewOverlay,
    ) -> (bool, serde_json::Value, bool) {
        if args
            .get("restore_frames")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            let reply = self.execute_command("restore", preview);
            return (
                reply.ok,
                serde_json::json!({
                    "ok": reply.ok,
                    "scope": "restore_frames",
                    "paused": self.paused,
                    "message": reply.message,
                }),
                false,
            );
        }

        let scope = args
            .get("scope")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("all")
            .trim()
            .to_ascii_lowercase();
        let clear_minimums = args
            .get("clear_minimums")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true);
        if clear_minimums {
            self.minimum_sizes.clear();
        }
        self.paused = false;
        self.displays = enumerate_displays();

        if scope == "active" || scope == "monitor" {
            let mon_q = args.get("monitor").and_then(serde_json::Value::as_str);
            let Some(mon_id) = self.resolve_monitor_id(mon_q) else {
                return (
                    false,
                    serde_json::json!({ "ok": false, "error": "monitor_not_found" }),
                    false,
                );
            };
            let Some(display) = self.displays.iter().find(|d| d.id == mon_id).cloned() else {
                return (
                    false,
                    serde_json::json!({ "ok": false, "error": "monitor_unavailable" }),
                    false,
                );
            };
            let spacing = self
                .config
                .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
                .scaled(display.scale());
            let usable = spacing.usable(display.work_area);
            let canvas = spacing.canvas(usable);
            if self.apply_monitor(&mon_id, &display, spacing, usable, canvas, true) {
                self.schedule_async_settle();
            }
            return (
                true,
                serde_json::json!({
                    "ok": true,
                    "scope": scope,
                    "monitor_id": display.id,
                    "monitor_name": display_short_name(&display),
                    "tiled_windows": self.tiled_count(),
                    "message": format!("reframed monitor {}", display_short_name(&display)),
                }),
                false,
            );
        }

        self.reconcile_all(true);
        (
            true,
            serde_json::json!({
                "ok": true,
                "scope": "all",
                "displays": self.displays.len(),
                "tiled_windows": self.tiled_count(),
                "message": format!("reframed {} tiled window(s) across {} display(s)", self.tiled_count(), self.displays.len()),
            }),
            false,
        )
    }

    fn tool_pause_resume(
        &mut self,
        args: &serde_json::Value,
        preview: &mut PreviewOverlay,
    ) -> (bool, serde_json::Value, bool) {
        let action = args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("toggle")
            .trim()
            .to_ascii_lowercase();
        let cmd = match action.as_str() {
            "pause" => "pause",
            "resume" => "resume",
            "toggle" => "toggle-pause",
            "status" => {
                return (
                    true,
                    serde_json::json!({
                        "ok": true,
                        "paused": self.paused,
                        "fullscreen_suppressed": self.fullscreen_suppressed,
                    }),
                    false,
                );
            }
            other => {
                return (
                    false,
                    serde_json::json!({ "ok": false, "error": "invalid_action", "action": other, "expected": ["pause", "resume", "toggle", "status"] }),
                    false,
                );
            }
        };
        let reply = self.execute_command(cmd, preview);
        (
            reply.ok,
            serde_json::json!({
                "ok": reply.ok,
                "paused": self.paused,
                "tiled_windows": self.tiled_count(),
                "message": reply.message,
            }),
            false,
        )
    }

    fn tool_rules(&mut self, args: &serde_json::Value) -> (bool, serde_json::Value, bool) {
        let action = args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("list")
            .trim()
            .to_ascii_lowercase();
        let path = config::config_path();

        match action.as_str() {
            "list" => (
                true,
                serde_json::json!({
                    "ok": true,
                    "use_default_rules": self.config.settings.use_default_rules,
                    "ignore_monitors": self.config.settings.ignore_monitors,
                    "monitor_overrides": self.config.monitors,
                    "rules": self.config.rules.iter().enumerate().map(|(i, r)| {
                        serde_json::json!({
                            "index": i,
                            "summary": r.display_summary(),
                            "rule": r,
                        })
                    }).collect::<Vec<_>>(),
                    "builtin_counts": {
                        "ignored_classes": crate::defaults::IGNORED_CLASSES.len(),
                        "ignored_exes": crate::defaults::IGNORED_EXES.len(),
                        "floating_exes": crate::defaults::FLOATING_EXES.len(),
                        "floating_classes": crate::defaults::FLOATING_CLASSES.len(),
                    }
                }),
                false,
            ),
            "add_ignore" => {
                let exe = opt_trimmed_str(args, "exe").or_else(|| opt_trimmed_str(args, "app"));
                let class = opt_trimmed_str(args, "class");
                let title_contains = opt_trimmed_str(args, "title_contains");
                let aumid = opt_trimmed_str(args, "aumid");
                let monitor = opt_trimmed_str(args, "monitor");

                if exe.is_none()
                    && class.is_none()
                    && title_contains.is_none()
                    && aumid.is_none()
                {
                    if let Some(mon) = monitor {
                        if let Err(e) =
                            config::upsert_monitor_override(&path, &mon, None, Some(true))
                        {
                            return (
                                false,
                                serde_json::json!({ "ok": false, "error": "config_save_failed", "detail": e }),
                                false,
                            );
                        }
                        if let Ok(reloaded) = config::load_config(&path) {
                            self.config = reloaded;
                        }
                        if !self.paused {
                            self.reconcile_all(true);
                        }
                        return (
                            true,
                            serde_json::json!({ "ok": true, "action": "add_ignore", "monitor": mon, "message": format!("ignored monitor {mon}") }),
                            false,
                        );
                    }
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "missing_matcher", "hint": "Provide exe, class, title_contains, aumid, or monitor." }),
                        false,
                    );
                }

                let rule = config::WindowRule {
                    exe,
                    class,
                    title_contains,
                    aumid,
                    action: Some(config::RuleAction::Ignore),
                    monitor: None,
                };
                match config::upsert_window_rule(&path, &rule) {
                    Ok(added) => {
                        if let Ok(reloaded) = config::load_config(&path) {
                            self.config = reloaded;
                        }
                        if !self.paused {
                            self.reconcile_all(true);
                        }
                        (
                            true,
                            serde_json::json!({
                                "ok": true,
                                "action": "add_ignore",
                                "added": added,
                                "rule": rule,
                                "total_rules": self.config.rules.len(),
                            }),
                            false,
                        )
                    }
                    Err(e) => (
                        false,
                        serde_json::json!({ "ok": false, "error": "rule_save_failed", "detail": e }),
                        false,
                    ),
                }
            }
            "remove_ignore" | "remove_rule" => {
                let exe = opt_trimmed_str(args, "exe").or_else(|| opt_trimmed_str(args, "app"));
                let class = opt_trimmed_str(args, "class");
                let title_contains = opt_trimmed_str(args, "title_contains");
                let monitor = opt_trimmed_str(args, "monitor");
                let index = args
                    .get("index")
                    .and_then(serde_json::Value::as_u64)
                    .map(|n| n as usize);

                if index.is_none()
                    && exe.is_none()
                    && class.is_none()
                    && title_contains.is_none()
                    && let Some(mon) = monitor
                {
                    if let Err(e) = config::upsert_monitor_override(&path, &mon, None, Some(false))
                    {
                        return (
                            false,
                            serde_json::json!({ "ok": false, "error": "config_save_failed", "detail": e }),
                            false,
                        );
                    }
                    let before = self.config.settings.clone();
                    self.config
                        .settings
                        .ignore_monitors
                        .retain(|m| !m.eq_ignore_ascii_case(&mon));
                    if let Err(e) = config::save_settings(&path, &before, &self.config.settings) {
                        sw_log!("failed to persist config.toml: {e}");
                    }
                    if let Ok(reloaded) = config::load_config(&path) {
                        self.config = reloaded;
                    }
                    if !self.paused {
                        self.reconcile_all(true);
                    }
                    return (
                        true,
                        serde_json::json!({ "ok": true, "action": action, "monitor": mon, "message": format!("re-enabled tiling on monitor {mon}") }),
                        false,
                    );
                }

                let action_filter = if action == "remove_ignore" {
                    Some(config::RuleAction::Ignore)
                } else {
                    None
                };
                match config::remove_window_rules(
                    &path,
                    exe.as_deref(),
                    class.as_deref(),
                    title_contains.as_deref(),
                    action_filter,
                    index,
                ) {
                    Ok(removed) => {
                        if let Ok(reloaded) = config::load_config(&path) {
                            self.config = reloaded;
                        }
                        if !self.paused {
                            self.reconcile_all(true);
                        }
                        (
                            true,
                            serde_json::json!({
                                "ok": true,
                                "action": action,
                                "removed": removed,
                                "total_rules": self.config.rules.len(),
                            }),
                            false,
                        )
                    }
                    Err(e) => (
                        false,
                        serde_json::json!({ "ok": false, "error": "rule_remove_failed", "detail": e }),
                        false,
                    ),
                }
            }
            "set_float_rule" | "add_rule" => {
                let exe = opt_trimmed_str(args, "exe").or_else(|| opt_trimmed_str(args, "app"));
                let class = opt_trimmed_str(args, "class");
                let title_contains = opt_trimmed_str(args, "title_contains");
                let aumid = opt_trimmed_str(args, "aumid");
                let monitor = opt_trimmed_str(args, "monitor");
                let rule_action = match args
                    .get("rule_action")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("float") => Some(config::RuleAction::Float),
                    Some("tile") => Some(config::RuleAction::Tile),
                    Some("ignore") => Some(config::RuleAction::Ignore),
                    Some(other) => {
                        return (
                            false,
                            serde_json::json!({ "ok": false, "error": "invalid_rule_action", "rule_action": other }),
                            false,
                        );
                    }
                    None if action == "set_float_rule" => Some(config::RuleAction::Float),
                    None => None,
                };
                let rule = config::WindowRule {
                    exe,
                    class,
                    title_contains,
                    aumid,
                    action: rule_action,
                    monitor,
                };
                match config::upsert_window_rule(&path, &rule) {
                    Ok(added) => {
                        if let Ok(reloaded) = config::load_config(&path) {
                            self.config = reloaded;
                        }
                        if !self.paused {
                            self.reconcile_all(true);
                        }
                        (
                            true,
                            serde_json::json!({
                                "ok": true,
                                "action": action,
                                "added": added,
                                "rule": rule,
                                "total_rules": self.config.rules.len(),
                            }),
                            false,
                        )
                    }
                    Err(e) => (
                        false,
                        serde_json::json!({ "ok": false, "error": "rule_save_failed", "detail": e }),
                        false,
                    ),
                }
            }
            other => (
                false,
                serde_json::json!({
                    "ok": false,
                    "error": "invalid_action",
                    "action": other,
                    "expected": ["list", "add_ignore", "remove_ignore", "set_float_rule", "add_rule", "remove_rule"]
                }),
                false,
            ),
        }
    }

    fn tool_config(&mut self, args: &serde_json::Value) -> (bool, serde_json::Value, bool) {
        let action = args
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("get")
            .trim()
            .to_ascii_lowercase();

        match action.as_str() {
            "get" => (
                true,
                serde_json::json!({
                    "ok": true,
                    "config": self.config.redacted_json(),
                }),
                false,
            ),
            "reload" => {
                let reply = self.cmd_reload();
                (
                    reply.ok,
                    serde_json::json!({
                        "ok": reply.ok,
                        "message": reply.message,
                        "config": self.config.redacted_json(),
                    }),
                    reply.reload_hotkeys,
                )
            }
            "set" => {
                let src = args.get("settings").unwrap_or(args);
                let protected = crate::agent_server::protected_settings_in(src);
                if !protected.is_empty() {
                    return (
                        false,
                        crate::agent_server::protected_settings_error(&protected),
                        false,
                    );
                }
                let before = self.config.settings.clone();
                let updated =
                    match crate::agent_server::apply_agent_settings(&mut self.config.settings, src)
                    {
                        Ok(updated) => updated,
                        Err(err) => return (false, err, false),
                    };
                if updated.contains(&"auto_pause_fullscreen")
                    && !self.config.settings.auto_pause_fullscreen
                {
                    self.fullscreen_suppressed = false;
                }
                if updated.is_empty() {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "no_recognized_settings" }),
                        false,
                    );
                }

                if let Err(e) =
                    config::save_settings(&config::config_path(), &before, &self.config.settings)
                {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "config_save_failed", "detail": e }),
                        false,
                    );
                }
                if !self.paused {
                    self.reconcile_all(true);
                }
                (
                    true,
                    serde_json::json!({
                        "ok": true,
                        "updated": updated,
                        "config": self.config.redacted_json(),
                    }),
                    false,
                )
            }
            other => (
                false,
                serde_json::json!({ "ok": false, "error": "invalid_action", "action": other, "expected": ["get", "set", "reload"] }),
                false,
            ),
        }
    }
}

fn opt_trimmed_str(val: &serde_json::Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Window classes an agent may act on when SpaceWin is not already tiling or floating them.
fn agent_actionable_eligibility(eligibility: &WindowEligibility) -> bool {
    matches!(
        eligibility,
        WindowEligibility::Tileable | WindowEligibility::RuleFloat
    )
}

fn parse_hwnd_arg(val: Option<&serde_json::Value>) -> Option<u32> {
    let v = val?;
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).ok();
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if let Some(hex) = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
        {
            return u32::from_str_radix(hex, 16).ok();
        }
        return trimmed.parse::<u32>().ok();
    }
    None
}

fn build_hotkey_rows(cfg: &Config) -> Vec<(String, String)> {
    let resolved = cfg.hotkeys.resolved_bindings();
    // Present the primary intuitive rows in a clean, readable order (grouping H/J/K/L cleanly).
    let mut rows: Vec<(String, String)> = Vec::new();
    let has_hjkl_focus = ["alt+h", "alt+j", "alt+k", "alt+l"]
        .iter()
        .all(|k| resolved.get(*k).is_some_and(|v| v.starts_with("focus ")));
    let has_hjkl_move = ["alt+shift+h", "alt+shift+j", "alt+shift+k", "alt+shift+l"]
        .iter()
        .all(|k| resolved.get(*k).is_some_and(|v| v.starts_with("move ")));

    if has_hjkl_focus {
        rows.push(("Alt+H/J/K/L".into(), "Focus tile (crosses monitors)".into()));
    }
    if has_hjkl_move {
        rows.push(("Alt+Shift+H/J/K/L".into(), "Swap or move tile".into()));
    }

    let ordered_keys: &[(&str, &str)] = &[
        ("alt+shift+enter", "Promote tile to primary slot"),
        ("alt+shift+/", "Rotate tiles on monitor"),
        ("alt+shift+n", "Focus next monitor"),
        ("alt+shift+space", "Toggle float on focused tile"),
        ("alt+ctrl+space", "Float & remember app rule"),
        ("alt+shift+f", "Toggle fullscreen / monocle"),
        ("alt+/", "Flip root split axis"),
        ("alt+-", "Shrink focused tile"),
        ("alt+=", "Grow focused tile"),
        ("alt+shift+b", "Balance focused split"),
        ("alt+shift+r", "Retile all monitors"),
        ("alt+shift+p", "Pause / resume auto-reframing"),
        ("alt+shift+m", "Switch Dwindle / Columns"),
        ("ctrl+alt+s", "Toggle SpaceWin tray panel"),
    ];

    for (key, desc) in ordered_keys {
        if resolved.contains_key(*key) {
            rows.push((format_chord(key), (*desc).to_owned()));
        }
    }

    // Include any custom user bindings not covered above.
    for (chord, cmd) in &resolved {
        let lower = chord.to_ascii_lowercase();
        if (has_hjkl_focus && matches!(lower.as_str(), "alt+h" | "alt+j" | "alt+k" | "alt+l"))
            || (has_hjkl_move
                && matches!(
                    lower.as_str(),
                    "alt+shift+h" | "alt+shift+j" | "alt+shift+k" | "alt+shift+l"
                ))
            || ordered_keys.iter().any(|(k, _)| *k == lower)
        {
            continue;
        }
        rows.push((format_chord(chord), cmd.clone()));
    }
    rows
}

fn format_chord(raw: &str) -> String {
    raw.split('+')
        .map(|part| match part.trim().to_ascii_lowercase().as_str() {
            "alt" => "Alt".to_owned(),
            "ctrl" | "control" => "Ctrl".to_owned(),
            "shift" => "Shift".to_owned(),
            "win" | "super" => "Win".to_owned(),
            "space" => "Space".to_owned(),
            other if other.len() == 1 => other.to_ascii_uppercase(),
            other => {
                let mut ch = other.chars();
                match ch.next() {
                    Some(first) => format!("{}{}", first.to_ascii_uppercase(), ch.as_str()),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

pub(crate) fn display_short_name(d: &DisplayInfo) -> &str {
    if d.friendly_name.is_empty() || d.friendly_name.starts_with(r"\\.\") {
        if d.is_builtin {
            "Built-in Display"
        } else {
            d.gdi_name.as_str()
        }
    } else {
        d.friendly_name.as_str()
    }
}

pub(crate) fn find_display_by_query<'a>(displays: &'a [DisplayInfo], query: &str) -> Option<&'a DisplayInfo> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    displays.iter().find(|d| {
        d.friendly_name.to_ascii_lowercase().contains(&needle)
            || d.id.to_ascii_lowercase().contains(&needle)
            || d.gdi_name.to_ascii_lowercase().contains(&needle)
            || (d.is_builtin
                && matches!(
                    needle.as_str(),
                    "built-in" | "builtin" | "built-in display" | "internal"
                ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_move_cooldown_limits_reconciles_per_window() {
        let t0 = Instant::now();
        assert!(external_move_due(None, t0));
        let soon = t0 + Duration::from_millis(500);
        assert!(!external_move_due(Some(t0), soon));
        assert!(external_move_due(Some(t0), t0 + EXTERNAL_MOVE_COOLDOWN));
    }

    fn test_display(id: &str, x: i32, dpi: u32) -> DisplayInfo {
        DisplayInfo {
            id: id.into(),
            friendly_name: id.into(),
            gdi_name: format!("\\\\.\\{id}"),
            hmonitor: 1,
            bounds: Rect::new(x, 0, 1920, 1080),
            work_area: Rect::new(x, 0, 1920, 1040),
            dpi,
            is_primary: x == 0,
            is_builtin: false,
            is_virtual: false,
        }
    }

    #[test]
    fn unchanged_displays_keep_learned_minimums() {
        let prev = vec![test_display("A", 0, 96), test_display("B", 1920, 144)];
        let mut next = prev.clone();
        // A WM_SETTINGCHANGE-driven refresh may hand back new HMONITORs and GDI names.
        next[0].hmonitor = 7;
        next[1].gdi_name = "\\\\.\\DISPLAY9".into();
        assert!(!display_geometry_changed(&prev, &next));
        assert!(monitors_with_stale_minimums(&prev, &next).is_empty());
    }

    #[test]
    fn work_area_change_keeps_minimums_but_counts_as_change() {
        let prev = vec![test_display("A", 0, 96)];
        let mut next = prev.clone();
        next[0].work_area = Rect::new(0, 0, 1920, 1080);
        assert!(display_geometry_changed(&prev, &next));
        assert!(monitors_with_stale_minimums(&prev, &next).is_empty());
    }

    #[test]
    fn dpi_change_or_removal_invalidates_only_that_monitor() {
        let prev = vec![
            test_display("A", 0, 96),
            test_display("B", 1920, 96),
            test_display("C", 3840, 96),
        ];
        let next = vec![test_display("A", 0, 96), test_display("B", 1920, 144)];
        assert!(display_geometry_changed(&prev, &next));
        let stale = monitors_with_stale_minimums(&prev, &next);
        assert_eq!(stale.len(), 2);
        assert!(stale.contains("B") && stale.contains("C"));
    }

    #[test]
    fn prune_slot_maps_drops_windows_that_left_every_tree() {
        let mut h2s: HashMap<u32, SlotId> = [(1, SlotId(10)), (2, SlotId(20)), (3, SlotId(30))]
            .into_iter()
            .collect();
        let mut s2h: HashMap<SlotId, u32> = h2s.iter().map(|(&h, &s)| (s, h)).collect();
        // Window 2 was floated (or minimised, skipped, moved to an ignored monitor).
        let tiled_now: HashSet<u32> = [1, 3].into_iter().collect();
        let dropped = prune_slot_maps(&mut h2s, &mut s2h, |h| tiled_now.contains(&h));
        assert_eq!(dropped, vec![2]);
        assert!(!h2s.contains_key(&2));
        assert!(!s2h.contains_key(&SlotId(20)));
        assert_eq!(h2s.len(), 2);
        assert_eq!(s2h.get(&SlotId(30)), Some(&3));
    }

    #[test]
    fn paused_engine_ignores_pending_reconcile_and_settle_deadlines() {
        let past = Instant::now() - Duration::from_millis(500);
        // A topology change or display wake while paused leaves these in the past.
        assert_eq!(
            earliest_engine_deadline(true, Some(past), Some(past), Some(past), None),
            None
        );
    }

    #[test]
    fn paused_engine_still_flushes_session_save() {
        let past = Instant::now() - Duration::from_millis(500);
        let save = Instant::now() + SESSION_SAVE_DEBOUNCE;
        assert_eq!(
            earliest_engine_deadline(true, Some(past), Some(past), Some(past), Some(save)),
            Some(save)
        );
    }

    #[test]
    fn running_engine_wakes_for_earliest_deadline() {
        let now = Instant::now();
        let reconcile = now + RECONCILE_DEBOUNCE;
        let settle = now + DISPLAY_SETTLE_DEBOUNCE;
        let save = now + SESSION_SAVE_DEBOUNCE;
        assert_eq!(
            earliest_engine_deadline(false, Some(settle), None, Some(settle), Some(save)),
            Some(settle)
        );
        assert_eq!(
            earliest_engine_deadline(false, Some(settle), Some(reconcile), None, Some(save)),
            Some(reconcile)
        );
        assert_eq!(
            earliest_engine_deadline(false, None, None, None, None),
            None
        );
    }

    #[test]
    fn agents_may_only_target_tileable_or_rule_floated_windows() {
        assert!(agent_actionable_eligibility(&WindowEligibility::Tileable));
        assert!(agent_actionable_eligibility(&WindowEligibility::RuleFloat));
        assert!(!agent_actionable_eligibility(
            &WindowEligibility::RuleIgnore
        ));
        assert!(!agent_actionable_eligibility(
            &WindowEligibility::Fullscreen
        ));
        assert!(!agent_actionable_eligibility(
            &WindowEligibility::StyleFiltered {
                reason: "owned-popup".into()
            }
        ));
    }

    #[test]
    fn null_and_stale_handles_are_not_foreign_top_level_windows() {
        assert!(!is_foreign_top_level_window(0));
        assert!(!is_foreign_top_level_window(0x7FFF_FFF0));
    }
}
