//! SpaceWin auto-reframing engine: per-monitor Dwindle/Columns trees, learned min-size
//! arbitration, live drag-to-reorder/nest/edge-dock previews, and edge-seam resizing.

use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::Serialize;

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
    restore_window_frame, warp_cursor,
};
use crate::win32::displays::{DisplayInfo, display_at_point, enumerate_displays};
use crate::win32::events::{WinEventKind, set_dragging_hint};
use crate::win32::hud::{HudGlyph, HudTone};
use crate::win32::preview::PreviewOverlay;
use crate::win32::window::{
    ProcessCache, WindowEligibility, WindowInfo, get_extended_frame_bounds, get_window_rect,
    hwnd_from_u32, inspect_single_window, is_any_fullscreen_active, is_own_process_hwnd,
    is_shell_hwnd, snapshot_windows_cached,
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
    access_denied_hwnds: HashSet<u32>,
    original_frames: HashMap<u32, Rect>,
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
            access_denied_hwnds: HashSet::new(),
            original_frames: HashMap::new(),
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
        for (mon_id, saved_mon) in saved.monitors {
            let mut slot_remap: HashMap<SlotId, SlotId> = HashMap::new();
            let mut matched_slots: Vec<SlotId> = Vec::new();
            for s in &saved_mon.slots {
                if let Some(w) = live_by_hwnd.get(&s.sig.hwnd)
                    && s.sig.matches_live(w.hwnd, &w.exe, w.launched_at)
                {
                    let new_slot = self.ensure_slot(w.hwnd, &mon_id);
                    slot_remap.insert(SlotId(s.slot_id), new_slot);
                    matched_slots.push(new_slot);
                }
            }
            if !matched_slots.is_empty() {
                let mut tree = saved_mon.tree;
                tree.remap_slots(&slot_remap);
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
        self.hwnd_to_slot.len()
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
        let mut earliest: Option<Instant> = None;
        for candidate in [
            self.reconcile_due,
            self.settle_due,
            self.display_settle_until,
            self.session_save_due,
        ]
        .into_iter()
        .flatten()
        {
            earliest = Some(match earliest {
                Some(prev) if prev <= candidate => prev,
                _ => candidate,
            });
        }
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
                        let fs = is_any_fullscreen_active(&self.displays);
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
                    } else if !self.paused
                        && !in_self_apply
                        && self.active_gesture.is_none()
                        && self.hwnd_to_slot.contains_key(&hwnd)
                        && crate::win32::apply::left_mouse_down()
                    {
                        // Fallback for custom-chrome (Electron/Chromium) drags that resize/move
                        // before or without firing MoveSizeStart.
                        self.begin_gesture(hwnd, preview);
                        self.update_gesture_kind(hwnd);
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

        self.displays = next;
        // Clear learned minimums on display/DPI topology changes so stale scaling caps never stick.
        self.minimum_sizes.clear();
        sw_log!(
            "refreshed display topology: {} display(s)",
            self.displays.len()
        );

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
        self.access_denied_hwnds.remove(&hwnd);
        self.original_frames.remove(&hwnd);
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

        if self.config.settings.auto_pause_fullscreen && is_any_fullscreen_active(&self.displays) {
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
            if win.eligibility != WindowEligibility::Tileable {
                continue;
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
                    state_mutated = true;
                }
                self.home_monitor
                    .entry(win.hwnd)
                    .or_insert_with(|| mon_id.to_owned());
                bucket.push(win);
            }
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
        let (Some(&slot), Some(mon_id)) =
            (self.hwnd_to_slot.get(&hwnd), self.hwnd_to_monitor.get(&hwnd))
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
                self.config.settings.layout = next;
                for mon in self.monitors.values_mut() {
                    mon.monocle_hwnd = None;
                    mon.shown_tree = None;
                }
                if !self.paused {
                    self.reconcile_all(true);
                }
                let _ = config::save_settings(&config::config_path(), &self.config.settings);
                CommandReply::ok(format!("layout set to {}", next.as_str())).with_hud(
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
                    session::clear_session();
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
        let data = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "paused": self.paused,
            "fullscreen_suppressed": self.fullscreen_suppressed,
            "layout": self.config.settings.layout.as_str(),
            "displays": self.displays.len(),
            "tiled_windows": self.hwnd_to_slot.len(),
            "manual_floats": self.manual_floats.len(),
            "learned_minimums": self.minimum_sizes.len(),
            "uipi_skipped": self.access_denied_hwnds.len(),
            "proc_cache_entries": self.proc_cache.len(),
            "show_hud": self.config.settings.show_hud,
            "monitor_overrides": self.config.monitors.len(),
            "config_path": config::config_path(),
            "session_path": config::session_path(),
        });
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
            self.hwnd_to_slot.get(&fg),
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
            self.hwnd_to_slot.get(&fg),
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
            self.hwnd_to_slot.get(&fg),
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
            self.hwnd_to_slot.get(&fg),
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
            self.hwnd_to_slot.get(&fg),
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
            if let Some(&orig) = self.original_frames.get(&hwnd) {
                let _ = restore_window_frame(hwnd, orig);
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
        if let Some(&orig) = self.original_frames.get(&hwnd) {
            let _ = restore_window_frame(hwnd, orig);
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
        let snapshot: Vec<(u32, Rect)> = self.original_frames.iter().map(|(&h, &r)| (h, r)).collect();
        for (hwnd, orig) in snapshot {
            let safe = crate::core::geometry::onto_displays(orig, &displays, fallback);
            if matches!(
                restore_window_frame(hwnd, safe),
                ApplyOutcome::Applied | ApplyOutcome::Constrained { .. }
            ) {
                restored += 1;
            }
        }
        restored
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
            let is_tiled = self.hwnd_to_slot.contains_key(&w.hwnd);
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
            tiled_count: self.hwnd_to_slot.len(),
            manual_float_count: self.manual_floats.len(),
            user_rule_count: self.config.rules.len(),
            user_rules,
            hotkey_count,
            hotkey_conflicts,
            hotkey_warnings,
            config_error,
            displays: displays_out,
            windows: windows_out,
            hotkeys,
            status_notice,
        }
    }

    pub fn toggle_show_hud(&mut self) -> String {
        self.config.settings.show_hud = !self.config.settings.show_hud;
        let state = if self.config.settings.show_hud { "on" } else { "off" };
        self.persist_settings_notice(format!("Action HUD: {state}"))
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

    fn persist_settings_notice(&self, ok_msg: String) -> String {
        let path = config::config_path();
        if let Err(err) = config::save_settings(&path, &self.config.settings) {
            sw_log!("failed to persist config.toml: {err}");
            return format!("{ok_msg} (save failed)");
        }
        ok_msg
    }

    pub fn set_layout_and_persist(&mut self, mode: LayoutMode) -> String {
        self.config.settings.layout = mode;
        for mon in self.monitors.values_mut() {
            mon.monocle_hwnd = None;
            mon.shown_tree = None;
        }
        if !self.paused {
            self.reconcile_all(true);
        }
        self.persist_settings_notice(format!("Layout: {}", mode.as_str()))
    }

    pub fn adjust_inner_gap(&mut self, delta: i32) -> String {
        let next = (self.config.settings.gaps.inner + delta).clamp(0, 48);
        self.config.settings.gaps.inner = next;
        if !self.paused {
            self.reconcile_all(true);
        }
        self.persist_settings_notice(format!("Inner gap: {next} px"))
    }

    pub fn adjust_outer_gap(&mut self, delta: i32) -> String {
        let next = (self.config.settings.gaps.outer + delta).clamp(0, 48);
        self.config.settings.gaps.outer = next;
        if !self.paused {
            self.reconcile_all(true);
        }
        self.persist_settings_notice(format!("Outer gap: {next} px"))
    }

    pub fn set_single_window_max_width(&mut self, width: i32) -> String {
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
        self.persist_settings_notice(label)
    }

    pub fn toggle_auto_pause_fullscreen(&mut self) -> String {
        self.config.settings.auto_pause_fullscreen = !self.config.settings.auto_pause_fullscreen;
        if !self.config.settings.auto_pause_fullscreen {
            self.fullscreen_suppressed = false;
        }
        let state = if self.config.settings.auto_pause_fullscreen {
            "on"
        } else {
            "off"
        };
        self.persist_settings_notice(format!("Auto-pause games: {state}"))
    }

    pub fn toggle_restore_on_quit(&mut self) -> String {
        self.config.settings.restore_on_quit = !self.config.settings.restore_on_quit;
        let state = if self.config.settings.restore_on_quit {
            "on"
        } else {
            "off"
        };
        self.persist_settings_notice(format!("Restore on quit: {state}"))
    }

    pub fn toggle_focus_follows_mouse(&mut self) -> String {
        self.config.settings.focus_follows_mouse = !self.config.settings.focus_follows_mouse;
        let state = if self.config.settings.focus_follows_mouse {
            "on"
        } else {
            "off"
        };
        self.persist_settings_notice(format!("Focus follows mouse: {state}"))
    }

    pub fn focus_specific_hwnd(&mut self, hwnd: u32) -> String {
        if focus_window(hwnd) {
            self.last_focused_hwnd = Some(hwnd);
            "Focused window".to_owned()
        } else {
            "Could not focus window".to_owned()
        }
    }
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

fn find_display_by_query<'a>(displays: &'a [DisplayInfo], query: &str) -> Option<&'a DisplayInfo> {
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
