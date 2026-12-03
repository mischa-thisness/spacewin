//! SpaceWin auto-reframing engine: per-monitor Dwindle/Columns trees, learned min-size
//! arbitration, live drag-to-reorder/nest/edge-dock previews, and edge-seam resizing.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::{self, Config, HudPosition, MouseFollowsFocus, RuleAction};
use crate::core::drag::{
    DragMonitorView, DragTileView, DropTarget, PointerBounds, preview_rect_for_target,
    resolve_drop_target,
};
use crate::core::navigation::{self, NavTile};
use crate::core::window_overlay::{OverlayAction, OverlayCardModel};
use crate::core::workspaces::{
    WorkspaceMode, default_workspace_for_monitor_index, normalize_workspace_id,
    owner_monitor_index, parse_workspace_id, step_workspace, workspace_key_label,
    workspaces_for_monitor_index,
};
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
    is_window_alive, minimize_window, park_workspace_window, restore_window_frame,
    set_window_topmost, summon_scratchpad_window, unpark_workspace_window, warp_cursor,
};
use crate::win32::displays::{DisplayInfo, display_at_point, enumerate_displays};
use crate::win32::events::{WinEventKind, set_dragging_hint};
use crate::win32::hud::{HudGlyph, HudTone};
use crate::win32::preview::PreviewOverlay;
use crate::win32::tray::{NormalizedTile, TrayVisual};
use crate::win32::virtual_desktop::{DEFAULT_DESKTOP_ID, VirtualDesktopClient};
use crate::win32::window::{
    ProcessCache, WindowEligibility, WindowInfo, get_extended_frame_bounds, get_window_rect,
    hwnd_from_u32, inspect_single_window, is_any_fullscreen_active, is_own_process_hwnd,
    is_shell_hwnd, snapshot_windows_cached,
};
use crate::window_memory::{
    RememberedWindow, WindowMemory, load_window_memory, normalize_app_key, save_window_memory,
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

#[derive(Clone, Debug, Default)]
struct InactiveWorkspaceState {
    monitor: MonitorState,
    hwnd_to_slot: HashMap<u32, SlotId>,
    slot_to_hwnd: HashMap<SlotId, u32>,
    floated_hwnds: HashSet<u32>,
    last_focused_hwnd: Option<u32>,
}

#[derive(Clone, Debug, Default)]
struct DesktopSnapshot {
    monitors: HashMap<String, MonitorState>,
    hwnd_to_slot: HashMap<u32, SlotId>,
    slot_to_hwnd: HashMap<SlotId, u32>,
    hwnd_to_monitor: HashMap<u32, String>,
    active_workspaces: HashMap<String, u8>,
    previous_workspaces: HashMap<String, u8>,
    inactive_workspaces: HashMap<(String, u8), InactiveWorkspaceState>,
    parked_workspace_hwnds: HashMap<u32, (String, u8)>,
    last_focused_hwnd: Option<u32>,
}

#[derive(Clone, Debug)]
struct ScratchpadEntry {
    hwnd: u32,
    remembered_size: Option<(i32, i32)>,
    shown: bool,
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
    pub active_workspace: u8,
    pub workspaces: Vec<u8>,
    pub occupied_workspaces: Vec<u8>,
    pub tiles: Vec<NormalizedTile>,
}

#[derive(Clone, Debug)]
pub struct FlyoutWindowEntry {
    pub hwnd: u32,
    pub exe: String,
    pub title: String,
    pub monitor_name: String,
    pub floated: bool,
    pub pinned: bool,
    pub focused: bool,
}

#[derive(Clone, Debug)]
pub struct FlyoutSnapshot {
    pub version: &'static str,
    pub paused: bool,
    pub fullscreen_suppressed: bool,
    pub builtin_paused: bool,
    pub layout: LayoutMode,
    pub gaps_inner: i32,
    pub gaps_outer: i32,
    pub single_window_max_width: i32,
    pub auto_pause_fullscreen: bool,
    pub pause_on_builtin_display: bool,
    pub workspace_mode: WorkspaceMode,
    pub window_memory: bool,
    pub window_memory_apps: usize,
    pub window_overlay: bool,
    pub virtual_desktop_index: usize,
    pub virtual_desktop_count: usize,
    pub restore_on_quit: bool,
    pub focus_follows_mouse: bool,
    pub mouse_follows_focus: MouseFollowsFocus,
    pub recent_focus: bool,
    pub show_hud: bool,
    pub hud_position: HudPosition,
    pub tiled_count: usize,
    pub manual_float_count: usize,
    pub pinned_count: usize,
    pub scratchpad_count: usize,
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
    pinned_hwnds: HashSet<u32>,
    scratchpad: Vec<ScratchpadEntry>,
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
    previous_focused_hwnd: Option<u32>,
    focus_recency: HashMap<u32, usize>,
    focus_seq: usize,
    fullscreen_suppressed: bool,
    builtin_paused: bool,
    last_hover_hwnd: Option<u32>,
    virtual_desktops: VirtualDesktopClient,
    active_virtual_desktop: String,
    virtual_desktop_snapshots: HashMap<String, DesktopSnapshot>,
    active_workspaces: HashMap<String, u8>,
    previous_workspaces: HashMap<String, u8>,
    inactive_workspaces: HashMap<(String, u8), InactiveWorkspaceState>,
    parked_workspace_hwnds: HashMap<u32, (String, u8)>,
    window_memory: WindowMemory,
    window_memory_dirty: bool,
    claimed_memory_indices: HashMap<String, BTreeSet<usize>>,
}

impl Engine {
    #[must_use]
    pub fn new(config: Config, start_paused: bool) -> Self {
        let displays = enumerate_displays();
        let virtual_desktops = VirtualDesktopClient::new();
        let window_memory = load_window_memory(&config::window_memory_path());
        sw_log!(
            "SpaceWin engine initialized: {} display(s), layout={}, workspaces={}, vd_com={}, mem_apps={}, start_paused={}",
            displays.len(),
            config.settings.layout,
            config.settings.workspace_mode.as_str(),
            virtual_desktops.is_available(),
            window_memory.app_count(),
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
            pinned_hwnds: HashSet::new(),
            scratchpad: Vec::new(),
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
            previous_focused_hwnd: None,
            focus_recency: HashMap::new(),
            focus_seq: 0,
            fullscreen_suppressed: false,
            builtin_paused: false,
            last_hover_hwnd: None,
            virtual_desktops,
            active_virtual_desktop: DEFAULT_DESKTOP_ID.to_owned(),
            virtual_desktop_snapshots: HashMap::new(),
            active_workspaces: HashMap::new(),
            previous_workspaces: HashMap::new(),
            inactive_workspaces: HashMap::new(),
            parked_workspace_hwnds: HashMap::new(),
            window_memory,
            window_memory_dirty: false,
            claimed_memory_indices: HashMap::new(),
        };
        engine.ensure_default_active_workspaces();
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
        if self.window_memory_dirty {
            self.window_memory_dirty = false;
            if let Err(err) = save_window_memory(&config::window_memory_path(), &self.window_memory)
            {
                sw_log!("window-memory save warning: {err}");
            }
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

    #[must_use]
    pub fn scratchpad_count(&self) -> usize {
        self.scratchpad.len()
    }

    #[must_use]
    fn is_in_scratchpad(&self, hwnd: u32) -> bool {
        self.scratchpad.iter().any(|e| e.hwnd == hwnd)
    }

    fn record_focus(&mut self, hwnd: u32) {
        if self.last_focused_hwnd != Some(hwnd) {
            if let Some(prev) = self.last_focused_hwnd {
                self.previous_focused_hwnd = Some(prev);
            }
            self.last_focused_hwnd = Some(hwnd);
        }
        self.focus_seq = self.focus_seq.saturating_add(1);
        self.focus_recency.insert(hwnd, self.focus_seq);
        if let (Some(&slot), Some(mon_id)) =
            (self.hwnd_to_slot.get(&hwnd), self.hwnd_to_monitor.get(&hwnd))
            && let Some(mon) = self.monitors.get_mut(mon_id)
        {
            mon.last_focused_slot = Some(slot);
            if mon.monocle_hwnd.is_some() {
                mon.monocle_hwnd = Some(hwnd);
            }
        }
    }

    /// True when `pause_on_builtin_display` is on and all connected non-virtual monitors are built-in.
    #[must_use]
    fn is_builtin_only_topology(&self) -> bool {
        let physical: Vec<&DisplayInfo> = self.displays.iter().filter(|d| !d.is_virtual).collect();
        !physical.is_empty() && physical.iter().all(|d| d.is_builtin)
    }

    /// Compute normalized `0..=1000` miniature tile geometry for `mon_id` (matching macOS Spaceman).
    #[must_use]
    fn normalized_tiles_for_monitor(&self, mon_id: &str) -> Vec<NormalizedTile> {
        let Some(display) = self.displays.iter().find(|d| d.id == mon_id) else {
            return Vec::new();
        };
        let Some(mon) = self.monitors.get(mon_id) else {
            return Vec::new();
        };
        if mon.tree.is_empty() {
            return Vec::new();
        }
        let spacing = self
            .config
            .spacing_for_monitor(&display.friendly_name, &display.id, display.is_builtin)
            .scaled(display.scale());
        let usable = spacing.usable(display.work_area);
        let canvas = spacing.canvas(usable);
        if canvas.width <= 0 || canvas.height <= 0 {
            return Vec::new();
        }
        let active_tree = mon.shown_tree.as_ref().unwrap_or(&mon.tree);
        let cells = active_tree.placements(canvas);
        let focused_hwnd = self.target_hwnd();
        let mut tiles = Vec::with_capacity(cells.len());
        for (slot, rect) in cells {
            let nx = (((i64::from(rect.x - canvas.x) * 1000) / i64::from(canvas.width))
                .clamp(0, 1000)) as u16;
            let ny = (((i64::from(rect.y - canvas.y) * 1000) / i64::from(canvas.height))
                .clamp(0, 1000)) as u16;
            let nw = (((i64::from(rect.width) * 1000) / i64::from(canvas.width))
                .clamp(1, 1000)) as u16;
            let nh = (((i64::from(rect.height) * 1000) / i64::from(canvas.height))
                .clamp(1, 1000)) as u16;
            let focused = self
                .slot_to_hwnd
                .get(&slot)
                .is_some_and(|&h| focused_hwnd == Some(h));
            tiles.push(NormalizedTile {
                x: nx,
                y: ny,
                w: nw,
                h: nh,
                focused,
            });
        }
        tiles
    }

    /// Build the live Spaceman-matched visual snapshot for the Windows system tray icon.
    #[must_use]
    pub fn tray_visual(&self) -> TrayVisual {
        let active_mon = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h))
            .and_then(|id| self.displays.iter().find(|d| &d.id == id))
            .or_else(|| {
                self.displays
                    .iter()
                    .find(|d| self.monitors.get(&d.id).is_some_and(|m| !m.tree.is_empty()))
            })
            .or_else(|| self.displays.first());

        let (monocle, portrait, layout, tiles, active_workspace) = match active_mon {
            Some(d) => {
                let mon = self.monitors.get(&d.id);
                let monocle = mon.is_some_and(|m| m.monocle_hwnd.is_some());
                let portrait = d.work_area.height > d.work_area.width;
                let layout = self
                    .config
                    .layout_for_monitor(&d.friendly_name, &d.id, d.is_builtin);
                let tiles = self.normalized_tiles_for_monitor(&d.id);
                let ws = self.active_workspace_for(&d.id);
                (monocle, portrait, layout, tiles, ws)
            }
            None => (false, false, self.config.settings.layout, Vec::new(), 1),
        };
        let (vd_idx, vd_cnt) = self
            .virtual_desktops
            .desktop_ordinal(&self.active_virtual_desktop);

        TrayVisual {
            paused: self.paused,
            fullscreen_suppressed: self.fullscreen_suppressed,
            builtin_paused: self.builtin_paused,
            monocle,
            portrait,
            layout,
            tiled_count: self.hwnd_to_slot.len(),
            scratchpad_count: self.scratchpad.len(),
            active_workspace,
            workspaces_enabled: self.config.settings.workspace_mode.is_enabled(),
            virtual_desktop_index: vd_idx,
            virtual_desktop_count: vd_cnt,
            tiles,
        }
    }

    /// Live miniature layout glyph for the transient Action HUD capsule.
    #[must_use]
    pub fn hud_layout_glyph(&self) -> HudGlyph {
        let v = self.tray_visual();
        let paused = v.is_paused_visual();
        HudGlyph::LiveLayout {
            tiles: v.tiles,
            monocle: v.monocle,
            paused,
        }
    }

    fn maybe_warp_pointer(
        &self,
        target_rect: Rect,
        source_mon_id: Option<&str>,
        target_mon_id: Option<&str>,
    ) {
        match self.config.settings.mouse_follows_focus {
            MouseFollowsFocus::Off => {}
            MouseFollowsFocus::Display => {
                if source_mon_id.is_some() && source_mon_id == target_mon_id {
                    return;
                }
                if cursor_pos().is_some_and(|(cx, cy)| target_rect.contains(cx, cy)) {
                    return;
                }
                let c = target_rect.center();
                warp_cursor(c.0, c.1);
            }
            MouseFollowsFocus::Window => {
                if cursor_pos().is_some_and(|(cx, cy)| target_rect.contains(cx, cy)) {
                    return;
                }
                let c = target_rect.center();
                warp_cursor(c.0, c.1);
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
                        if !in_self_apply
                            && !self.paused
                            && let Some((mon_id, ws)) = self.parked_workspace_hwnds.get(&hwnd).cloned()
                            && self.active_workspace_for(&mon_id) != ws
                        {
                            let _ = self.switch_monitor_workspace(&mon_id, ws, Some(hwnd));
                        }
                        self.record_focus(hwnd);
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
                WinEventKind::MinimizeEnd(hwnd) => {
                    if !in_self_apply
                        && !self.paused
                        && let Some((mon_id, ws)) = self.parked_workspace_hwnds.get(&hwnd).cloned()
                        && self.active_workspace_for(&mon_id) != ws
                    {
                        let _ = self.switch_monitor_workspace(&mon_id, ws, Some(hwnd));
                    } else if !self.paused && self.active_gesture.is_none() {
                        self.schedule_reconcile(RECONCILE_DEBOUNCE);
                    }
                }
                WinEventKind::MinimizeStart(hwnd) => {
                    if !in_self_apply
                        && !self.parked_workspace_hwnds.contains_key(&hwnd)
                        && !self.paused
                        && self.active_gesture.is_none()
                    {
                        self.schedule_reconcile(RECONCILE_DEBOUNCE);
                    }
                }
                WinEventKind::Show(_)
                | WinEventKind::Hide(_)
                | WinEventKind::Destroy(_)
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
        self.pinned_hwnds.remove(&hwnd);
        self.scratchpad.retain(|e| e.hwnd != hwnd);
        self.focus_recency.remove(&hwnd);
        if self.previous_focused_hwnd == Some(hwnd) {
            self.previous_focused_hwnd = None;
        }
        self.access_denied_hwnds.remove(&hwnd);
        self.original_frames.remove(&hwnd);
        self.minimum_sizes.remove(&hwnd);
        self.home_monitor.remove(&hwnd);
        self.routed_hwnds.remove(&hwnd);
        self.window_sigs.remove(&hwnd);
        self.window_first_seen.remove(&hwnd);
        if let Some((parked_mon, parked_ws)) = self.parked_workspace_hwnds.remove(&hwnd)
            && let Some(inactive) = self.inactive_workspaces.get_mut(&(parked_mon, parked_ws))
        {
            if let Some(slot) = inactive.hwnd_to_slot.remove(&hwnd) {
                inactive.slot_to_hwnd.remove(&slot);
                remove_slot_from_tree(&mut inactive.monitor.tree, slot, self.config.settings.layout);
            }
            inactive.floated_hwnds.remove(&hwnd);
            inactive.monitor.last_placements.remove(&hwnd);
            if inactive.last_focused_hwnd == Some(hwnd) {
                inactive.last_focused_hwnd = None;
            }
        }
        if let Some(slot) = self.hwnd_to_slot.remove(&hwnd) {
            self.slot_to_hwnd.remove(&slot);
        }
        if let Some(mon_id) = self.hwnd_to_monitor.remove(&hwnd)
            && let Some(mon) = self.monitors.get_mut(&mon_id)
        {
            if mon.monocle_hwnd == Some(hwnd) {
                // Keep Fullscreen Layout active if other tiles remain on this monitor!
                let replacement = mon
                    .tree
                    .slots()
                    .into_iter()
                    .filter_map(|s| self.slot_to_hwnd.get(&s).copied())
                    .find(|&h| h != hwnd);
                mon.monocle_hwnd = replacement;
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

        if self.config.settings.pause_on_builtin_display && self.is_builtin_only_topology() {
            if !self.builtin_paused {
                sw_log!("built-in display only; auto-pausing tiling until external display connects");
                self.builtin_paused = true;
            }
            return;
        }
        if self.builtin_paused {
            sw_log!("external display connected; resuming from built-in pause");
            self.builtin_paused = false;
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

        let raw_windows = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let now = Instant::now();

        // 1. Native Windows 11 Virtual Desktop sync via documented IVirtualDesktopManager COM.
        self.sync_native_virtual_desktop(&raw_windows);
        self.prune_dead_parked_windows();

        // Filter strictly to windows on the active native Windows 11 Virtual Desktop and not parked
        // on an inactive numbered workspace.
        let windows: Vec<WindowInfo> = raw_windows
            .into_iter()
            .filter(|w| {
                self.virtual_desktops.is_window_on_current_desktop(w.hwnd)
                    && !self.parked_workspace_hwnds.contains_key(&w.hwnd)
            })
            .collect();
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

        // One-time app routing (`[[rules]] monitor/workspace`) + Cross-relaunch Window Memory recall.
        let mut routed_any = false;
        let mut parked_new_hwnds: HashSet<u32> = HashSet::new();
        let active_displays_clone = self.displays.clone();
        for win in &windows {
            if self.routed_hwnds.contains(&win.hwnd) {
                continue;
            }
            if win.eligibility != WindowEligibility::Tileable
                && win.eligibility != WindowEligibility::RuleFloat
            {
                continue;
            }
            let explicit_mon = self
                .config
                .route_monitor_for(&win.exe, &win.class, &win.title, win.aumid.as_deref())
                .map(str::to_owned);
            let explicit_ws = self.config.route_workspace_for(
                &win.exe,
                &win.class,
                &win.title,
                win.aumid.as_deref(),
            );
            let explicit_rule = self
                .config
                .rule_for(&win.exe, &win.class, &win.title, win.aumid.as_deref());

            let mut target_mon_id: Option<String> = explicit_mon
                .as_deref()
                .and_then(|needle| find_display_by_query(&active_displays_clone, needle))
                .map(|d| d.id.clone());
            let mut target_ws: Option<u8> = explicit_ws;
            let mut recalled_float = false;
            let mut recalled_pin = false;
            let mut recalled_frame: Option<Rect> = None;

            // If no explicit routing rule claimed this window and it wasn't hydrated from session.json,
            // check durable cross-relaunch WindowMemory.
            if target_mon_id.is_none()
                && target_ws.is_none()
                && explicit_rule.is_none()
                && self.config.settings.window_memory
                && !self.original_frames.contains_key(&win.hwnd)
                && !self.manual_floats.contains(&win.hwnd)
                && let Some(app_key) = normalize_app_key(&win.exe, win.aumid.as_deref())
            {
                let claimed = self.claimed_memory_indices.entry(app_key.clone()).or_default();
                if let Some((idx, remembered)) = self.window_memory.match_window(
                    &app_key,
                    Some(&win.title),
                    win.visible_rect,
                    claimed,
                ) {
                    claimed.insert(idx);
                    if active_displays_clone.iter().any(|d| d.id == remembered.monitor_id) {
                        target_mon_id = Some(remembered.monitor_id.clone());
                    }
                    if self.config.settings.workspace_mode.is_enabled() {
                        target_ws = Some(remembered.workspace);
                    }
                    recalled_float = remembered.floating;
                    recalled_pin = remembered.pinned;
                    recalled_frame = Some(remembered.frame);
                    sw_log!(
                        "window-memory recall {} ({:#x}) -> ws={} float={} pin={}",
                        win.exe,
                        win.hwnd,
                        remembered.workspace,
                        remembered.floating,
                        remembered.pinned
                    );
                }
            }

            // Mark seen once so user manual drags/moves are never fought later.
            self.routed_hwnds.insert(win.hwnd);

            if recalled_pin {
                self.manual_floats.insert(win.hwnd);
                if self.pinned_hwnds.insert(win.hwnd) {
                    let _ = set_window_topmost(win.hwnd, true);
                }
            } else if recalled_float {
                self.manual_floats.insert(win.hwnd);
            }

            // Resolve monitor ownership if a workspace was specified without an explicit monitor.
            if target_mon_id.is_none()
                && let Some(ws) = target_ws
                && self.config.settings.workspace_mode.is_enabled()
            {
                let cur_mon = win.monitor_id.as_deref();
                target_mon_id = self.owner_monitor_id_for_workspace(ws, cur_mon);
            }

            // Move across monitor if destination differs from current monitor.
            if let Some(dest_id) = target_mon_id.as_deref()
                && let Some(dest) = active_displays_clone.iter().find(|d| d.id == dest_id)
                && win.monitor_id.as_deref() != Some(dest.id.as_str())
            {
                sw_log!(
                    "routing {} ({:#x}) -> {}",
                    win.exe,
                    win.hwnd,
                    display_short_name(dest)
                );
                let target_rect = if let Some(rf) = recalled_frame
                    && (recalled_float || recalled_pin)
                {
                    crate::core::geometry::onto_displays(rf, &[dest.work_area], dest.work_area)
                } else {
                    let spacing = self
                        .config
                        .spacing_for_monitor(&dest.friendly_name, &dest.id, dest.is_builtin)
                        .scaled(dest.scale());
                    spacing.single(spacing.usable(dest.work_area))
                };
                self.self_apply_until = Some(now + SELF_APPLY_GRACE);
                let res = apply_placements(&[(win.hwnd, target_rect)], dest.dpi, true, false);
                self.record_access_denied(&res);
                self.home_monitor.insert(win.hwnd, dest.id.clone());
                self.hwnd_to_monitor.insert(win.hwnd, dest.id.clone());
                routed_any = true;
            }

            // If routed to an inactive numbered workspace (and not pinned), park it cleanly there!
            if let Some(ws) = target_ws
                && self.config.settings.workspace_mode.is_enabled()
                && !self.pinned_hwnds.contains(&win.hwnd)
                && let Some(dest_mon) = target_mon_id
                    .as_deref()
                    .or(win.monitor_id.as_deref())
                    .map(str::to_owned)
                && self.active_workspace_for(&dest_mon) != ws
            {
                self.original_frames
                    .entry(win.hwnd)
                    .or_insert(win.visible_rect);
                self.park_hwnd_into_inactive_workspace(
                    win.hwnd,
                    &dest_mon,
                    ws,
                    self.manual_floats.contains(&win.hwnd),
                );
                parked_new_hwnds.insert(win.hwnd);
                routed_any = true;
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
            // Apply `[[rules]] action = "pin"` automatically on matching windows.
            if self
                .config
                .rule_for(&win.exe, &win.class, &win.title, win.aumid.as_deref())
                == Some(RuleAction::Pin)
                && self.pinned_hwnds.insert(win.hwnd)
            {
                let _ = set_window_topmost(win.hwnd, true);
            }
            if win.eligibility != WindowEligibility::Tileable {
                continue;
            }
            if self.manual_floats.contains(&win.hwnd)
                || self.pinned_hwnds.contains(&win.hwnd)
                || self.is_in_scratchpad(win.hwnd)
                || self.access_denied_hwnds.contains(&win.hwnd)
                || parked_new_hwnds.contains(&win.hwnd)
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
                // Preserve Fullscreen Layout if other tiled windows remain on this monitor (Spaceman parity).
                mon_state.monocle_hwnd = wins.first().map(|w| w.hwnd);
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
        if self.config.settings.window_memory {
            self.record_window_memory(&windows);
        }
        if state_mutated || self.window_memory_dirty {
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

        // Fullscreen / Monocle layout on this monitor (Spaceman parity):
        // Every tiled window on this monitor fills `spacing.single(usable)` stacked cleanly;
        // the focused/top monocle window stays raised on top while siblings remain full-size underneath.
        if let Some(mh) = mon_state.monocle_hwnd {
            let target = spacing.single(usable);
            let slots = mon_state.tree.slots();
            let mut monocle_placements = Vec::with_capacity(slots.len());
            mon_state.last_placements.clear();
            for slot in slots {
                if let Some(&h) = self.slot_to_hwnd.get(&slot) {
                    mon_state.last_placements.insert(h, target);
                    monocle_placements.push((h, target));
                }
            }
            if monocle_placements.is_empty() {
                mon_state.last_placements.insert(mh, target);
                monocle_placements.push((mh, target));
            }
            self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE);
            let res = apply_placements(&monocle_placements, display.dpi, force_exact, false);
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
                let glyph = self.hud_layout_glyph();
                CommandReply::ok("paused").with_hud(
                    "SpaceWin Paused",
                    Some("Auto-reframing off".into()),
                    HudTone::Amber,
                    glyph,
                )
            }
            "resume" => {
                self.paused = false;
                self.displays = enumerate_displays();
                self.reconcile_all(true);
                sw_log!("resumed via command");
                let glyph = self.hud_layout_glyph();
                CommandReply::ok("resumed").with_hud(
                    "SpaceWin Active",
                    Some(format!("{} tiles", self.tiled_count())),
                    HudTone::Green,
                    glyph,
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
                let glyph = self.hud_layout_glyph();
                CommandReply::ok("retiled all monitors").with_hud(
                    "Retiled All Monitors",
                    Some(format!("{} tiles", self.tiled_count())),
                    HudTone::Sky,
                    glyph,
                )
            }
            "restore" => {
                self.cleanup_pins_and_scratchpad();
                let count = self.restore_original_frames();
                self.paused = true;
                preview.hide();
                let glyph = self.hud_layout_glyph();
                CommandReply::ok(format!("restored {count} window(s) and paused")).with_hud(
                    "Restored Frames",
                    Some(format!("{count} window(s) · Paused")),
                    HudTone::Amber,
                    glyph,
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
                let glyph = self.hud_layout_glyph();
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
                    glyph,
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
            "focus-last" | "back-and-forth" => self.cmd_focus_last(),
            "flip-axis" => self.cmd_flip_axis(),
            "focus" => {
                let Some(arg) = parts.get(1) else {
                    return CommandReply::err("usage: focus <left|down|up|right|next|prev|last>");
                };
                match arg.to_ascii_lowercase().as_str() {
                    "next" => self.cmd_focus_cycle(false),
                    "prev" | "previous" => self.cmd_focus_cycle(true),
                    "last" | "back" => self.cmd_focus_last(),
                    other => match Direction::from_str(other) {
                        Ok(dir) => self.cmd_focus(dir),
                        Err(e) => CommandReply::err(e),
                    },
                }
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
            "pin" => self.cmd_toggle_pin(),
            "scratchpad" => {
                let sub = parts.get(1).copied().unwrap_or("toggle");
                match sub.to_ascii_lowercase().as_str() {
                    "toggle" | "show" => self.cmd_scratchpad_toggle(),
                    "mark" | "stash" => self.cmd_scratchpad_mark(),
                    other => CommandReply::err(format!("usage: scratchpad <toggle|mark> (got {other:?})")),
                }
            }
            "fullscreen" => self.cmd_toggle_fullscreen(),
            "workspace" | "ws" => {
                let sub = parts.get(1).copied().unwrap_or("list");
                match sub.to_ascii_lowercase().as_str() {
                    "list" | "status" => CommandReply {
                        ok: true,
                        message: "workspaces".into(),
                        data: Some(self.agent_workspaces_json()),
                        request_quit: false,
                        reload_hotkeys: false,
                        ui_command: None,
                        hud: None,
                    },
                    "switch" | "focus" => {
                        let Some(arg) = parts.get(2).copied() else {
                            return CommandReply::err("usage: workspace switch <1..10|next|prev|back-and-forth>");
                        };
                        self.cmd_workspace_switch_arg(arg)
                    }
                    "next" => self.cmd_workspace_step(true),
                    "prev" | "previous" => self.cmd_workspace_step(false),
                    "back-and-forth" | "last" => self.cmd_workspace_back_and_forth(),
                    "move" | "send" => {
                        let Some(arg) = parts.get(2).copied() else {
                            return CommandReply::err("usage: workspace move <1..10|next|prev> [--follow]");
                        };
                        let follow = parts.iter().any(|p| p.eq_ignore_ascii_case("--follow"))
                            || self.config.settings.workspace_move_follows;
                        let Some(hwnd) = self.target_hwnd() else {
                            return CommandReply::err("no focused window");
                        };
                        self.cmd_workspace_move_arg(hwnd, arg, follow)
                    }
                    other => self.cmd_workspace_switch_arg(other),
                }
            }
            "switch" => {
                let Some(arg) = parts.get(1).copied() else {
                    return CommandReply::err("usage: switch <1..10|next|prev|back-and-forth>");
                };
                self.cmd_workspace_switch_arg(arg)
            }
            "workspaces" => CommandReply {
                ok: true,
                message: "workspaces".into(),
                data: Some(self.agent_workspaces_json()),
                request_quit: false,
                reload_hotkeys: false,
                ui_command: None,
                hud: None,
            },
            "move-next-monitor" => {
                let Some(hwnd) = self.target_hwnd() else {
                    return CommandReply::err("no focused window");
                };
                self.cmd_move_next_monitor_hwnd(hwnd)
            }
            "memory" => {
                let sub = parts.get(1).copied().unwrap_or("status");
                match sub.to_ascii_lowercase().as_str() {
                    "clear" | "reset" => {
                        let msg = self.clear_window_memory();
                        CommandReply::ok(msg)
                    }
                    _ => CommandReply {
                        ok: true,
                        message: format!(
                            "{} remembered app(s), {} window(s)",
                            self.window_memory.app_count(),
                            self.window_memory.window_count()
                        ),
                        data: Some(serde_json::json!({
                            "ok": true,
                            "enabled": self.config.settings.window_memory,
                            "apps": self.window_memory.app_count(),
                            "windows": self.window_memory.window_count(),
                            "path": config::window_memory_path(),
                        })),
                        request_quit: false,
                        reload_hotkeys: false,
                        ui_command: None,
                        hud: None,
                    },
                }
            }
            "overlay-cards" => {
                let cards = self.overlay_cards_snapshot();
                CommandReply {
                    ok: true,
                    message: format!("{} overlay card(s)", cards.len()),
                    data: Some(serde_json::json!({
                        "ok": true,
                        "enabled": self.config.labs.window_overlay,
                        "cards": cards.len(),
                    })),
                    request_quit: false,
                    reload_hotkeys: false,
                    ui_command: None,
                    hud: None,
                }
            }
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
                self.cleanup_pins_and_scratchpad();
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
        let source_mon_id = self.hwnd_to_monitor.get(&fg).cloned();

        // Spaceman Fullscreen Layout parity: in Monocle mode all tiles share one frame,
        // so Left/Up step to the previous tile and Right/Down step to the next tile,
        // crossing to an adjacent display past either end!
        if let Some(mon_id) = source_mon_id.as_deref()
            && self
                .monitors
                .get(mon_id)
                .is_some_and(|m| m.monocle_hwnd.is_some())
        {
            let stacked_hwnds: Vec<u32> = self
                .monitors
                .get(mon_id)
                .map(|m| {
                    m.tree
                        .slots()
                        .into_iter()
                        .filter_map(|s| self.slot_to_hwnd.get(&s).copied())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(idx) = stacked_hwnds.iter().position(|&h| h == fg) {
                let target_idx = match dir {
                    Direction::Left | Direction::Up => idx.checked_sub(1),
                    Direction::Right | Direction::Down => {
                        (idx + 1 < stacked_hwnds.len()).then_some(idx + 1)
                    }
                };
                if let Some(next_i) = target_idx {
                    let next_hwnd = stacked_hwnds[next_i];
                    let _ = focus_window(next_hwnd);
                    self.record_focus(next_hwnd);
                    if let Some(rect) = self
                        .monitors
                        .get(mon_id)
                        .and_then(|m| m.last_placements.get(&next_hwnd).copied())
                    {
                        self.maybe_warp_pointer(rect, source_mon_id.as_deref(), Some(mon_id));
                    }
                    let glyph = self.hud_layout_glyph();
                    return CommandReply::ok(format!("focused {dir} in monocle")).with_hud(
                        format!("Monocle {}/{}", next_i + 1, stacked_hwnds.len()),
                        None,
                        HudTone::Violet,
                        glyph,
                    );
                }
            }
            // Past either end of monocle stack -> fall through to adjacent display!
            let mon_rects: Vec<(String, Rect)> = self
                .displays
                .iter()
                .filter(|d| !self.config.ignores_monitor(&d.friendly_name, &d.id, d.is_builtin))
                .map(|d| (d.id.clone(), d.bounds))
                .collect();
            if let Some(dest_id) = navigation::adjacent_monitor(&mon_rects, mon_id, dir) {
                let dest_id = dest_id.to_owned();
                let dest_hwnd = self.monitors.get(&dest_id).and_then(|m| {
                    m.last_focused_slot
                        .and_then(|s| self.slot_to_hwnd.get(&s).copied())
                        .or_else(|| {
                            m.tree
                                .slots()
                                .first()
                                .and_then(|s| self.slot_to_hwnd.get(s).copied())
                        })
                });
                if let Some(h) = dest_hwnd {
                    let _ = focus_window(h);
                    self.record_focus(h);
                    if let Some(d) = self.displays.iter().find(|d| d.id == dest_id) {
                        self.maybe_warp_pointer(d.work_area, source_mon_id.as_deref(), Some(&dest_id));
                    }
                    return CommandReply::ok(format!("focused {dir} across display"));
                }
            }
            return CommandReply::ok(format!("no tile {dir}"));
        }

        let tiles = self.build_nav_tiles();
        let recency = self.config.settings.recent_focus.then_some(&self.focus_recency);
        if let Some(hit) = navigation::target_with_recency(&tiles, fg, dir, recency) {
            let hwnd = hit.hwnd;
            let frame = hit.frame;
            let dest_mon_id = hit.monitor_id.clone();
            let _ = focus_window(hwnd);
            self.record_focus(hwnd);
            self.maybe_warp_pointer(frame, source_mon_id.as_deref(), Some(&dest_mon_id));
            return CommandReply::ok(format!("focused {dir}"));
        }
        CommandReply::ok(format!("no tile {dir}"))
    }

    /// Cycle focus forward/backward through all windows on the active monitor (tiles in stable
    /// tree order, then manual/pinned floats, wrapping — matching Spaceman `Option+\`` / `Option+Shift+\``).
    fn cmd_focus_cycle(&mut self, previous: bool) -> CommandReply {
        let Some(mon_id) = self.resolve_monitor_id(None) else {
            return CommandReply::err("no active monitor");
        };
        let source_mon_id = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h).cloned());
        let mut ring: Vec<u32> = self
            .monitors
            .get(&mon_id)
            .map(|m| {
                m.tree
                    .slots()
                    .into_iter()
                    .filter_map(|s| self.slot_to_hwnd.get(&s).copied())
                    .collect()
            })
            .unwrap_or_default();

        // Append floating/pinned visible windows on this monitor (matching Spaceman's ring order).
        let live = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        for w in &live {
            if w.monitor_id.as_deref() == Some(mon_id.as_str())
                && !w.is_minimized
                && !ring.contains(&w.hwnd)
                && (self.manual_floats.contains(&w.hwnd)
                    || self.pinned_hwnds.contains(&w.hwnd)
                    || self.is_in_scratchpad(w.hwnd))
            {
                ring.push(w.hwnd);
            }
        }

        if ring.is_empty() {
            return CommandReply::ok("no windows to cycle on active monitor");
        }
        let cur = self.target_hwnd();
        let next_idx = match cur.and_then(|h| ring.iter().position(|&cand| cand == h)) {
            Some(idx) => {
                if previous {
                    (idx + ring.len() - 1) % ring.len()
                } else {
                    (idx + 1) % ring.len()
                }
            }
            None => {
                if previous {
                    ring.len() - 1
                } else {
                    0
                }
            }
        };
        let target = ring[next_idx];
        let _ = focus_window(target);
        self.record_focus(target);
        if let Some(rect) = get_extended_frame_bounds(hwnd_from_u32(target))
            .or_else(|| get_window_rect(hwnd_from_u32(target)))
        {
            self.maybe_warp_pointer(rect, source_mon_id.as_deref(), Some(&mon_id));
        }
        let in_monocle = self
            .monitors
            .get(&mon_id)
            .is_some_and(|m| m.monocle_hwnd.is_some());
        let dir_label = if previous { "prev" } else { "next" };
        if in_monocle {
            let glyph = self.hud_layout_glyph();
            return CommandReply::ok(format!("focused {dir_label} window")).with_hud(
                format!("Window {}/{}", next_idx + 1, ring.len()),
                Some("Monocle".into()),
                HudTone::Violet,
                glyph,
            );
        }
        CommandReply::ok(format!("focused {dir_label} window"))
    }

    /// Back-and-forth focus jump to the previously focused window across any monitor (`Alt+Backspace`).
    fn cmd_focus_last(&mut self) -> CommandReply {
        let Some(prev) = self.previous_focused_hwnd else {
            return CommandReply::ok("no previous window");
        };
        let source_mon_id = self
            .target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h).cloned());
        if !focus_window(prev) {
            self.previous_focused_hwnd = None;
            return CommandReply::ok("previous window is no longer available");
        }
        self.record_focus(prev);
        let dest_mon_id = self.hwnd_to_monitor.get(&prev).cloned();
        if let Some(rect) = get_extended_frame_bounds(hwnd_from_u32(prev))
            .or_else(|| get_window_rect(hwnd_from_u32(prev)))
        {
            self.maybe_warp_pointer(rect, source_mon_id.as_deref(), dest_mon_id.as_deref());
        }
        CommandReply::ok("focused previous window")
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
        let glyph = self.hud_layout_glyph();
        CommandReply::ok("promoted tile to primary slot").with_hud(
            "Promoted to Primary",
            None,
            HudTone::Sky,
            glyph,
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
        let glyph = self.hud_layout_glyph();
        CommandReply::ok("rotated tiles").with_hud(
            "Rotated Tiles",
            None,
            HudTone::Sky,
            glyph,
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
            self.record_focus(h);
            self.maybe_warp_pointer(dest.work_area, cur_mon_id.as_deref(), Some(&dest.id));
            let name = display_short_name(dest).to_owned();
            let glyph = self.hud_layout_glyph();
            CommandReply::ok(format!("focused {name}")).with_hud(
                format!("Focus: {name}"),
                None,
                HudTone::Sky,
                glyph,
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
        let glyph = self.hud_layout_glyph();
        CommandReply::ok("flipped root split axis").with_hud(
            "Flipped Root Axis",
            None,
            HudTone::Sky,
            glyph,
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
            let glyph = self.hud_layout_glyph();
            return CommandReply::ok("balanced split").with_hud(
                "Balanced Split",
                None,
                HudTone::Sky,
                glyph,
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
            let glyph = self.hud_layout_glyph();
            CommandReply::ok("tiled window").with_hud(
                "Tiled Window",
                None,
                HudTone::Sky,
                glyph,
            )
        } else {
            self.manual_floats.insert(hwnd);
            if let Some(&orig) = self.original_frames.get(&hwnd) {
                let _ = restore_window_frame(hwnd, orig);
            }
            self.mark_session_dirty();
            self.reconcile_all(true);
            let glyph = self.hud_layout_glyph();
            CommandReply::ok("floated window").with_hud(
                "Floated Window",
                None,
                HudTone::Amber,
                glyph,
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

    fn cmd_toggle_pin(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        self.toggle_pin_hwnd(fg)
    }

    pub fn toggle_pin_hwnd(&mut self, hwnd: u32) -> CommandReply {
        if self.pinned_hwnds.remove(&hwnd) {
            let _ = set_window_topmost(hwnd, false);
            self.manual_floats.remove(&hwnd);
            self.mark_session_dirty();
            self.reconcile_all(true);
            let glyph = self.hud_layout_glyph();
            CommandReply::ok("unpinned window").with_hud(
                "Unpinned Window",
                Some("Returned to tiles".into()),
                HudTone::Sky,
                glyph,
            )
        } else {
            self.scratchpad.retain(|e| e.hwnd != hwnd);
            self.pinned_hwnds.insert(hwnd);
            self.manual_floats.insert(hwnd);
            if let Some(&orig) = self.original_frames.get(&hwnd) {
                let _ = restore_window_frame(hwnd, orig);
            }
            let _ = set_window_topmost(hwnd, true);
            self.mark_session_dirty();
            self.reconcile_all(true);
            let glyph = self.hud_layout_glyph();
            CommandReply::ok("pinned window always-on-top").with_hud(
                "Pinned On Top",
                Some("Floating above tiles".into()),
                HudTone::Violet,
                glyph,
            )
        }
    }

    /// Spaceman Scratchpad (`Alt+Shift+\`): stash focused window into scratchpad (minimized safely),
    /// or remove an already-stashed window back into normal tiling.
    fn cmd_scratchpad_mark(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        if let Some(pos) = self.scratchpad.iter().position(|e| e.hwnd == fg) {
            self.scratchpad.remove(pos);
            self.manual_floats.remove(&fg);
            self.mark_session_dirty();
            self.reconcile_all(true);
            let glyph = self.hud_layout_glyph();
            return CommandReply::ok("removed window from scratchpad").with_hud(
                "Left Scratchpad",
                Some(format!("{} stashed", self.scratchpad.len())),
                HudTone::Sky,
                glyph,
            );
        }

        // Release pin if previously pinned.
        if self.pinned_hwnds.remove(&fg) {
            let _ = set_window_topmost(fg, false);
        }
        let cur_size = get_extended_frame_bounds(hwnd_from_u32(fg))
            .or_else(|| get_window_rect(hwnd_from_u32(fg)))
            .map(|r| (r.width, r.height));
        let label = inspect_single_window(fg, &self.config, &self.displays)
            .map(|w| w.exe)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "window".to_owned());

        self.manual_floats.insert(fg);
        self.scratchpad.push(ScratchpadEntry {
            hwnd: fg,
            remembered_size: cur_size,
            shown: false,
        });
        let _ = minimize_window(fg);
        self.mark_session_dirty();
        self.reconcile_all(true);
        let glyph = self.hud_layout_glyph();
        CommandReply::ok(format!("stashed {label} to scratchpad")).with_hud(
            "Stashed to Scratchpad",
            Some(format!("{label} · {} stashed", self.scratchpad.len())),
            HudTone::Violet,
            glyph,
        )
    }

    /// Spaceman Scratchpad (`Alt+\`): hide the currently shown scratchpad window (rotating it to the
    /// back) or summon the next stashed window centered at 3/4 of the active display.
    pub fn cmd_scratchpad_toggle(&mut self) -> CommandReply {
        // Prune any closed scratchpad windows first.
        self.scratchpad
            .retain(|e| unsafe { windows_sys::Win32::UI::WindowsAndMessaging::IsWindow(hwnd_from_u32(e.hwnd)) != 0 });
        if self.scratchpad.is_empty() {
            return CommandReply::ok("scratchpad is empty").with_hud(
                "Scratchpad Empty",
                Some("Alt+Shift+\\ to stash".into()),
                HudTone::Amber,
                HudGlyph::Dot,
            );
        }

        // If the focused window (or any currently shown scratchpad entry) is visible, hide & rotate it.
        let fg = self.target_hwnd();
        let shown_idx = fg
            .and_then(|h| self.scratchpad.iter().position(|e| e.hwnd == h && e.shown))
            .or_else(|| {
                self.scratchpad.iter().position(|e| {
                    e.shown
                        && unsafe {
                            windows_sys::Win32::UI::WindowsAndMessaging::IsIconic(hwnd_from_u32(
                                e.hwnd,
                            )) == 0
                        }
                })
            });

        if let Some(idx) = shown_idx {
            let mut entry = self.scratchpad.remove(idx);
            if let Some(r) = get_extended_frame_bounds(hwnd_from_u32(entry.hwnd))
                .or_else(|| get_window_rect(hwnd_from_u32(entry.hwnd)))
            {
                entry.remembered_size = Some((r.width, r.height));
            }
            entry.shown = false;
            let _ = minimize_window(entry.hwnd);
            self.scratchpad.push(entry);
            let glyph = self.hud_layout_glyph();
            return CommandReply::ok("hid scratchpad window").with_hud(
                "Scratchpad Hidden",
                Some(format!("{} stashed", self.scratchpad.len())),
                HudTone::Amber,
                glyph,
            );
        }

        // Summon front entry centered on active monitor (3/4 default share or remembered size).
        let (work_area, _, _) = self.active_display_for_hud();
        let entry = &mut self.scratchpad[0];
        let target = scratchpad_summon_frame(work_area, entry.remembered_size);
        let hwnd = entry.hwnd;
        entry.shown = true;
        let _ = summon_scratchpad_window(hwnd, target);
        self.record_focus(hwnd);
        let label = inspect_single_window(hwnd, &self.config, &self.displays)
            .map(|w| w.exe)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "window".to_owned());
        let glyph = self.hud_layout_glyph();
        CommandReply::ok(format!("summoned {label} from scratchpad")).with_hud(
            "Scratchpad",
            Some(label),
            HudTone::Violet,
            glyph,
        )
    }

    fn cleanup_pins_and_scratchpad(&mut self) {
        let pins: Vec<u32> = self.pinned_hwnds.drain().collect();
        for h in pins {
            let _ = set_window_topmost(h, false);
        }
        let stashed = std::mem::take(&mut self.scratchpad);
        for e in stashed {
            if !e.shown {
                let _ = focus_window(e.hwnd);
            }
        }
        self.unpark_all_workspace_windows();
        if self.window_memory_dirty {
            self.window_memory_dirty = false;
            let _ = save_window_memory(&config::window_memory_path(), &self.window_memory);
        }
    }

    // -----------------------------------------------------------------------
    // Native Windows 11 Virtual Desktops (#1), Numbered Workspaces (#4),
    // Cross-Relaunch Window Memory (#2), and Hold-Alt+Shift Overlay (#3)
    // -----------------------------------------------------------------------

    fn active_displays_ordered(&self) -> Vec<DisplayInfo> {
        let mut active: Vec<DisplayInfo> = self
            .displays
            .iter()
            .filter(|d| {
                !self
                    .config
                    .ignores_monitor(&d.friendly_name, &d.id, d.is_builtin)
            })
            .cloned()
            .collect();
        // Primary display is always index 0 (owns workspaces 1..5 in Spaceman mode).
        active.sort_by_key(|d| (!d.is_primary, d.bounds.x, d.bounds.y));
        active
    }

    fn ensure_default_active_workspaces(&mut self) {
        let ordered = self.active_displays_ordered();
        let total = ordered.len();
        let mode = self.config.settings.workspace_mode;
        for (idx, disp) in ordered.iter().enumerate() {
            self.active_workspaces.entry(disp.id.clone()).or_insert_with(|| {
                default_workspace_for_monitor_index(mode, idx, total)
            });
        }
    }

    #[must_use]
    pub fn active_workspace_for(&self, monitor_id: &str) -> u8 {
        if !self.config.settings.workspace_mode.is_enabled() {
            return 1;
        }
        if let Some(&ws) = self.active_workspaces.get(monitor_id) {
            return ws;
        }
        let ordered = self.active_displays_ordered();
        let idx = ordered
            .iter()
            .position(|d| d.id == monitor_id)
            .unwrap_or(0);
        default_workspace_for_monitor_index(self.config.settings.workspace_mode, idx, ordered.len())
    }

    #[must_use]
    pub fn workspaces_for_monitor(&self, monitor_id: &str) -> Vec<u8> {
        let ordered = self.active_displays_ordered();
        let idx = ordered
            .iter()
            .position(|d| d.id == monitor_id)
            .unwrap_or(0);
        workspaces_for_monitor_index(self.config.settings.workspace_mode, idx, ordered.len())
    }

    #[must_use]
    pub fn occupied_workspaces_for_monitor(&self, monitor_id: &str) -> Vec<u8> {
        let mut set = BTreeSet::new();
        let cur_ws = self.active_workspace_for(monitor_id);
        let cur_has_windows = self
            .monitors
            .get(monitor_id)
            .is_some_and(|m| !m.tree.is_empty())
            || self.manual_floats.iter().any(|h| {
                !self.pinned_hwnds.contains(h)
                    && self
                        .hwnd_to_monitor
                        .get(h)
                        .is_some_and(|m| m == monitor_id)
            });
        if cur_has_windows {
            set.insert(cur_ws);
        }
        for ((mon_id, ws), st) in &self.inactive_workspaces {
            if mon_id == monitor_id
                && (!st.hwnd_to_slot.is_empty() || !st.floated_hwnds.is_empty())
            {
                set.insert(*ws);
            }
        }
        set.into_iter().collect()
    }

    fn owner_monitor_id_for_workspace(
        &self,
        ws: u8,
        focused_mon_id: Option<&str>,
    ) -> Option<String> {
        let ordered = self.active_displays_ordered();
        if ordered.is_empty() {
            return None;
        }
        let focused_idx = focused_mon_id
            .and_then(|id| ordered.iter().position(|d| d.id == id))
            .unwrap_or(0);
        let target_idx = owner_monitor_index(
            self.config.settings.workspace_mode,
            ws,
            focused_idx,
            ordered.len(),
        );
        ordered.get(target_idx).map(|d| d.id.clone())
    }

    fn sync_native_virtual_desktop(&mut self, raw_windows: &[WindowInfo]) {
        if !self.virtual_desktops.is_available() {
            return;
        }
        let live_hwnds: Vec<u32> = raw_windows.iter().map(|w| w.hwnd).collect();
        let detected = self
            .virtual_desktops
            .detect_current_desktop(&live_hwnds, &self.active_virtual_desktop);
        if detected == self.active_virtual_desktop {
            return;
        }
        let prev = std::mem::replace(&mut self.active_virtual_desktop, detected.clone());
        // First detection on startup upgrades "default" in-place without wiping hydrated state.
        if prev == DEFAULT_DESKTOP_ID && self.virtual_desktop_snapshots.is_empty() {
            sw_log!("bound initial native Windows 11 Virtual Desktop: {detected}");
            return;
        }
        sw_log!("native Windows 11 Virtual Desktop changed: {prev} -> {detected}");
        let outgoing = DesktopSnapshot {
            monitors: std::mem::take(&mut self.monitors),
            hwnd_to_slot: std::mem::take(&mut self.hwnd_to_slot),
            slot_to_hwnd: std::mem::take(&mut self.slot_to_hwnd),
            hwnd_to_monitor: std::mem::take(&mut self.hwnd_to_monitor),
            active_workspaces: std::mem::take(&mut self.active_workspaces),
            previous_workspaces: std::mem::take(&mut self.previous_workspaces),
            inactive_workspaces: std::mem::take(&mut self.inactive_workspaces),
            parked_workspace_hwnds: std::mem::take(&mut self.parked_workspace_hwnds),
            last_focused_hwnd: self.last_focused_hwnd.take(),
        };
        self.virtual_desktop_snapshots.insert(prev, outgoing);
        if let Some(incoming) = self.virtual_desktop_snapshots.remove(&detected) {
            self.monitors = incoming.monitors;
            self.hwnd_to_slot = incoming.hwnd_to_slot;
            self.slot_to_hwnd = incoming.slot_to_hwnd;
            self.hwnd_to_monitor = incoming.hwnd_to_monitor;
            self.active_workspaces = incoming.active_workspaces;
            self.previous_workspaces = incoming.previous_workspaces;
            self.inactive_workspaces = incoming.inactive_workspaces;
            self.parked_workspace_hwnds = incoming.parked_workspace_hwnds;
            self.last_focused_hwnd = incoming.last_focused_hwnd;
        }
        self.ensure_default_active_workspaces();
    }

    fn prune_dead_parked_windows(&mut self) {
        let dead: Vec<u32> = self
            .parked_workspace_hwnds
            .keys()
            .copied()
            .filter(|&h| !is_window_alive(h))
            .collect();
        for h in dead {
            if let Some((mon_id, ws)) = self.parked_workspace_hwnds.remove(&h)
                && let Some(st) = self.inactive_workspaces.get_mut(&(mon_id, ws))
            {
                if let Some(slot) = st.hwnd_to_slot.remove(&h) {
                    st.slot_to_hwnd.remove(&slot);
                    remove_slot_from_tree(&mut st.monitor.tree, slot, self.config.settings.layout);
                }
                st.floated_hwnds.remove(&h);
                if st.last_focused_hwnd == Some(h) {
                    st.last_focused_hwnd = None;
                }
            }
        }
    }

    fn park_hwnd_into_inactive_workspace(
        &mut self,
        hwnd: u32,
        monitor_id: &str,
        ws: u8,
        is_float: bool,
    ) {
        // Detach from active monitor tree if currently tiled.
        if let Some(slot) = self.hwnd_to_slot.remove(&hwnd) {
            self.slot_to_hwnd.remove(&slot);
            if let Some(old_mon) = self.hwnd_to_monitor.get(&hwnd).cloned()
                && let Some(mon) = self.monitors.get_mut(&old_mon)
            {
                remove_slot_from_tree(&mut mon.tree, slot, self.config.settings.layout);
                if mon.monocle_hwnd == Some(hwnd) {
                    mon.monocle_hwnd = None;
                }
                mon.last_placements.remove(&hwnd);
            }
        }
        self.hwnd_to_monitor.remove(&hwnd);

        let entry = self
            .inactive_workspaces
            .entry((monitor_id.to_owned(), ws))
            .or_default();
        if is_float {
            entry.floated_hwnds.insert(hwnd);
        } else {
            let slot = SlotId(self.next_slot_id);
            self.next_slot_id += 1;
            entry.hwnd_to_slot.insert(hwnd, slot);
            entry.slot_to_hwnd.insert(slot, hwnd);
            let mut slots = entry.monitor.tree.slots();
            slots.push(slot);
            let _ = entry.monitor.tree.sync_near(
                Axis::Horizontal,
                &slots,
                None,
                self.config.settings.layout,
                Rect::new(0, 0, 1920, 1080),
            );
        }
        entry.last_focused_hwnd = Some(hwnd);
        self.parked_workspace_hwnds
            .insert(hwnd, (monitor_id.to_owned(), ws));
        self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE + Duration::from_millis(120));
        let _ = park_workspace_window(hwnd);
    }

    fn unpark_all_workspace_windows(&mut self) {
        let mut all_parked: Vec<u32> = self.parked_workspace_hwnds.drain().map(|(h, _)| h).collect();
        self.inactive_workspaces.clear();
        for snap in self.virtual_desktop_snapshots.values_mut() {
            all_parked.extend(snap.parked_workspace_hwnds.drain().map(|(h, _)| h));
            snap.inactive_workspaces.clear();
        }
        for hwnd in all_parked {
            let _ = unpark_workspace_window(hwnd);
        }
    }

    pub fn switch_monitor_workspace(
        &mut self,
        monitor_id: &str,
        target_ws: u8,
        focus_override: Option<u32>,
    ) -> CommandReply {
        if !self.config.settings.workspace_mode.is_enabled() {
            return CommandReply::err("workspaces are disabled in config (settings.workspace_mode = \"disabled\")");
        }
        let Some(ws) = normalize_workspace_id(target_ws) else {
            return CommandReply::err(format!("workspace must be 1..=10 (got {target_ws})"));
        };
        let Some(display) = self.displays.iter().find(|d| d.id == monitor_id).cloned() else {
            return CommandReply::err("target monitor not found");
        };

        self.ensure_default_active_workspaces();
        let current_ws = self.active_workspace_for(monitor_id);
        let mon_name = display_short_name(&display).to_owned();

        if current_ws == ws {
            // Even if already active, focus a tile on this monitor (matching Spaceman's Alt+6 cross-display focus!).
            if let Some(h) = focus_override.or_else(|| self.preferred_focus_on_monitor(monitor_id)) {
                let _ = focus_window(h);
                self.record_focus(h);
            }
            let glyph = self.hud_layout_glyph();
            return CommandReply::ok(format!("workspace {ws} ({mon_name})")).with_hud(
                format!("Workspace {ws}"),
                Some(self.workspace_strip_subtitle(monitor_id, ws)),
                HudTone::Sky,
                glyph,
            );
        }

        // Snapshot live floats on this monitor (excluding pinned windows, which follow every workspace!).
        let live = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let active_floats_on_mon: HashSet<u32> = live
            .iter()
            .filter(|w| {
                w.monitor_id.as_deref() == Some(monitor_id)
                    && self.manual_floats.contains(&w.hwnd)
                    && !self.pinned_hwnds.contains(&w.hwnd)
                    && !self.is_in_scratchpad(w.hwnd)
                    && !self.parked_workspace_hwnds.contains_key(&w.hwnd)
            })
            .map(|w| w.hwnd)
            .collect();

        // 1. Save outgoing active workspace state for `monitor_id`.
        let out_mon = self.monitors.remove(monitor_id).unwrap_or_default();
        let mut out_h2s = HashMap::new();
        let mut out_s2h = HashMap::new();
        let out_tiled: Vec<u32> = self
            .hwnd_to_monitor
            .iter()
            .filter(|(_, mid)| mid.as_str() == monitor_id)
            .map(|(&h, _)| h)
            .collect();
        for h in &out_tiled {
            self.hwnd_to_monitor.remove(h);
            if let Some(slot) = self.hwnd_to_slot.remove(h) {
                self.slot_to_hwnd.remove(&slot);
                out_h2s.insert(*h, slot);
                out_s2h.insert(slot, *h);
            }
        }
        let out_focused = self
            .target_hwnd()
            .filter(|h| out_h2s.contains_key(h) || active_floats_on_mon.contains(h));

        let mut outgoing = InactiveWorkspaceState {
            monitor: out_mon,
            hwnd_to_slot: out_h2s,
            slot_to_hwnd: out_s2h,
            floated_hwnds: active_floats_on_mon.clone(),
            last_focused_hwnd: out_focused,
        };
        let to_park: Vec<u32> = outgoing
            .hwnd_to_slot
            .keys()
            .copied()
            .chain(outgoing.floated_hwnds.iter().copied())
            .collect();

        // 2. Load incoming workspace state for `(monitor_id, ws)`.
        let mut incoming = self
            .inactive_workspaces
            .remove(&(monitor_id.to_owned(), ws))
            .unwrap_or_default();
        incoming.hwnd_to_slot.retain(|&h, _| is_window_alive(h));
        incoming.slot_to_hwnd.retain(|_, &mut h| is_window_alive(h));
        incoming.floated_hwnds.retain(|&h| is_window_alive(h));

        // 3. Atomic swap with grace window so our own SW_SHOWMINNOACTIVE / SW_RESTORE events never churn trees.
        self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE + Duration::from_millis(200));

        // Record outgoing parked windows first.
        for &h in &to_park {
            self.parked_workspace_hwnds
                .insert(h, (monitor_id.to_owned(), current_ws));
        }
        if !outgoing.hwnd_to_slot.is_empty()
            || !outgoing.floated_hwnds.is_empty()
            || !outgoing.monitor.tree.is_empty()
        {
            outgoing.monitor.last_placements.clear();
            self.inactive_workspaces
                .insert((monitor_id.to_owned(), current_ws), outgoing);
        }

        // Restore incoming windows into live maps.
        let mut to_unpark: Vec<u32> = Vec::new();
        for (&h, &slot) in &incoming.hwnd_to_slot {
            self.parked_workspace_hwnds.remove(&h);
            self.hwnd_to_slot.insert(h, slot);
            self.slot_to_hwnd.insert(slot, h);
            self.hwnd_to_monitor.insert(h, monitor_id.to_owned());
            to_unpark.push(h);
        }
        for &h in &incoming.floated_hwnds {
            self.parked_workspace_hwnds.remove(&h);
            self.manual_floats.insert(h);
            self.hwnd_to_monitor.insert(h, monitor_id.to_owned());
            to_unpark.push(h);
        }
        self.monitors.insert(monitor_id.to_owned(), incoming.monitor);
        self.previous_workspaces
            .insert(monitor_id.to_owned(), current_ws);
        self.active_workspaces.insert(monitor_id.to_owned(), ws);

        // Unpark incoming BEFORE parking outgoing to minimize flicker.
        for &h in &to_unpark {
            let _ = unpark_workspace_window(h);
        }
        for &h in &to_park {
            let _ = park_workspace_window(h);
        }

        if !self.paused {
            self.reconcile_all(true);
        }

        let next_focus = focus_override
            .or(incoming.last_focused_hwnd)
            .filter(|&h| is_window_alive(h) && !self.parked_workspace_hwnds.contains_key(&h))
            .or_else(|| self.preferred_focus_on_monitor(monitor_id));
        if let Some(h) = next_focus {
            let _ = focus_window(h);
            self.record_focus(h);
            if let Some(rect) = self
                .monitors
                .get(monitor_id)
                .and_then(|m| m.last_placements.get(&h))
                .copied()
            {
                self.maybe_warp_pointer(rect, None, Some(monitor_id));
            }
        }
        self.mark_session_dirty();

        let glyph = self.hud_layout_glyph();
        CommandReply::ok(format!("switched {mon_name} to workspace {ws}")).with_hud(
            format!("Workspace {ws}"),
            Some(self.workspace_strip_subtitle(monitor_id, ws)),
            HudTone::Sky,
            glyph,
        )
    }

    fn preferred_focus_on_monitor(&self, monitor_id: &str) -> Option<u32> {
        let mon = self.monitors.get(monitor_id)?;
        if let Some(mh) = mon.monocle_hwnd {
            return Some(mh);
        }
        if let Some(slot) = mon.last_focused_slot
            && let Some(&h) = self.slot_to_hwnd.get(&slot)
        {
            return Some(h);
        }
        mon.tree
            .slots()
            .into_iter()
            .find_map(|s| self.slot_to_hwnd.get(&s).copied())
    }

    fn workspace_strip_subtitle(&self, monitor_id: &str, active_ws: u8) -> String {
        let lane = self.workspaces_for_monitor(monitor_id);
        let occupied = self.occupied_workspaces_for_monitor(monitor_id);
        let mon_name = self
            .displays
            .iter()
            .find(|d| d.id == monitor_id)
            .map(display_short_name)
            .unwrap_or("Display");
        let strip: Vec<String> = lane
            .iter()
            .map(|&w| {
                let lbl = workspace_key_label(w);
                if w == active_ws {
                    format!("[{lbl}]")
                } else if occupied.contains(&w) {
                    format!("{lbl}·")
                } else {
                    lbl.to_owned()
                }
            })
            .collect();
        format!("{mon_name} · {}", strip.join(" "))
    }

    fn focused_monitor_id(&self) -> Option<String> {
        self.target_hwnd()
            .and_then(|h| self.hwnd_to_monitor.get(&h).cloned())
            .or_else(|| {
                cursor_pos()
                    .and_then(|(x, y)| display_at_point(&self.displays, x, y))
                    .map(|d| d.id.clone())
            })
            .or_else(|| self.active_displays_ordered().first().map(|d| d.id.clone()))
    }

    fn cmd_workspace_switch_arg(&mut self, arg: &str) -> CommandReply {
        match arg.trim().to_ascii_lowercase().as_str() {
            "next" => self.cmd_workspace_step(true),
            "prev" | "previous" => self.cmd_workspace_step(false),
            "back-and-forth" | "last" => self.cmd_workspace_back_and_forth(),
            other => match parse_workspace_id(other) {
                Some(ws) => self.cmd_workspace_switch(ws),
                None => CommandReply::err(format!("invalid workspace {other:?} (expected 1..=10, next, prev, or back-and-forth)")),
            },
        }
    }

    pub fn cmd_workspace_switch(&mut self, ws: u8) -> CommandReply {
        let focused_mon = self.focused_monitor_id();
        let Some(mon_id) = self.owner_monitor_id_for_workspace(ws, focused_mon.as_deref()) else {
            return CommandReply::err("no active display");
        };
        self.switch_monitor_workspace(&mon_id, ws, None)
    }

    pub fn cmd_workspace_step(&mut self, forward: bool) -> CommandReply {
        let Some(mon_id) = self.focused_monitor_id() else {
            return CommandReply::err("no active display");
        };
        let ordered = self.workspaces_for_monitor(&mon_id);
        let current = self.active_workspace_for(&mon_id);
        let Some(target) = step_workspace(&ordered, current, forward) else {
            return CommandReply::ok(format!("already at workspace boundary ({current})"));
        };
        self.switch_monitor_workspace(&mon_id, target, None)
    }

    pub fn cmd_workspace_back_and_forth(&mut self) -> CommandReply {
        let Some(mon_id) = self.focused_monitor_id() else {
            return CommandReply::err("no active display");
        };
        let Some(&prev) = self.previous_workspaces.get(&mon_id) else {
            return CommandReply::err("no previous workspace on active monitor");
        };
        self.switch_monitor_workspace(&mon_id, prev, None)
    }

    fn cmd_workspace_move_arg(&mut self, hwnd: u32, arg: &str, follow: bool) -> CommandReply {
        let cur_mon = self
            .hwnd_to_monitor
            .get(&hwnd)
            .cloned()
            .or_else(|| self.focused_monitor_id());
        let target_ws = match arg.trim().to_ascii_lowercase().as_str() {
            "next" => {
                let Some(mon_id) = cur_mon.as_deref() else {
                    return CommandReply::err("no active display");
                };
                let lane = self.workspaces_for_monitor(mon_id);
                let cur = self.active_workspace_for(mon_id);
                let Some(next) = step_workspace(&lane, cur, true) else {
                    return CommandReply::ok("already on last workspace");
                };
                next
            }
            "prev" | "previous" => {
                let Some(mon_id) = cur_mon.as_deref() else {
                    return CommandReply::err("no active display");
                };
                let lane = self.workspaces_for_monitor(mon_id);
                let cur = self.active_workspace_for(mon_id);
                let Some(prev) = step_workspace(&lane, cur, false) else {
                    return CommandReply::ok("already on first workspace");
                };
                prev
            }
            other => match parse_workspace_id(other) {
                Some(ws) => ws,
                None => return CommandReply::err(format!("invalid workspace {other:?}")),
            },
        };
        self.cmd_workspace_move_hwnd(hwnd, target_ws, follow)
    }

    pub fn cmd_workspace_move_hwnd(
        &mut self,
        hwnd: u32,
        target_ws: u8,
        follow: bool,
    ) -> CommandReply {
        if !self.config.settings.workspace_mode.is_enabled() {
            return CommandReply::err("workspaces are disabled in config");
        }
        let Some(ws) = normalize_workspace_id(target_ws) else {
            return CommandReply::err(format!("invalid workspace {target_ws}"));
        };
        if self.pinned_hwnds.contains(&hwnd) {
            return CommandReply::err("unpin window before moving it to a specific workspace");
        }
        let src_mon = self
            .hwnd_to_monitor
            .get(&hwnd)
            .cloned()
            .or_else(|| self.focused_monitor_id());
        let Some(dest_mon_id) = self.owner_monitor_id_for_workspace(ws, src_mon.as_deref()) else {
            return CommandReply::err("no destination monitor");
        };
        let Some(dest_disp) = self.displays.iter().find(|d| d.id == dest_mon_id).cloned() else {
            return CommandReply::err("destination display unavailable");
        };

        let is_float = self.manual_floats.contains(&hwnd);
        let dest_active_ws = self.active_workspace_for(&dest_mon_id);

        if src_mon.as_deref() == Some(dest_mon_id.as_str()) && dest_active_ws == ws {
            return CommandReply::ok(format!("window already on workspace {ws}"));
        }

        // Move window frame onto destination monitor if crossing displays.
        if src_mon.as_deref() != Some(dest_mon_id.as_str()) {
            let spacing = self
                .config
                .spacing_for_monitor(&dest_disp.friendly_name, &dest_disp.id, dest_disp.is_builtin)
                .scaled(dest_disp.scale());
            let target_rect = spacing.single(spacing.usable(dest_disp.work_area));
            self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE);
            let _ = apply_placements(&[(hwnd, target_rect)], dest_disp.dpi, true, false);
            self.home_monitor.insert(hwnd, dest_mon_id.clone());
        }

        if dest_active_ws == ws {
            // Destination workspace is currently visible on `dest_mon_id` — detach from old and tile immediately!
            if let Some(old_slot) = self.hwnd_to_slot.remove(&hwnd) {
                self.slot_to_hwnd.remove(&old_slot);
                if let Some(old_mon) = src_mon.as_deref()
                    && let Some(m) = self.monitors.get_mut(old_mon)
                {
                    remove_slot_from_tree(&mut m.tree, old_slot, self.config.settings.layout);
                    if m.monocle_hwnd == Some(hwnd) {
                        m.monocle_hwnd = None;
                    }
                }
            }
            self.hwnd_to_monitor.insert(hwnd, dest_mon_id.clone());
            if !self.paused {
                self.reconcile_all(true);
            }
            if follow {
                let _ = focus_window(hwnd);
                self.record_focus(hwnd);
            }
        } else {
            self.park_hwnd_into_inactive_workspace(hwnd, &dest_mon_id, ws, is_float);
            if follow {
                return self.switch_monitor_workspace(&dest_mon_id, ws, Some(hwnd));
            }
            if !self.paused {
                self.reconcile_all(true);
            }
        }
        self.mark_session_dirty();

        let glyph = self.hud_layout_glyph();
        CommandReply::ok(format!("moved window to workspace {ws}")).with_hud(
            format!("Sent to WS {ws}"),
            Some(display_short_name(&dest_disp).to_owned()),
            HudTone::Green,
            glyph,
        )
    }

    pub fn cmd_move_next_monitor_hwnd(&mut self, hwnd: u32) -> CommandReply {
        let ordered = self.active_displays_ordered();
        if ordered.len() < 2 {
            return CommandReply::err("only one active display connected");
        }
        let cur_mon = self
            .hwnd_to_monitor
            .get(&hwnd)
            .cloned()
            .or_else(|| {
                inspect_single_window(hwnd, &self.config, &self.displays)
                    .and_then(|w| w.monitor_id)
            });
        let cur_idx = cur_mon
            .as_deref()
            .and_then(|id| ordered.iter().position(|d| d.id == id))
            .unwrap_or(0);
        let next_disp = &ordered[(cur_idx + 1) % ordered.len()];
        let dest_ws = self.active_workspace_for(&next_disp.id);
        let spacing = self
            .config
            .spacing_for_monitor(&next_disp.friendly_name, &next_disp.id, next_disp.is_builtin)
            .scaled(next_disp.scale());
        let target_rect = spacing.single(spacing.usable(next_disp.work_area));
        if let Some(old_slot) = self.hwnd_to_slot.remove(&hwnd) {
            self.slot_to_hwnd.remove(&old_slot);
            if let Some(old_id) = cur_mon.as_deref()
                && let Some(m) = self.monitors.get_mut(old_id)
            {
                remove_slot_from_tree(&mut m.tree, old_slot, self.config.settings.layout);
                if m.monocle_hwnd == Some(hwnd) {
                    m.monocle_hwnd = None;
                }
            }
        }
        self.self_apply_until = Some(Instant::now() + SELF_APPLY_GRACE);
        let _ = apply_placements(&[(hwnd, target_rect)], next_disp.dpi, true, false);
        self.home_monitor.insert(hwnd, next_disp.id.clone());
        self.hwnd_to_monitor.insert(hwnd, next_disp.id.clone());
        if !self.paused {
            self.reconcile_all(true);
        }
        let _ = focus_window(hwnd);
        self.record_focus(hwnd);
        self.mark_session_dirty();
        let glyph = self.hud_layout_glyph();
        CommandReply::ok(format!("moved window to {}", display_short_name(next_disp))).with_hud(
            format!("Moved -> {}", display_short_name(next_disp)),
            Some(format!("WS {dest_ws}")),
            HudTone::Sky,
            glyph,
        )
    }

    pub fn cmd_toggle_fullscreen_hwnd(&mut self, hwnd: u32) -> CommandReply {
        let Some(mon_id) = self.hwnd_to_monitor.get(&hwnd).cloned() else {
            return CommandReply::err("target window is not tiled");
        };
        let enabled = if let Some(mon) = self.monitors.get_mut(&mon_id) {
            if mon.monocle_hwnd == Some(hwnd) {
                mon.monocle_hwnd = None;
                false
            } else {
                mon.monocle_hwnd = Some(hwnd);
                true
            }
        } else {
            return CommandReply::err("monitor not tracked");
        };
        self.reconcile_all(true);
        let _ = focus_window(hwnd);
        let glyph = self.hud_layout_glyph();
        CommandReply::ok(if enabled { "fullscreen layout on" } else { "fullscreen layout off" })
            .with_hud(
                if enabled { "Monocle On" } else { "Monocle Off" },
                None,
                if enabled { HudTone::Violet } else { HudTone::Sky },
                glyph,
            )
    }

    fn record_window_memory(&mut self, live_windows: &[WindowInfo]) {
        let mut by_app: HashMap<String, Vec<RememberedWindow>> = HashMap::new();
        for w in live_windows {
            let is_tiled = self.hwnd_to_slot.contains_key(&w.hwnd);
            let is_float = self.manual_floats.contains(&w.hwnd);
            let is_pinned = self.pinned_hwnds.contains(&w.hwnd);
            if !is_tiled && !is_float && !is_pinned {
                continue;
            }
            let Some(mon_id) = w.monitor_id.as_deref() else {
                continue;
            };
            let Some(app_key) = normalize_app_key(&w.exe, w.aumid.as_deref()) else {
                continue;
            };
            let ws = self.active_workspace_for(mon_id);
            let frame = self
                .monitors
                .get(mon_id)
                .and_then(|m| m.last_placements.get(&w.hwnd).copied())
                .unwrap_or(w.visible_rect);
            by_app.entry(app_key).or_default().push(RememberedWindow {
                monitor_id: mon_id.to_owned(),
                workspace: ws,
                frame,
                floating: (is_float || is_pinned) && !is_tiled,
                pinned: is_pinned,
                title: (!w.title.trim().is_empty()).then(|| w.title.clone()),
            });
        }
        for (app_key, list) in by_app {
            if self.window_memory.record_app(&app_key, list) {
                self.window_memory_dirty = true;
            }
        }
    }

    /// Build live Hold-`Alt+Shift` Window Action Overlay cards for every visible managed/floating window.
    #[must_use]
    pub fn overlay_cards_snapshot(&mut self) -> Vec<OverlayCardModel> {
        let live = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let focused = self.target_hwnd();
        let monitor_count = self.active_displays_ordered().len();
        let mut cards = Vec::new();
        for w in live {
            if !self.virtual_desktops.is_window_on_current_desktop(w.hwnd)
                || self.parked_workspace_hwnds.contains_key(&w.hwnd)
            {
                continue;
            }
            let is_tiled = self.hwnd_to_slot.contains_key(&w.hwnd);
            let is_float = self.manual_floats.contains(&w.hwnd);
            let is_pinned = self.pinned_hwnds.contains(&w.hwnd);
            if !is_tiled && !is_float && !is_pinned {
                continue;
            }
            let Some(mon_id) = w.monitor_id.as_deref() else {
                continue;
            };
            let Some(disp) = self.displays.iter().find(|d| d.id == mon_id) else {
                continue;
            };
            let frame = self
                .monitors
                .get(mon_id)
                .and_then(|m| m.last_placements.get(&w.hwnd).copied())
                .unwrap_or(w.visible_rect);
            if frame.width < 180 || frame.height < 110 {
                continue;
            }
            let mon_state = self.monitors.get(mon_id);
            let monocle = mon_state.is_some_and(|m| m.monocle_hwnd == Some(w.hwnd));
            let tile_count = mon_state.map_or(0, |m| m.tree.slots().len());
            let ws = self.active_workspace_for(mon_id);
            let workspaces = self.workspaces_for_monitor(mon_id);
            let occupied_workspaces = self.occupied_workspaces_for_monitor(mon_id);
            cards.push(OverlayCardModel {
                hwnd: w.hwnd,
                exe: w.exe,
                title: w.title,
                frame,
                dpi: disp.dpi,
                monitor_id: mon_id.to_owned(),
                workspace: ws,
                workspaces,
                occupied_workspaces,
                floated: (is_float || is_pinned) && !is_tiled,
                pinned: is_pinned,
                monocle,
                focused: focused == Some(w.hwnd),
                can_swap_left: is_tiled && tile_count > 1,
                can_swap_right: is_tiled && tile_count > 1,
                monitor_count,
            });
        }
        cards
    }

    pub fn execute_overlay_action(&mut self, action: OverlayAction) -> CommandReply {
        match action {
            OverlayAction::MoveWorkspace { hwnd, workspace } => {
                self.cmd_workspace_move_hwnd(hwnd, workspace, false)
            }
            OverlayAction::ToggleFloat(hwnd) => self.toggle_float_hwnd(hwnd),
            OverlayAction::TogglePin(hwnd) => self.toggle_pin_hwnd(hwnd),
            OverlayAction::ToggleFullscreen(hwnd) => self.cmd_toggle_fullscreen_hwnd(hwnd),
            OverlayAction::Swap(hwnd, dir) => {
                let _ = focus_window(hwnd);
                self.record_focus(hwnd);
                self.cmd_move(dir)
            }
            OverlayAction::MoveNextMonitor(hwnd) => self.cmd_move_next_monitor_hwnd(hwnd),
        }
    }

    #[must_use]
    pub fn agent_workspaces_json(&self) -> serde_json::Value {
        let (vd_idx, vd_cnt) = self
            .virtual_desktops
            .desktop_ordinal(&self.active_virtual_desktop);
        let monitors: Vec<serde_json::Value> = self
            .active_displays_ordered()
            .into_iter()
            .map(|d| {
                let active_ws = self.active_workspace_for(&d.id);
                let lane = self.workspaces_for_monitor(&d.id);
                let occupied = self.occupied_workspaces_for_monitor(&d.id);
                serde_json::json!({
                    "monitor_id": d.id,
                    "monitor_name": display_short_name(&d),
                    "active_workspace": active_ws,
                    "previous_workspace": self.previous_workspaces.get(&d.id).copied(),
                    "workspaces": lane,
                    "occupied_workspaces": occupied,
                })
            })
            .collect();
        serde_json::json!({
            "ok": true,
            "workspace_mode": self.config.settings.workspace_mode.as_str(),
            "parked_windows": self.parked_workspace_hwnds.len(),
            "virtual_desktop": {
                "id": self.active_virtual_desktop,
                "index": vd_idx,
                "count": vd_cnt,
                "com_available": self.virtual_desktops.is_available(),
                "tracked_desktops": self.virtual_desktop_snapshots.len() + 1,
            },
            "monitors": monitors,
        })
    }

    pub fn cycle_workspace_mode(&mut self) -> (String, bool) {
        let next = self.config.settings.workspace_mode.next();
        if !next.is_enabled() {
            self.unpark_all_workspace_windows();
        }
        self.config.settings.workspace_mode = next;
        self.ensure_default_active_workspaces();
        if !self.paused {
            self.reconcile_all(true);
        }
        let notice = self.persist_settings_notice(format!("Workspaces: {}", next.as_str()));
        (notice, true)
    }

    pub fn toggle_window_memory(&mut self) -> String {
        self.config.settings.window_memory = !self.config.settings.window_memory;
        let state = if self.config.settings.window_memory { "on" } else { "off" };
        self.persist_settings_notice(format!("Window memory: {state}"))
    }

    pub fn clear_window_memory(&mut self) -> String {
        self.window_memory.clear();
        self.claimed_memory_indices.clear();
        self.window_memory_dirty = false;
        let _ = std::fs::remove_file(config::window_memory_path());
        "Cleared window placement memory".to_owned()
    }

    pub fn toggle_window_overlay(&mut self) -> (String, bool) {
        self.config.labs.window_overlay = !self.config.labs.window_overlay;
        let on = self.config.labs.window_overlay;
        let path = config::config_path();
        let notice = match config::save_labs(&path, &self.config.labs) {
            Ok(()) => format!("Alt+Shift overlay: {}", if on { "on" } else { "off" }),
            Err(e) => format!("Overlay toggle failed: {e}"),
        };
        (notice, on)
    }

    fn cmd_toggle_fullscreen(&mut self) -> CommandReply {
        let Some(fg) = self.target_hwnd() else {
            return CommandReply::err("no focused window");
        };
        let Some(mon_id) = self.hwnd_to_monitor.get(&fg).cloned() else {
            return CommandReply::err("focused window is not tiled");
        };
        let enabled = if let Some(mon) = self.monitors.get_mut(&mon_id) {
            if mon.monocle_hwnd.is_some() {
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
        let glyph = self.hud_layout_glyph();
        let tile_n = self
            .monitors
            .get(&mon_id)
            .map_or(0, |m| m.tree.slots().len());
        CommandReply::ok(if enabled {
            "fullscreen layout on"
        } else {
            "fullscreen layout off"
        })
        .with_hud(
            if enabled { "Monocle On" } else { "Monocle Off" },
            if enabled && tile_n > 1 {
                Some(format!("{tile_n} stacked · Alt+` to cycle"))
            } else {
                None
            },
            if enabled { HudTone::Violet } else { HudTone::Sky },
            glyph,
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
            let tiles = self.normalized_tiles_for_monitor(&d.id);
            let active_workspace = self.active_workspace_for(&d.id);
            let workspaces = self.workspaces_for_monitor(&d.id);
            let occupied_workspaces = self.occupied_workspaces_for_monitor(&d.id);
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
                active_workspace,
                workspaces,
                occupied_workspaces,
                tiles,
            });
        }

        let focused_target = self.target_hwnd();
        let live_windows = snapshot_windows_cached(&self.config, &self.displays, &mut self.proc_cache);
        let mut windows_out = Vec::new();
        for w in live_windows {
            let is_tiled = self.hwnd_to_slot.contains_key(&w.hwnd);
            let is_manual_float = self.manual_floats.contains(&w.hwnd);
            let is_pinned = self.pinned_hwnds.contains(&w.hwnd);
            if !is_tiled && !is_manual_float && !is_pinned {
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
                floated: (is_manual_float || is_pinned) && !is_tiled,
                pinned: is_pinned,
                focused: focused_target == Some(w.hwnd),
            });
        }
        // Tiled windows first, grouped by monitor, then manually floated/pinned windows.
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

        let (vd_idx, vd_cnt) = self
            .virtual_desktops
            .desktop_ordinal(&self.active_virtual_desktop);

        FlyoutSnapshot {
            version: env!("CARGO_PKG_VERSION"),
            paused: self.paused,
            fullscreen_suppressed: self.fullscreen_suppressed,
            builtin_paused: self.builtin_paused,
            layout: self.config.settings.layout,
            gaps_inner: self.config.settings.gaps.inner,
            gaps_outer: self.config.settings.gaps.outer,
            single_window_max_width: self.config.settings.single_window_max_width,
            auto_pause_fullscreen: self.config.settings.auto_pause_fullscreen,
            pause_on_builtin_display: self.config.settings.pause_on_builtin_display,
            workspace_mode: self.config.settings.workspace_mode,
            window_memory: self.config.settings.window_memory,
            window_memory_apps: self.window_memory.app_count(),
            window_overlay: self.config.labs.window_overlay,
            virtual_desktop_index: vd_idx,
            virtual_desktop_count: vd_cnt,
            restore_on_quit: self.config.settings.restore_on_quit,
            focus_follows_mouse: self.config.settings.focus_follows_mouse,
            mouse_follows_focus: self.config.settings.mouse_follows_focus,
            recent_focus: self.config.settings.recent_focus,
            show_hud: self.config.settings.show_hud,
            hud_position: self.config.settings.hud_position,
            tiled_count: self.hwnd_to_slot.len(),
            manual_float_count: self.manual_floats.len(),
            pinned_count: self.pinned_hwnds.len(),
            scratchpad_count: self.scratchpad.len(),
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

    pub fn toggle_hud_position(&mut self) -> String {
        self.config.settings.hud_position = self.config.settings.hud_position.toggle();
        self.persist_settings_notice(format!("HUD edge: {}", self.config.settings.hud_position.as_str()))
    }

    pub fn toggle_recent_focus(&mut self) -> String {
        self.config.settings.recent_focus = !self.config.settings.recent_focus;
        let state = if self.config.settings.recent_focus { "on" } else { "off" };
        self.persist_settings_notice(format!("Recent focus: {state}"))
    }

    pub fn cycle_mouse_follows_focus(&mut self) -> String {
        self.config.settings.mouse_follows_focus = self.config.settings.mouse_follows_focus.cycle();
        self.persist_settings_notice(format!(
            "Pointer follow: {}",
            self.config.settings.mouse_follows_focus.as_str()
        ))
    }

    pub fn toggle_pause_on_builtin(&mut self) -> String {
        self.config.settings.pause_on_builtin_display = !self.config.settings.pause_on_builtin_display;
        if !self.config.settings.pause_on_builtin_display {
            self.builtin_paused = false;
        }
        if !self.paused {
            self.reconcile_all(true);
        }
        let state = if self.config.settings.pause_on_builtin_display { "on" } else { "off" };
        self.persist_settings_notice(format!("Pause on built-in: {state}"))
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
                let active_workspace = self.active_workspace_for(&d.id);
                let workspaces = self.workspaces_for_monitor(&d.id);
                let occupied_workspaces = self.occupied_workspaces_for_monitor(&d.id);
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
                    "active_workspace": active_workspace,
                    "workspaces": workspaces,
                    "occupied_workspaces": occupied_workspaces,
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

        let (vd_idx, vd_cnt) = self
            .virtual_desktops
            .desktop_ordinal(&self.active_virtual_desktop);

        serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "daemon_running": true,
            "paused": self.paused,
            "fullscreen_suppressed": self.fullscreen_suppressed,
            "builtin_paused": self.builtin_paused,
            "displays_asleep": self.displays_asleep,
            "layout": self.config.settings.layout.as_str(),
            "workspace_mode": self.config.settings.workspace_mode.as_str(),
            "parked_workspace_windows": self.parked_workspace_hwnds.len(),
            "virtual_desktop": {
                "id": self.active_virtual_desktop,
                "index": vd_idx,
                "count": vd_cnt,
                "com_available": self.virtual_desktops.is_available(),
                "tracked_desktops": self.virtual_desktop_snapshots.len() + 1,
            },
            "window_memory": {
                "enabled": self.config.settings.window_memory,
                "apps": self.window_memory.app_count(),
                "windows": self.window_memory.window_count(),
            },
            "window_overlay": self.config.labs.window_overlay,
            "displays": self.displays.len(),
            "tiled_windows": self.hwnd_to_slot.len(),
            "managed_windows": self.hwnd_to_slot.len() + self.manual_floats.len(),
            "manual_floats": self.manual_floats.len(),
            "pinned_windows": self.pinned_hwnds.len(),
            "scratchpad_windows": self.scratchpad.len(),
            "learned_minimums": self.minimum_sizes.len(),
            "uipi_skipped": self.access_denied_hwnds.len(),
            "proc_cache_entries": self.proc_cache.len(),
            "show_hud": self.config.settings.show_hud,
            "hud_position": self.config.settings.hud_position.as_str(),
            "auto_pause_fullscreen": self.config.settings.auto_pause_fullscreen,
            "pause_on_builtin_display": self.config.settings.pause_on_builtin_display,
            "restore_on_quit": self.config.settings.restore_on_quit,
            "focus_follows_mouse": self.config.settings.focus_follows_mouse,
            "mouse_follows_focus": self.config.settings.mouse_follows_focus.as_str(),
            "recent_focus": self.config.settings.recent_focus,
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
                "token_required": !self.config.settings.effective_remote_token().is_empty(),
                "origin_csrf_protected": true,
            },
            "config_path": config::config_path(),
            "session_path": config::session_path(),
            "pipe_name": crate::win32::ipc::PIPE_NAME,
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

        let mut items = Vec::new();
        for w in &live {
            let slot_id = self.hwnd_to_slot.get(&w.hwnd).map(|s| s.0);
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
                && !w.title.to_ascii_lowercase().contains(eq)
            {
                continue;
            }

            let rule_match =
                self.config
                    .rule_for(&w.exe, &w.class, &w.title, w.aumid.as_deref());
            items.push(serde_json::json!({
                "hwnd": w.hwnd,
                "hwnd_hex": format!("{:#010x}", w.hwnd),
                "pid": w.pid,
                "exe": w.exe,
                "class": w.class,
                "title": w.title,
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
                "pinned": self.pinned_hwnds.contains(&w.hwnd),
                "in_scratchpad": self.is_in_scratchpad(w.hwnd),
                "monocle": monocle,
                "uipi_skipped": uipi_skipped,
                "focused": focused_hwnd == Some(w.hwnd),
                "is_minimized": w.is_minimized,
                "is_maximized": w.is_maximized,
                "is_topmost": w.is_topmost,
                "is_resizable": w.is_resizable,
                "eligibility": w.eligibility,
                "matched_rule": rule_match,
            }));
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
                        serde_json::json!({
                            "hwnd": hwnd,
                            "hwnd_hex": format!("{:#010x}", hwnd),
                            "exe": w.exe,
                            "title": w.title,
                            "focused": focused_hwnd == Some(hwnd),
                            "rect": w.visible_rect,
                        })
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

    fn resolve_agent_target_hwnd(&mut self, args: &serde_json::Value) -> Option<u32> {
        if let Some(h) = parse_hwnd_arg(args.get("hwnd")) {
            return Some(h);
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
            for w in &live {
                let exe_ok = app_q.as_deref().is_none_or(|q| {
                    w.exe.to_ascii_lowercase().contains(q)
                        || w.exe
                            .strip_suffix(".exe")
                            .is_some_and(|stem| stem.to_ascii_lowercase().contains(q))
                });
                let title_ok = title_q
                    .as_deref()
                    .is_none_or(|q| w.title.to_ascii_lowercase().contains(q));
                if exe_ok && title_ok {
                    return Some(w.hwnd);
                }
            }
            return None;
        }
        self.target_hwnd()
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
                let Some(hwnd) = self.resolve_agent_target_hwnd(args) else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "window_not_found" }),
                        false,
                    );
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
                if dir_s == "last" || dir_s == "back" {
                    let reply = self.cmd_focus_last();
                    return (
                        reply.ok,
                        serde_json::json!({
                            "ok": reply.ok,
                            "operation": "focus",
                            "direction": "last",
                            "message": reply.message,
                            "focused_hwnd": self.target_hwnd(),
                        }),
                        false,
                    );
                }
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
                    let reply = self.cmd_focus_cycle(prev);
                    return (
                        reply.ok,
                        serde_json::json!({
                            "ok": reply.ok,
                            "operation": "focus",
                            "direction": if prev { "prev" } else { "next" },
                            "focused_hwnd": self.target_hwnd(),
                            "message": reply.message,
                        }),
                        false,
                    );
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
                let Some(first_hwnd) = self.resolve_agent_target_hwnd(args) else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "window_not_found" }),
                        false,
                    );
                };
                return self.swap_two_hwnds(first_hwnd, second_hwnd);
            }

            if explicit_hwnd.is_some() || has_app_query {
                let Some(hwnd) = self.resolve_agent_target_hwnd(args) else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "window_not_found" }),
                        false,
                    );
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

    fn swap_adjacent_in_tree(&mut self, previous: bool) -> (bool, serde_json::Value, bool) {
        let Some(fg) = self.target_hwnd() else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "no_focused_window" }),
                false,
            );
        };
        let (Some(&slot), Some(mon_id)) = (
            self.hwnd_to_slot.get(&fg),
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
            self.hwnd_to_slot.get(&first),
            self.hwnd_to_monitor.get(&first).cloned(),
        ) else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "first_window_not_tiled", "hwnd": first }),
                false,
            );
        };
        let (Some(&slot_b), Some(mon_b)) = (
            self.hwnd_to_slot.get(&second),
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

        if action == "scratchpad_toggle" {
            let reply = self.cmd_scratchpad_toggle();
            return (
                reply.ok,
                serde_json::json!({
                    "ok": reply.ok,
                    "action": "scratchpad_toggle",
                    "scratchpad_count": self.scratchpad.len(),
                    "message": reply.message,
                }),
                false,
            );
        }

        if action == "switch_workspace" {
            let ws_arg = args
                .get("workspace")
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| "next".to_owned());
            let reply = self.cmd_workspace_switch_arg(&ws_arg);
            return (
                reply.ok,
                serde_json::json!({
                    "ok": reply.ok,
                    "action": "switch_workspace",
                    "workspace": ws_arg,
                    "message": reply.message,
                    "workspaces": self.agent_workspaces_json(),
                }),
                false,
            );
        }

        let Some(hwnd) = self.resolve_agent_target_hwnd(args) else {
            return (
                false,
                serde_json::json!({ "ok": false, "error": "window_not_found" }),
                false,
            );
        };

        match action.as_str() {
            "pin" => {
                if self.pinned_hwnds.contains(&hwnd) {
                    return (
                        true,
                        serde_json::json!({ "ok": true, "action": "pin", "hwnd": hwnd, "pinned": true, "message": "already pinned" }),
                        false,
                    );
                }
                let reply = self.toggle_pin_hwnd(hwnd);
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "pin", "hwnd": hwnd, "pinned": self.pinned_hwnds.contains(&hwnd), "message": reply.message }),
                    false,
                )
            }
            "unpin" => {
                if !self.pinned_hwnds.contains(&hwnd) {
                    return (
                        true,
                        serde_json::json!({ "ok": true, "action": "unpin", "hwnd": hwnd, "pinned": false, "message": "not pinned" }),
                        false,
                    );
                }
                let reply = self.toggle_pin_hwnd(hwnd);
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "unpin", "hwnd": hwnd, "pinned": self.pinned_hwnds.contains(&hwnd), "message": reply.message }),
                    false,
                )
            }
            "toggle_pin" => {
                let reply = self.toggle_pin_hwnd(hwnd);
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "toggle_pin", "hwnd": hwnd, "pinned": self.pinned_hwnds.contains(&hwnd), "message": reply.message }),
                    false,
                )
            }
            "move_to_workspace" => {
                let ws_arg = args
                    .get("workspace")
                    .and_then(|v| {
                        v.as_str()
                            .map(str::to_owned)
                            .or_else(|| v.as_u64().map(|n| n.to_string()))
                    });
                let Some(ws_s) = ws_arg else {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "missing_workspace", "hint": "Provide workspace (1..=10, next, or prev)." }),
                        false,
                    );
                };
                let follow = args
                    .get("follow")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(self.config.settings.workspace_move_follows);
                let reply = self.cmd_workspace_move_arg(hwnd, &ws_s, follow);
                (
                    reply.ok,
                    serde_json::json!({
                        "ok": reply.ok,
                        "action": "move_to_workspace",
                        "hwnd": hwnd,
                        "workspace": ws_s,
                        "follow": follow,
                        "message": reply.message,
                    }),
                    false,
                )
            }
            "scratchpad_mark" => {
                let _ = self.focus_specific_hwnd(hwnd);
                let reply = self.cmd_scratchpad_mark();
                (
                    reply.ok,
                    serde_json::json!({ "ok": reply.ok, "action": "scratchpad_mark", "hwnd": hwnd, "scratchpad_count": self.scratchpad.len(), "message": reply.message }),
                    false,
                )
            }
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
                    self.hwnd_to_slot.get(&hwnd),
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
                let is_tiled = self.hwnd_to_slot.contains_key(&hwnd);
                let is_manual_float = self.manual_floats.contains(&hwnd);
                let is_uipi_skipped = self.access_denied_hwnds.contains(&hwnd);
                let excluded = !is_tiled
                    || is_manual_float
                    || is_uipi_skipped
                    || w.eligibility != WindowEligibility::Tileable;
                (
                    true,
                    serde_json::json!({
                        "ok": true,
                        "action": "close_excluded_check",
                        "non_destructive": true,
                        "hwnd": w.hwnd,
                        "hwnd_hex": format!("{:#010x}", w.hwnd),
                        "exe": w.exe,
                        "class": w.class,
                        "title": w.title,
                        "aumid": w.aumid,
                        "eligibility": w.eligibility,
                        "is_tiled": is_tiled,
                        "is_manual_float": is_manual_float,
                        "is_uipi_skipped": is_uipi_skipped,
                        "excluded_from_tiling": excluded,
                        "matched_user_rule": user_rule,
                        "matched_builtin_rule": builtin_rule,
                        "monitor_id": w.monitor_id,
                    }),
                    false,
                )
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
            && let Err(e) = config::save_settings(&config::config_path(), &self.config.settings)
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
                    workspace: None,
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
                    self.config
                        .settings
                        .ignore_monitors
                        .retain(|m| !m.eq_ignore_ascii_case(&mon));
                    let _ = config::save_settings(&path, &self.config.settings);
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
                    Some("pin") => Some(config::RuleAction::Pin),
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
                let workspace = args
                    .get("workspace")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|n| u8::try_from(n).ok())
                    .and_then(normalize_workspace_id);
                let rule = config::WindowRule {
                    exe,
                    class,
                    title_contains,
                    aumid,
                    action: rule_action,
                    monitor,
                    workspace,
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
                let mut updated = Vec::new();
                if let Some(layout_s) = src.get("layout").and_then(serde_json::Value::as_str) {
                    match LayoutMode::from_str(layout_s) {
                        Ok(m) => {
                            self.config.settings.layout = m;
                            updated.push("layout");
                        }
                        Err(e) => {
                            return (
                                false,
                                serde_json::json!({ "ok": false, "error": "invalid_layout", "detail": e }),
                                false,
                            );
                        }
                    }
                }
                if let Some(v) = src
                    .get("single_window_max_width")
                    .and_then(serde_json::Value::as_i64)
                {
                    self.config.settings.single_window_max_width = (v as i32).clamp(0, 3840);
                    updated.push("single_window_max_width");
                }
                if let Some(v) = src
                    .get("single_window_max_height")
                    .and_then(serde_json::Value::as_i64)
                {
                    self.config.settings.single_window_max_height = (v as i32).clamp(0, 2160);
                    updated.push("single_window_max_height");
                }
                if let Some(v) = src.get("resize_step").and_then(serde_json::Value::as_i64) {
                    self.config.settings.resize_step = (v as i32).clamp(10, 500);
                    updated.push("resize_step");
                }
                if let Some(v) = src
                    .get("inner_gap")
                    .or_else(|| src.get("gaps").and_then(|g| g.get("inner")))
                    .and_then(serde_json::Value::as_i64)
                {
                    self.config.settings.gaps.inner =
                        (v as i32).clamp(0, crate::core::spacing::INNER_MAX);
                    updated.push("gaps.inner");
                }
                if let Some(v) = src
                    .get("outer_gap")
                    .or_else(|| src.get("gaps").and_then(|g| g.get("outer")))
                    .and_then(serde_json::Value::as_i64)
                {
                    self.config.settings.gaps.outer =
                        (v as i32).clamp(0, crate::core::spacing::EDGE_MAX);
                    updated.push("gaps.outer");
                }
                if let Some(v) = src
                    .get("focus_follows_mouse")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.focus_follows_mouse = v;
                    updated.push("focus_follows_mouse");
                }
                if let Some(mff) = src.get("mouse_follows_focus") {
                    if let Some(b) = mff.as_bool() {
                        self.config.settings.mouse_follows_focus = if b {
                            MouseFollowsFocus::Window
                        } else {
                            MouseFollowsFocus::Off
                        };
                        updated.push("mouse_follows_focus");
                    } else if let Some(s) = mff.as_str().and_then(MouseFollowsFocus::parse) {
                        self.config.settings.mouse_follows_focus = s;
                        updated.push("mouse_follows_focus");
                    }
                }
                if let Some(v) = src.get("recent_focus").and_then(serde_json::Value::as_bool) {
                    self.config.settings.recent_focus = v;
                    updated.push("recent_focus");
                }
                if let Some(v) = src
                    .get("pause_on_builtin_display")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.pause_on_builtin_display = v;
                    if !v {
                        self.builtin_paused = false;
                    }
                    updated.push("pause_on_builtin_display");
                }
                let mut reload_hk = false;
                if let Some(v) = src
                    .get("workspace_mode")
                    .and_then(serde_json::Value::as_str)
                    .and_then(WorkspaceMode::parse)
                {
                    if !v.is_enabled() {
                        self.unpark_all_workspace_windows();
                    }
                    self.config.settings.workspace_mode = v;
                    self.ensure_default_active_workspaces();
                    reload_hk = true;
                    updated.push("workspace_mode");
                }
                if let Some(v) = src
                    .get("workspace_move_follows")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.workspace_move_follows = v;
                    updated.push("workspace_move_follows");
                }
                if let Some(v) = src
                    .get("window_memory")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.window_memory = v;
                    updated.push("window_memory");
                }
                if let Some(v) = src
                    .get("window_overlay")
                    .or_else(|| src.get("labs").and_then(|l| l.get("window_overlay")))
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.labs.window_overlay = v;
                    let _ = config::save_labs(&config::config_path(), &self.config.labs);
                    reload_hk = true;
                    updated.push("labs.window_overlay");
                }
                if let Some(v) = src
                    .get("hud_position")
                    .and_then(serde_json::Value::as_str)
                    .and_then(HudPosition::parse)
                {
                    self.config.settings.hud_position = v;
                    updated.push("hud_position");
                }
                if let Some(v) = src
                    .get("auto_pause_fullscreen")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.auto_pause_fullscreen = v;
                    if !v {
                        self.fullscreen_suppressed = false;
                    }
                    updated.push("auto_pause_fullscreen");
                }
                if let Some(v) = src
                    .get("restore_on_quit")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.restore_on_quit = v;
                    updated.push("restore_on_quit");
                }
                if let Some(v) = src
                    .get("use_default_rules")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.use_default_rules = v;
                    updated.push("use_default_rules");
                }
                if let Some(v) = src.get("show_hud").and_then(serde_json::Value::as_bool) {
                    self.config.settings.show_hud = v;
                    updated.push("show_hud");
                }
                if let Some(v) = src
                    .get("preview_opacity")
                    .and_then(serde_json::Value::as_u64)
                {
                    self.config.settings.preview_opacity = v.min(255) as u8;
                    updated.push("preview_opacity");
                }
                if let Some(v) = src
                    .get("preview_color")
                    .and_then(serde_json::Value::as_str)
                {
                    self.config.settings.preview_color = v.trim().to_owned();
                    updated.push("preview_color");
                }
                if let Some(v) = src
                    .get("agent_mcp_enabled")
                    .and_then(serde_json::Value::as_bool)
                {
                    self.config.settings.agent_mcp_enabled = v;
                    updated.push("agent_mcp_enabled");
                }
                if let Some(v) = src
                    .get("agent_mcp_port")
                    .and_then(serde_json::Value::as_u64)
                {
                    if (1024..=65535).contains(&v) {
                        self.config.settings.agent_mcp_port = v as u16;
                        updated.push("agent_mcp_port");
                    } else {
                        return (
                            false,
                            serde_json::json!({ "ok": false, "error": "invalid_port", "hint": "agent_mcp_port must be 1024..=65535" }),
                            false,
                        );
                    }
                }
                if let Some(v) = src
                    .get("agent_bind_host")
                    .and_then(serde_json::Value::as_str)
                {
                    self.config.settings.agent_bind_host = v.trim().to_owned();
                    updated.push("agent_bind_host");
                }

                if updated.is_empty() {
                    return (
                        false,
                        serde_json::json!({ "ok": false, "error": "no_recognized_settings" }),
                        false,
                    );
                }

                if let Err(e) =
                    config::save_settings(&config::config_path(), &self.config.settings)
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
                    reload_hk,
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

fn remove_slot_from_tree(tree: &mut LayoutTree, slot: SlotId, mode: LayoutMode) {
    let remaining: Vec<SlotId> = tree.slots().into_iter().filter(|&s| s != slot).collect();
    let _ = tree.sync_near(
        Axis::Horizontal,
        &remaining,
        None,
        mode,
        Rect::new(0, 0, 1920, 1080),
    );
}

fn opt_trimmed_str(val: &serde_json::Value, key: &str) -> Option<String> {
    val.get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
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
    let resolved = cfg.resolved_hotkeys();
    // Present the primary intuitive rows in a clean, readable order (grouping H/J/K/L & 1..0 cleanly).
    let mut rows: Vec<(String, String)> = Vec::new();
    let has_ws_switch = ["alt+1", "alt+2", "alt+3"]
        .iter()
        .all(|k| resolved.get(*k).is_some_and(|v| v.starts_with("workspace switch ")));
    let has_ws_move = ["alt+shift+1", "alt+shift+2", "alt+shift+3"]
        .iter()
        .all(|k| resolved.get(*k).is_some_and(|v| v.starts_with("workspace move ")));
    let has_hjkl_focus = ["alt+h", "alt+j", "alt+k", "alt+l"]
        .iter()
        .all(|k| resolved.get(*k).is_some_and(|v| v.starts_with("focus ")));
    let has_hjkl_move = ["alt+shift+h", "alt+shift+j", "alt+shift+k", "alt+shift+l"]
        .iter()
        .all(|k| resolved.get(*k).is_some_and(|v| v.starts_with("move ")));

    if has_ws_switch {
        rows.push(("Alt+1..0".into(), "Switch workspace (1..5 Primary, 6..0 Secondary)".into()));
    }
    if has_ws_move {
        rows.push(("Alt+Shift+1..0".into(), "Send window to workspace 1..10".into()));
    }
    if cfg.labs.window_overlay {
        rows.push(("Hold Alt+Shift".into(), "Show window action cards overlay".into()));
    }
    if has_hjkl_focus {
        rows.push(("Alt+H/J/K/L".into(), "Focus tile (crosses monitors)".into()));
    }
    if has_hjkl_move {
        rows.push(("Alt+Shift+H/J/K/L".into(), "Swap or move tile".into()));
    }

    let ordered_keys: &[(&str, &str)] = &[
        ("alt+[", "Previous workspace on display"),
        ("alt+]", "Next workspace on display"),
        ("alt+shift+backspace", "Workspace back-and-forth"),
        ("alt+`", "Cycle next window (tiles + floats)"),
        ("alt+shift+`", "Cycle previous window"),
        ("alt+backspace", "Focus previous window (back & forth)"),
        ("alt+shift+enter", "Promote tile to primary slot"),
        ("alt+shift+/", "Rotate tiles on monitor"),
        ("alt+shift+n", "Focus next monitor"),
        ("alt+shift+space", "Toggle float on focused tile"),
        ("alt+ctrl+space", "Float & remember app rule"),
        ("alt+shift+t", "Pin / unpin window always-on-top"),
        ("alt+\\", "Summon / hide Scratchpad window"),
        ("alt+shift+\\", "Send window to / from Scratchpad"),
        ("alt+shift+f", "Toggle stacked Monocle fullscreen"),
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
        let is_ws_digit = (has_ws_switch && lower.starts_with("alt+") && lower.len() == 5 && lower.as_bytes()[4].is_ascii_digit())
            || (has_ws_move && lower.starts_with("alt+shift+") && lower.len() == 11 && lower.as_bytes()[10].is_ascii_digit());
        if is_ws_digit
            || (has_hjkl_focus && matches!(lower.as_str(), "alt+h" | "alt+j" | "alt+k" | "alt+l"))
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

/// Exact Spaceman `scratchpad::summon_frame` geometry: centered on `area` at remembered size or
/// 3/4 of the display, clamped to `[320x240, area]`.
#[must_use]
fn scratchpad_summon_frame(area: Rect, size: Option<(i32, i32)>) -> Rect {
    let (w, h) = size.unwrap_or((area.width * 3 / 4, area.height * 3 / 4));
    let w = w.max(320).min(area.width);
    let h = h.max(240).min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratchpad_summon_frame_centers_at_three_quarters_and_clamps() {
        let area = Rect::new(0, 32, 3840, 2128);
        assert_eq!(
            scratchpad_summon_frame(area, None),
            Rect::new(480, 298, 2880, 1596)
        );
        assert_eq!(
            scratchpad_summon_frame(area, Some((1200, 800))),
            Rect::new(1320, 696, 1200, 800)
        );
        assert_eq!(
            scratchpad_summon_frame(area, Some((9999, 9999))),
            area
        );
    }
}
