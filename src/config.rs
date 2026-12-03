//! TOML configuration, per-monitor overrides, app routing rules, hotkey bindings, and
//! comment-preserving persistence.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};

use crate::core::workspaces::{WorkspaceMode, normalize_workspace_id};
use crate::core::{LayoutMode, Spacing};
use crate::defaults;

pub const DEFAULT_AGENT_MCP_PORT: u16 = 18439;
pub const DEFAULT_AGENT_BIND_HOST: &str = "127.0.0.1";

static LAST_SELF_WRITE_MS: AtomicU64 = AtomicU64::new(0);

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Returns true if SpaceWin itself wrote `config.toml` within the last `window_ms` milliseconds.
#[must_use]
pub fn was_recently_self_written(window_ms: u64) -> bool {
    let last = LAST_SELF_WRITE_MS.load(Ordering::Relaxed);
    last != 0 && now_epoch_ms().saturating_sub(last) <= window_ms
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Float,
    Pin,
    Tile,
    Ignore,
}

/// Where the transient Action HUD capsule sits on the active display (`settings.hud_position`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HudPosition {
    #[default]
    Top,
    Bottom,
}

impl HudPosition {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Bottom => "bottom",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "top" => Some(Self::Top),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }

    #[must_use]
    pub const fn toggle(self) -> Self {
        match self {
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

/// Spaceman-compatible pointer follow modes (`settings.mouse_follows_focus`).
/// Accepts both legacy booleans (`false` -> `Off`, `true` -> `Window`) and `"off" | "display" | "window"`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MouseFollowsFocus {
    #[default]
    Off,
    Display,
    Window,
}

impl MouseFollowsFocus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Display => "display",
            Self::Window => "window",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "none" => Some(Self::Off),
            "display" | "monitor" => Some(Self::Display),
            "window" | "true" | "always" => Some(Self::Window),
            _ => None,
        }
    }

    #[must_use]
    pub const fn cycle(self) -> Self {
        match self {
            Self::Off => Self::Display,
            Self::Display => Self::Window,
            Self::Window => Self::Off,
        }
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

impl Serialize for MouseFollowsFocus {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MouseFollowsFocus {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = MouseFollowsFocus;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("boolean or one of \"off\", \"display\", \"window\"")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(if v {
                    MouseFollowsFocus::Window
                } else {
                    MouseFollowsFocus::Off
                })
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                MouseFollowsFocus::parse(v).ok_or_else(|| {
                    E::invalid_value(serde::de::Unexpected::Str(v), &"off, display, or window")
                })
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowRule {
    #[serde(default)]
    pub exe: Option<String>,
    #[serde(default)]
    pub class: Option<String>,
    #[serde(default)]
    pub title_contains: Option<String>,
    #[serde(default)]
    pub aumid: Option<String>,
    #[serde(default)]
    pub action: Option<RuleAction>,
    /// Optional target monitor name/path substring to route matching windows on first sight
    /// (e.g. `"DELL"`, `"Built-in"`, `"SudoMaker"`).
    #[serde(default)]
    pub monitor: Option<String>,
    /// Optional target numbered workspace (`1..=10`) to route matching windows on first sight.
    #[serde(default)]
    pub workspace: Option<u8>,
}

impl WindowRule {
    #[must_use]
    pub fn matches(&self, exe: &str, class: &str, title: &str, aumid: Option<&str>) -> bool {
        if self.exe.is_none()
            && self.class.is_none()
            && self.title_contains.is_none()
            && self.aumid.is_none()
        {
            return false;
        }
        if let Some(rule_exe) = &self.exe
            && !exe.eq_ignore_ascii_case(rule_exe)
        {
            return false;
        }
        if let Some(rule_class) = &self.class
            && class != rule_class
        {
            return false;
        }
        if let Some(needle) = &self.title_contains {
            let title_lower = title.to_ascii_lowercase();
            let needle_lower = needle.to_ascii_lowercase();
            if !title_lower.contains(&needle_lower) {
                return false;
            }
        }
        if let Some(rule_aumid) = &self.aumid {
            let Some(actual) = aumid else {
                return false;
            };
            if !actual
                .to_ascii_lowercase()
                .contains(&rule_aumid.to_ascii_lowercase())
            {
                return false;
            }
        }
        true
    }

    #[must_use]
    pub fn display_summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(e) = &self.exe {
            parts.push(e.clone());
        }
        if let Some(c) = &self.class {
            parts.push(format!("class:{c}"));
        }
        if let Some(t) = &self.title_contains {
            parts.push(format!("title~{t}"));
        }
        if let Some(a) = &self.aumid {
            parts.push(format!("aumid~{a}"));
        }
        let target = parts.join(" & ");
        let mut effects = Vec::new();
        if let Some(act) = self.action {
            effects.push(match act {
                RuleAction::Float => "float",
                RuleAction::Pin => "pin",
                RuleAction::Tile => "tile",
                RuleAction::Ignore => "ignore",
            });
        }
        if let Some(ws) = self.workspace.and_then(normalize_workspace_id) {
            effects.push(match ws {
                1 => "ws 1",
                2 => "ws 2",
                3 => "ws 3",
                4 => "ws 4",
                5 => "ws 5",
                6 => "ws 6",
                7 => "ws 7",
                8 => "ws 8",
                9 => "ws 9",
                _ => "ws 10",
            });
        }
        if let Some(mon) = &self.monitor {
            return if effects.is_empty() {
                format!("{target} -> {mon}")
            } else {
                format!("{target} ({} -> {mon})", effects.join(","))
            };
        }
        if effects.is_empty() {
            target
        } else {
            format!("{target} ({})", effects.join(","))
        }
    }
}

/// Per-monitor layout, spacing, centering, and ignore overrides (`[[monitors]]` in `config.toml`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct MonitorOverride {
    /// Substring match against monitor friendly name, CCD device path, or `"Built-in"`.
    #[serde(rename = "match")]
    pub match_name: String,
    pub layout: Option<LayoutMode>,
    pub inner_gap: Option<i32>,
    pub outer_gap: Option<i32>,
    pub single_window_max_width: Option<i32>,
    pub single_window_max_height: Option<i32>,
    pub ignore: Option<bool>,
}

impl MonitorOverride {
    #[must_use]
    pub fn matches(&self, friendly_name: &str, device_path: &str, is_builtin: bool) -> bool {
        let needle = self.match_name.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return false;
        }
        let name_l = friendly_name.to_ascii_lowercase();
        let path_l = device_path.to_ascii_lowercase();
        if name_l.contains(&needle) || path_l.contains(&needle) {
            return true;
        }
        is_builtin && matches!(needle.as_str(), "built-in" | "builtin" | "built-in display" | "internal")
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct GapsConfig {
    pub inner: i32,
    pub outer: i32,
    pub top: Option<i32>,
    pub bottom: Option<i32>,
    pub left: Option<i32>,
    pub right: Option<i32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct SettingsConfig {
    pub layout: LayoutMode,
    pub gaps: GapsConfig,
    /// Center a lone tile on wide displays at this logical DIP width (0 = off, e.g. 2560 on 4K).
    pub single_window_max_width: i32,
    /// Center a lone tile at this logical DIP height (0 = off).
    pub single_window_max_height: i32,
    /// Step in logical DIPs for Alt+- / Alt+= keyboard resizes (default 50, matching Spaceman).
    pub resize_step: i32,
    pub focus_follows_mouse: bool,
    /// Pointer follow mode on explicit keyboard focus (`"off" | "display" | "window"`, or legacy bool).
    pub mouse_follows_focus: MouseFollowsFocus,
    /// Prefer the most recently focused bordering neighbor on directional focus (Spaceman recent_focus).
    pub recent_focus: bool,
    /// Auto-pause tiling when only the laptop's built-in display is connected (Spaceman parity).
    pub pause_on_builtin_display: bool,
    /// Numbered workspace lane mode: `"spaceman"` (`1..5` Primary / `6..10` Secondary),
    /// `"per_monitor"`, or `"disabled"`.
    pub workspace_mode: WorkspaceMode,
    /// Whether `Alt+Shift+1..0` follows the moved window to the destination workspace.
    pub workspace_move_follows: bool,
    /// Remember per-app `(exe, title)` monitor, workspace, float, and pin placement across relaunches.
    pub window_memory: bool,
    pub auto_pause_fullscreen: bool,
    pub restore_on_quit: bool,
    pub use_default_rules: bool,
    /// Transient OLED-safe action HUD pill shown briefly (~850ms) on keyboard chords & mode changes.
    pub show_hud: bool,
    /// Screen edge for the transient Action HUD capsule (`"top"` or `"bottom"`).
    pub hud_position: HudPosition,
    /// Drag drop-zone preview opacity (0..=255, shown ONLY while actively dragging).
    pub preview_opacity: u8,
    /// Hex RGB color for the drag drop-zone preview fill (e.g. "#3B82F6").
    pub preview_color: String,
    /// Optional monitor name or device-path substrings to leave untiled (e.g. ["SudoMaker"]).
    pub ignore_monitors: Vec<String>,
    /// Master kill switch for embedded Streamable HTTP MCP & REST API v1 (default true).
    pub agent_mcp_enabled: bool,
    /// Loopback TCP port for embedded Streamable HTTP MCP / REST / OpenAPI / SSE (default 18439).
    pub agent_mcp_port: u16,
    /// Bind host for embedded MCP server (default "127.0.0.1"; non-loopback requires agent_remote_token).
    pub agent_bind_host: String,
    /// Optional Bearer token for MCP / REST authentication (override via SPACEWIN_MCP_TOKEN).
    pub agent_remote_token: String,
}

impl Default for SettingsConfig {
    fn default() -> Self {
        Self {
            layout: LayoutMode::Dwindle,
            gaps: GapsConfig::default(),
            single_window_max_width: 0,
            single_window_max_height: 0,
            resize_step: 50,
            focus_follows_mouse: false,
            mouse_follows_focus: MouseFollowsFocus::Off,
            recent_focus: true,
            pause_on_builtin_display: false,
            workspace_mode: WorkspaceMode::Spaceman,
            workspace_move_follows: false,
            window_memory: true,
            auto_pause_fullscreen: true,
            restore_on_quit: true,
            use_default_rules: true,
            show_hud: true,
            hud_position: HudPosition::Top,
            preview_opacity: 76,
            preview_color: "#3B82F6".to_owned(),
            ignore_monitors: Vec::new(),
            agent_mcp_enabled: true,
            agent_mcp_port: DEFAULT_AGENT_MCP_PORT,
            agent_bind_host: DEFAULT_AGENT_BIND_HOST.to_owned(),
            agent_remote_token: String::new(),
        }
    }
}

impl SettingsConfig {
    #[must_use]
    pub fn effective_mcp_port(&self) -> u16 {
        if let Ok(raw) = std::env::var("SPACEWIN_MCP_PORT")
            && let Ok(port) = raw.trim().parse::<u16>()
            && port > 0
        {
            return port;
        }
        if self.agent_mcp_port > 0 {
            self.agent_mcp_port
        } else {
            DEFAULT_AGENT_MCP_PORT
        }
    }

    #[must_use]
    pub fn effective_remote_token(&self) -> String {
        if let Ok(raw) = std::env::var("SPACEWIN_MCP_TOKEN") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        self.agent_remote_token.trim().to_owned()
    }

    #[must_use]
    pub fn effective_bind_host(&self) -> String {
        if let Ok(raw) = std::env::var("SPACEWIN_MCP_HOST") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        let host = self.agent_bind_host.trim();
        if host.is_empty() {
            DEFAULT_AGENT_BIND_HOST.to_owned()
        } else {
            host.to_owned()
        }
    }

    #[must_use]
    pub fn spacing(&self) -> Spacing {
        build_spacing(
            self.gaps,
            self.single_window_max_width,
            self.single_window_max_height,
        )
    }

    #[must_use]
    pub fn preview_rgb(&self) -> (u8, u8, u8) {
        parse_hex_rgb(&self.preview_color).unwrap_or((0x3B, 0x82, 0xF6))
    }

    #[must_use]
    pub fn ignores_monitor(&self, friendly_name: &str, device_path: &str) -> bool {
        let name_l = friendly_name.to_ascii_lowercase();
        let path_l = device_path.to_ascii_lowercase();
        self.ignore_monitors.iter().any(|needle| {
            let n = needle.trim().to_ascii_lowercase();
            !n.is_empty() && (name_l.contains(&n) || path_l.contains(&n))
        })
    }
}

fn build_spacing(g: GapsConfig, max_w: i32, max_h: i32) -> Spacing {
    Spacing {
        inner: g.inner.clamp(0, crate::core::spacing::INNER_MAX),
        top: g.top.unwrap_or(g.outer).clamp(0, crate::core::spacing::EDGE_MAX),
        bottom: g.bottom.unwrap_or(g.outer).clamp(0, crate::core::spacing::EDGE_MAX),
        left: g.left.unwrap_or(g.outer).clamp(0, crate::core::spacing::EDGE_MAX),
        right: g.right.unwrap_or(g.outer).clamp(0, crate::core::spacing::EDGE_MAX),
        single_window_max_width: if max_w == 0 {
            0
        } else {
            max_w.clamp(
                crate::core::spacing::MIN_SINGLE,
                crate::core::spacing::MAX_WIDTH_LIMIT,
            )
        },
        single_window_max_height: if max_h == 0 {
            0
        } else {
            max_h.clamp(
                crate::core::spacing::MIN_SINGLE,
                crate::core::spacing::MAX_WIDTH_LIMIT,
            )
        },
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct HotkeysConfig {
    pub enabled: bool,
    pub defaults: bool,
    pub bindings: BTreeMap<String, String>,
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            defaults: true,
            bindings: BTreeMap::new(),
        }
    }
}

impl HotkeysConfig {
    /// Resolve active chord -> command bindings (defaults merged with user overrides;
    /// setting a chord to `"none"` unbinds it).
    #[must_use]
    pub fn resolved_bindings(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        if !self.enabled {
            return map;
        }
        if self.defaults {
            for (chord, cmd) in DEFAULT_HOTKEYS {
                map.insert((*chord).to_owned(), (*cmd).to_owned());
            }
        }
        for (chord, cmd) in &self.bindings {
            let norm = chord.trim().to_ascii_lowercase();
            let val = cmd.trim();
            if val.eq_ignore_ascii_case("none") || val.is_empty() {
                map.remove(&norm);
            } else {
                map.insert(norm, val.to_owned());
            }
        }
        map
    }
}

/// Default Spaceman-compatible Alt-chord bindings, plus `Ctrl+Alt+S` for the SpaceWin tray flyout.
pub const DEFAULT_HOTKEYS: &[(&str, &str)] = &[
    ("alt+h", "focus left"),
    ("alt+j", "focus down"),
    ("alt+k", "focus up"),
    ("alt+l", "focus right"),
    ("alt+`", "focus next"),
    ("alt+shift+`", "focus prev"),
    ("alt+backspace", "focus-last"),
    ("alt+shift+h", "move left"),
    ("alt+shift+j", "move down"),
    ("alt+shift+k", "move up"),
    ("alt+shift+l", "move right"),
    ("alt+shift+enter", "promote"),
    ("alt+shift+/", "rotate"),
    ("alt+shift+n", "focus-monitor next"),
    ("alt+shift+space", "float"),
    ("alt+ctrl+space", "float-remember"),
    ("alt+shift+t", "pin"),
    ("alt+\\", "scratchpad toggle"),
    ("alt+shift+\\", "scratchpad mark"),
    ("alt+shift+f", "fullscreen"),
    ("alt+/", "flip-axis"),
    ("alt+-", "resize shrink"),
    ("alt+=", "resize grow"),
    ("alt+shift+b", "balance"),
    ("alt+shift+r", "retile"),
    ("alt+shift+p", "toggle-pause"),
    ("alt+shift+m", "layout toggle"),
    ("ctrl+alt+s", "toggle-ui"),
];

/// Default Spaceman-compatible workspace chords (automatically enabled when `workspace_mode != "disabled"`).
pub const WORKSPACE_DEFAULT_HOTKEYS: &[(&str, &str)] = &[
    ("alt+1", "workspace switch 1"),
    ("alt+2", "workspace switch 2"),
    ("alt+3", "workspace switch 3"),
    ("alt+4", "workspace switch 4"),
    ("alt+5", "workspace switch 5"),
    ("alt+6", "workspace switch 6"),
    ("alt+7", "workspace switch 7"),
    ("alt+8", "workspace switch 8"),
    ("alt+9", "workspace switch 9"),
    ("alt+0", "workspace switch 10"),
    ("alt+shift+1", "workspace move 1"),
    ("alt+shift+2", "workspace move 2"),
    ("alt+shift+3", "workspace move 3"),
    ("alt+shift+4", "workspace move 4"),
    ("alt+shift+5", "workspace move 5"),
    ("alt+shift+6", "workspace move 6"),
    ("alt+shift+7", "workspace move 7"),
    ("alt+shift+8", "workspace move 8"),
    ("alt+shift+9", "workspace move 9"),
    ("alt+shift+0", "workspace move 10"),
    ("alt+[", "workspace prev"),
    ("alt+]", "workspace next"),
    ("alt+shift+backspace", "workspace back-and-forth"),
];

/// Spaceman-compatible `[labs]` feature flags (`window_overlay` hold-`Alt+Shift` cards).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct LabsConfig {
    /// Hold `Alt+Shift` alone (~180 ms) to show floating quick-action cards over visible windows.
    pub window_overlay: bool,
}

impl Default for LabsConfig {
    fn default() -> Self {
        Self {
            window_overlay: true,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub settings: SettingsConfig,
    pub labs: LabsConfig,
    pub hotkeys: HotkeysConfig,
    pub monitors: Vec<MonitorOverride>,
    pub rules: Vec<WindowRule>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            settings: SettingsConfig::default(),
            labs: LabsConfig::default(),
            hotkeys: HotkeysConfig::default(),
            monitors: Vec::new(),
            rules: Vec::new(),
        }
    }
}

impl Config {
    /// Resolve all effective global hotkeys including Spaceman workspace chords when workspaces are enabled.
    #[must_use]
    pub fn resolved_hotkeys(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        if !self.hotkeys.enabled {
            return map;
        }
        if self.hotkeys.defaults {
            for (chord, cmd) in DEFAULT_HOTKEYS {
                map.insert((*chord).to_owned(), (*cmd).to_owned());
            }
            if self.settings.workspace_mode.is_enabled() {
                for (chord, cmd) in WORKSPACE_DEFAULT_HOTKEYS {
                    map.insert((*chord).to_owned(), (*cmd).to_owned());
                }
            }
        }
        for (chord, cmd) in &self.hotkeys.bindings {
            let norm = chord.trim().to_ascii_lowercase();
            let val = cmd.trim();
            if val.eq_ignore_ascii_case("none") || val.is_empty() {
                map.remove(&norm);
            } else {
                map.insert(norm, val.to_owned());
            }
        }
        map
    }

    /// Return the first matching app workspace-routing rule target (`1..=10`).
    #[must_use]
    pub fn route_workspace_for(
        &self,
        exe: &str,
        class: &str,
        title: &str,
        aumid: Option<&str>,
    ) -> Option<u8> {
        for rule in &self.rules {
            if let Some(ws) = rule.workspace.and_then(normalize_workspace_id)
                && rule.matches(exe, class, title, aumid)
            {
                return Some(ws);
            }
        }
        None
    }

    /// Evaluate first-match-wins user rules, then built-in Windows 11 default rules.
    #[must_use]
    pub fn rule_for(
        &self,
        exe: &str,
        class: &str,
        title: &str,
        aumid: Option<&str>,
    ) -> Option<RuleAction> {
        for rule in &self.rules {
            if rule.matches(exe, class, title, aumid) {
                if let Some(action) = rule.action {
                    return Some(action);
                }
            }
        }
        if self.settings.use_default_rules {
            return defaults::default_rule_for(exe, class, title, aumid);
        }
        None
    }

    /// Return the first matching app monitor-routing rule target (e.g. `"Built-in"`, `"DELL"`).
    #[must_use]
    pub fn route_monitor_for(
        &self,
        exe: &str,
        class: &str,
        title: &str,
        aumid: Option<&str>,
    ) -> Option<&str> {
        for rule in &self.rules {
            if let Some(mon) = rule.monitor.as_deref()
                && !mon.trim().is_empty()
                && rule.matches(exe, class, title, aumid)
            {
                return Some(mon.trim());
            }
        }
        None
    }

    #[must_use]
    pub fn monitor_override(
        &self,
        friendly_name: &str,
        device_path: &str,
        is_builtin: bool,
    ) -> Option<&MonitorOverride> {
        self.monitors
            .iter()
            .find(|m| m.matches(friendly_name, device_path, is_builtin))
    }

    #[must_use]
    pub fn layout_for_monitor(
        &self,
        friendly_name: &str,
        device_path: &str,
        is_builtin: bool,
    ) -> LayoutMode {
        self.monitor_override(friendly_name, device_path, is_builtin)
            .and_then(|m| m.layout)
            .unwrap_or(self.settings.layout)
    }

    #[must_use]
    pub fn spacing_for_monitor(
        &self,
        friendly_name: &str,
        device_path: &str,
        is_builtin: bool,
    ) -> Spacing {
        let Some(ov) = self.monitor_override(friendly_name, device_path, is_builtin) else {
            return self.settings.spacing();
        };
        let mut gaps = self.settings.gaps;
        if let Some(inner) = ov.inner_gap {
            gaps.inner = inner;
        }
        if let Some(outer) = ov.outer_gap {
            gaps.outer = outer;
            gaps.top = None;
            gaps.bottom = None;
            gaps.left = None;
            gaps.right = None;
        }
        let max_w = ov
            .single_window_max_width
            .unwrap_or(self.settings.single_window_max_width);
        let max_h = ov
            .single_window_max_height
            .unwrap_or(self.settings.single_window_max_height);
        build_spacing(gaps, max_w, max_h)
    }

    #[must_use]
    pub fn ignores_monitor(
        &self,
        friendly_name: &str,
        device_path: &str,
        is_builtin: bool,
    ) -> bool {
        if let Some(ov) = self.monitor_override(friendly_name, device_path, is_builtin)
            && let Some(ign) = ov.ignore
        {
            return ign;
        }
        self.settings.ignores_monitor(friendly_name, device_path)
    }

    /// Serialize config to JSON with all secret tokens automatically redacted.
    #[must_use]
    pub fn redacted_json(&self) -> serde_json::Value {
        let token_configured = !self.settings.effective_remote_token().is_empty();
        let mut sanitized = self.clone();
        if !sanitized.settings.agent_remote_token.trim().is_empty() {
            sanitized.settings.agent_remote_token = "***REDACTED***".to_owned();
        }
        let mut val = serde_json::to_value(&sanitized).unwrap_or_else(|_| serde_json::json!({}));
        if let Some(obj) = val.as_object_mut() {
            obj.insert(
                "agent_remote_token_configured".to_owned(),
                serde_json::json!(token_configured),
            );
            obj.insert(
                "effective_mcp_port".to_owned(),
                serde_json::json!(self.settings.effective_mcp_port()),
            );
            obj.insert(
                "effective_bind_host".to_owned(),
                serde_json::json!(self.settings.effective_bind_host()),
            );
            obj.insert(
                "config_path".to_owned(),
                serde_json::json!(config_path().to_string_lossy().to_string()),
            );
        }
        val
    }
}

#[must_use]
pub fn config_dir() -> PathBuf {
    if let Ok(explicit) = std::env::var("SPACEWIN_CONFIG") {
        let p = PathBuf::from(explicit);
        if let Some(parent) = p.parent() {
            return parent.to_path_buf();
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join(".config").join("spacewin");
    }
    PathBuf::from(".")
}

#[must_use]
pub fn config_path() -> PathBuf {
    if let Ok(explicit) = std::env::var("SPACEWIN_CONFIG") {
        return PathBuf::from(explicit);
    }
    config_dir().join("config.toml")
}

#[must_use]
pub fn state_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile)
            .join(".local")
            .join("state")
            .join("spacewin");
    }
    config_dir()
}

#[must_use]
pub fn log_path() -> PathBuf {
    state_dir().join("spacewin.log")
}

#[must_use]
pub fn session_path() -> PathBuf {
    state_dir().join("session.json")
}

#[must_use]
pub fn window_memory_path() -> PathBuf {
    state_dir().join("window-memory.json")
}

pub fn ensure_default_config(path: &Path) -> Result<bool, String> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create config dir {}: {e}", parent.display()))?;
    }
    write_atomic(path, DEFAULT_CONFIG_TOML.as_bytes())?;
    Ok(true)
}

pub fn load_config(path: &Path) -> Result<Config, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let cfg: Config =
        toml::from_str(&raw).map_err(|e| format!("invalid TOML in {}: {e}", path.display()))?;
    if cfg.version != 1 {
        return Err(format!(
            "unsupported config version {} in {} (expected 1)",
            cfg.version,
            path.display()
        ));
    }
    Ok(cfg)
}

pub fn load_or_create_config(path: &Path) -> Result<Config, String> {
    let _ = ensure_default_config(path)?;
    load_config(path)
}

/// Append a `[[rules]]` float entry for `exe` without disturbing comments or formatting.
/// Returns `Ok(true)` if added, `Ok(false)` if an identical rule already exists.
pub fn append_float_rule(path: &Path, exe: &str) -> Result<bool, String> {
    let _ = ensure_default_config(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let existing = load_config(path)?;
    if existing.rules.iter().any(|r| {
        r.action == Some(RuleAction::Float)
            && r.class.is_none()
            && r.title_contains.is_none()
            && r.aumid.is_none()
            && r.monitor.is_none()
            && r.exe
                .as_deref()
                .is_some_and(|e| e.eq_ignore_ascii_case(exe))
    }) {
        return Ok(false);
    }

    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;

    let mut rule_table = Table::new();
    rule_table.insert("exe", value(exe.to_ascii_lowercase()));
    rule_table.insert("action", value("float"));

    match doc.get_mut("rules") {
        Some(Item::ArrayOfTables(arr)) => {
            arr.push(rule_table);
        }
        _ => {
            let mut arr = ArrayOfTables::new();
            arr.push(rule_table);
            doc.insert("rules", Item::ArrayOfTables(arr));
        }
    }

    write_atomic(path, doc.to_string().as_bytes())?;
    Ok(true)
}

/// Remove the user `[[rules]]` entry at `index` cleanly without disturbing comments.
pub fn remove_rule_at(path: &Path, index: usize) -> Result<bool, String> {
    let _ = ensure_default_config(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;
    let removed = match doc.get_mut("rules") {
        Some(Item::ArrayOfTables(arr)) if index < arr.len() => {
            arr.remove(index);
            true
        }
        _ => false,
    };
    if removed {
        write_atomic(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

/// Upsert a `[[rules]]` entry matched by `(exe, class, title_contains, aumid)` cleanly without
/// disturbing comments. Returns `Ok(true)` if added, `Ok(false)` if an existing rule was updated.
pub fn upsert_window_rule(path: &Path, rule: &WindowRule) -> Result<bool, String> {
    if rule.exe.is_none()
        && rule.class.is_none()
        && rule.title_contains.is_none()
        && rule.aumid.is_none()
    {
        return Err("rule must specify at least one matcher (exe, class, title_contains, or aumid)".into());
    }
    if rule.action.is_none() && rule.monitor.is_none() && rule.workspace.is_none() {
        return Err("rule must specify action (float|pin|tile|ignore), monitor, and/or workspace".into());
    }

    let _ = ensure_default_config(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;

    let opt_eq_ci = |a: Option<&str>, b: Option<&str>| match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.trim().eq_ignore_ascii_case(y.trim()),
        _ => false,
    };
    let opt_eq_exact = |a: Option<&str>, b: Option<&str>| match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.trim() == y.trim(),
        _ => false,
    };

    let arr = match doc.get_mut("rules") {
        Some(Item::ArrayOfTables(arr)) => arr,
        _ => {
            doc.insert("rules", Item::ArrayOfTables(ArrayOfTables::new()));
            doc["rules"]
                .as_array_of_tables_mut()
                .ok_or_else(|| "rules is not an array of tables".to_owned())?
        }
    };

    let existing_idx = arr.iter().position(|tbl| {
        opt_eq_ci(tbl.get("exe").and_then(Item::as_str), rule.exe.as_deref())
            && opt_eq_exact(
                tbl.get("class").and_then(Item::as_str),
                rule.class.as_deref(),
            )
            && opt_eq_ci(
                tbl.get("title_contains").and_then(Item::as_str),
                rule.title_contains.as_deref(),
            )
            && opt_eq_ci(
                tbl.get("aumid").and_then(Item::as_str),
                rule.aumid.as_deref(),
            )
    });

    let action_str = |a: RuleAction| match a {
        RuleAction::Float => "float",
        RuleAction::Pin => "pin",
        RuleAction::Tile => "tile",
        RuleAction::Ignore => "ignore",
    };

    let added = if let Some(idx) = existing_idx {
        if let Some(tbl) = arr.get_mut(idx) {
            if let Some(act) = rule.action {
                tbl["action"] = value(action_str(act));
            }
            if let Some(mon) = &rule.monitor {
                if mon.trim().is_empty() {
                    tbl.remove("monitor");
                } else {
                    tbl["monitor"] = value(mon.trim());
                }
            }
            if let Some(ws) = rule.workspace.and_then(normalize_workspace_id) {
                tbl["workspace"] = value(i64::from(ws));
            }
        }
        false
    } else {
        let mut tbl = Table::new();
        if let Some(exe) = &rule.exe {
            tbl.insert("exe", value(exe.trim().to_ascii_lowercase()));
        }
        if let Some(cls) = &rule.class {
            tbl.insert("class", value(cls.trim()));
        }
        if let Some(title) = &rule.title_contains {
            tbl.insert("title_contains", value(title.trim()));
        }
        if let Some(aumid) = &rule.aumid {
            tbl.insert("aumid", value(aumid.trim()));
        }
        if let Some(act) = rule.action {
            tbl.insert("action", value(action_str(act)));
        }
        if let Some(mon) = &rule.monitor
            && !mon.trim().is_empty()
        {
            tbl.insert("monitor", value(mon.trim()));
        }
        if let Some(ws) = rule.workspace.and_then(normalize_workspace_id) {
            tbl.insert("workspace", value(i64::from(ws)));
        }
        arr.push(tbl);
        true
    };

    write_atomic(path, doc.to_string().as_bytes())?;
    Ok(added)
}

/// Remove matching user `[[rules]]` entries by index or matcher fields, returning count removed.
pub fn remove_window_rules(
    path: &Path,
    exe: Option<&str>,
    class: Option<&str>,
    title_contains: Option<&str>,
    action: Option<RuleAction>,
    index: Option<usize>,
) -> Result<usize, String> {
    if let Some(idx) = index {
        return Ok(usize::from(remove_rule_at(path, idx)?));
    }
    if exe.is_none() && class.is_none() && title_contains.is_none() {
        return Err("specify index or at least one matcher (exe, class, title_contains)".into());
    }

    let _ = ensure_default_config(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;

    let target_action = action.map(|a| match a {
        RuleAction::Float => "float",
        RuleAction::Pin => "pin",
        RuleAction::Tile => "tile",
        RuleAction::Ignore => "ignore",
    });

    let mut removed = 0usize;
    if let Some(Item::ArrayOfTables(arr)) = doc.get_mut("rules") {
        let mut to_remove = Vec::new();
        for (i, tbl) in arr.iter().enumerate() {
            if let Some(want_exe) = exe
                && !tbl
                    .get("exe")
                    .and_then(Item::as_str)
                    .is_some_and(|e| e.trim().eq_ignore_ascii_case(want_exe.trim()))
            {
                continue;
            }
            if let Some(want_cls) = class
                && !tbl
                    .get("class")
                    .and_then(Item::as_str)
                    .is_some_and(|c| c.trim() == want_cls.trim())
            {
                continue;
            }
            if let Some(want_title) = title_contains
                && !tbl
                    .get("title_contains")
                    .and_then(Item::as_str)
                    .is_some_and(|t| t.trim().eq_ignore_ascii_case(want_title.trim()))
            {
                continue;
            }
            if let Some(want_act) = target_action
                && !tbl
                    .get("action")
                    .and_then(Item::as_str)
                    .is_some_and(|a| a.trim().eq_ignore_ascii_case(want_act))
            {
                continue;
            }
            to_remove.push(i);
        }
        for i in to_remove.into_iter().rev() {
            arr.remove(i);
            removed += 1;
        }
    }

    if removed > 0 {
        write_atomic(path, doc.to_string().as_bytes())?;
    }
    Ok(removed)
}

/// Upsert a `[[monitors]]` override entry matched by `match_name` without disturbing comments.
pub fn upsert_monitor_override(
    path: &Path,
    match_name: &str,
    layout: Option<LayoutMode>,
    ignore: Option<bool>,
) -> Result<(), String> {
    let _ = ensure_default_config(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;

    let needle = match_name.trim().to_ascii_lowercase();
    let arr = match doc.get_mut("monitors") {
        Some(Item::ArrayOfTables(arr)) => arr,
        _ => {
            doc.insert("monitors", Item::ArrayOfTables(ArrayOfTables::new()));
            doc["monitors"]
                .as_array_of_tables_mut()
                .ok_or_else(|| "monitors is not an array of tables".to_owned())?
        }
    };

    let existing_idx = arr.iter().position(|tbl| {
        tbl.get("match")
            .and_then(Item::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case(&needle))
    });

    if let Some(idx) = existing_idx {
        if let Some(tbl) = arr.get_mut(idx) {
            if let Some(l) = layout {
                tbl["layout"] = value(l.as_str());
            }
            if let Some(ign) = ignore {
                tbl["ignore"] = value(ign);
            }
        }
    } else {
        let mut tbl = Table::new();
        tbl.insert("match", value(match_name.trim()));
        if let Some(l) = layout {
            tbl.insert("layout", value(l.as_str()));
        }
        if let Some(ign) = ignore {
            tbl.insert("ignore", value(ign));
        }
        arr.push(tbl);
    }

    write_atomic(path, doc.to_string().as_bytes())
}

/// Persist user-editable `[settings]` fields back into `config.toml` without disturbing comments,
/// hotkey overrides, `[[monitors]]`, or `[[rules]]`.
pub fn save_settings(path: &Path, settings: &SettingsConfig) -> Result<(), String> {
    let _ = ensure_default_config(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;

    if !doc.contains_key("settings") || !doc["settings"].is_table() {
        doc["settings"] = Item::Table(Table::new());
    }
    let st = doc["settings"]
        .as_table_mut()
        .ok_or_else(|| "settings section is not a TOML table".to_owned())?;
    st["layout"] = value(settings.layout.as_str());
    st["single_window_max_width"] = value(i64::from(settings.single_window_max_width));
    st["single_window_max_height"] = value(i64::from(settings.single_window_max_height));
    st["resize_step"] = value(i64::from(settings.resize_step));
    st["auto_pause_fullscreen"] = value(settings.auto_pause_fullscreen);
    st["pause_on_builtin_display"] = value(settings.pause_on_builtin_display);
    st["workspace_mode"] = value(settings.workspace_mode.as_str());
    st["workspace_move_follows"] = value(settings.workspace_move_follows);
    st["window_memory"] = value(settings.window_memory);
    st["restore_on_quit"] = value(settings.restore_on_quit);
    st["focus_follows_mouse"] = value(settings.focus_follows_mouse);
    st["mouse_follows_focus"] = value(settings.mouse_follows_focus.as_str());
    st["recent_focus"] = value(settings.recent_focus);
    st["use_default_rules"] = value(settings.use_default_rules);
    st["show_hud"] = value(settings.show_hud);
    st["hud_position"] = value(settings.hud_position.as_str());
    st["preview_opacity"] = value(i64::from(settings.preview_opacity));
    st["preview_color"] = value(settings.preview_color.as_str());
    st["agent_mcp_enabled"] = value(settings.agent_mcp_enabled);
    st["agent_mcp_port"] = value(i64::from(settings.agent_mcp_port));
    st["agent_bind_host"] = value(settings.agent_bind_host.as_str());
    if !settings.agent_remote_token.is_empty() || st.contains_key("agent_remote_token") {
        st["agent_remote_token"] = value(settings.agent_remote_token.as_str());
    }

    let mut ign = toml_edit::Array::new();
    for m in &settings.ignore_monitors {
        ign.push(m.as_str());
    }
    st["ignore_monitors"] = value(ign);

    if !st.contains_key("gaps") || !st["gaps"].is_table() {
        st["gaps"] = Item::Table(Table::new());
    }
    if let Some(gaps) = st["gaps"].as_table_mut() {
        gaps["inner"] = value(i64::from(settings.gaps.inner));
        gaps["outer"] = value(i64::from(settings.gaps.outer));
        for (key, opt) in [
            ("top", settings.gaps.top),
            ("bottom", settings.gaps.bottom),
            ("left", settings.gaps.left),
            ("right", settings.gaps.right),
        ] {
            if let Some(v) = opt {
                gaps[key] = value(i64::from(v));
            } else if gaps.contains_key(key) {
                gaps.remove(key);
            }
        }
    }

    write_atomic(path, doc.to_string().as_bytes())
}

/// Persist `[labs]` feature flags back into `config.toml` without disturbing comments.
pub fn save_labs(path: &Path, labs: &LabsConfig) -> Result<(), String> {
    let _ = ensure_default_config(path)?;
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;
    if !doc.contains_key("labs") || !doc["labs"].is_table() {
        doc["labs"] = Item::Table(Table::new());
    }
    if let Some(tbl) = doc["labs"].as_table_mut() {
        tbl["window_overlay"] = value(labs.window_overlay);
    }
    write_atomic(path, doc.to_string().as_bytes())
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("toml.tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;

    // Retry briefly against Windows Defender / indexer sharing violations.
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(&tmp, path) {
            Ok(()) => {
                LAST_SELF_WRITE_MS.store(now_epoch_ms(), Ordering::Relaxed);
                return Ok(());
            }
            Err(err) => {
                if path.exists()
                    && fs::write(path, bytes).is_ok()
                {
                    let _ = fs::remove_file(&tmp);
                    LAST_SELF_WRITE_MS.store(now_epoch_ms(), Ordering::Relaxed);
                    return Ok(());
                }
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(25 * (attempt + 1)));
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(format!(
        "failed to save {}: {}",
        path.display(),
        last_err.map_or_else(|| "unknown error".into(), |e| e.to_string())
    ))
}

fn parse_hex_rgb(raw: &str) -> Option<(u8, u8, u8)> {
    let hex = raw.trim().strip_prefix('#').unwrap_or(raw.trim());
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some((r, g, b))
}

pub const DEFAULT_CONFIG_TOML: &str = r##"# SpaceWin Configuration (schema version 1)
# Lean native Windows 11 automatic window reframer powered by Spaceman's MIT Dwindle/Columns core.
version = 1

[settings]
# How new windows automatically split: "dwindle" (longest side, auto-reorient on close) or "columns".
layout = "dwindle"
# Center a lone tiled window on wide displays at this logical DIP width (0 = fill display; try 2560 on 4K).
single_window_max_width = 0
single_window_max_height = 0
# Keyboard resize step in logical DIPs (Alt+- / Alt+=).
resize_step = 50
# Optional pointer conveniences (off by default to respect Zero-Hijack ergonomics).
focus_follows_mouse = false
# Warp pointer on keyboard focus: "off", "display" (cross-monitor only), or "window".
mouse_follows_focus = "off"
# Prefer the most recently focused bordering tile on directional focus (Spaceman recent_focus).
recent_focus = true
# Auto-pause tiling when only the laptop's built-in display is active (auto-resumes when external connects).
pause_on_builtin_display = false
# Numbered workspace lane mode: "spaceman" (1..5 Primary / 6..10 Secondary), "per_monitor", or "disabled".
workspace_mode = "spaceman"
# Whether Alt+Shift+1..0 follows the moved window to its destination workspace.
workspace_move_follows = false
# Remember per-app (exe, title) monitor, workspace, float, and pin placement across app restarts.
window_memory = true
# Auto-pause reframing when a fullscreen / DX12 Flip-Model game or F11 video is active.
auto_pause_fullscreen = true
# Restore pre-tiling window frames when quitting SpaceWin cleanly.
restore_on_quit = true
# Apply curated built-in Windows 11 float/ignore rules (dialogs, Raycast, 1Password, tray tools, etc.).
use_default_rules = true
# Transient OLED-safe Action HUD pill on keyboard chords & mode switches (auto-hides in ~850ms).
show_hud = true
# Screen edge for the transient Action HUD capsule: "top" or "bottom".
hud_position = "top"
# Drag drop-zone preview (shown ONLY while dragging a window; hidden immediately on release for OLED VRR safety).
preview_opacity = 76
preview_color = "#3B82F6"
# Optional list of monitor name/path substrings to leave untiled (e.g. ["SudoMaker"]).
ignore_monitors = []

# Embedded AI Agent / MCP / REST / SSE server (loopback-only by default, zero cloud):
agent_mcp_enabled = true
agent_mcp_port = 18439
agent_bind_host = "127.0.0.1"
# Optional Bearer token (leave blank for loopback-only; set a strong secret or SPACEWIN_MCP_TOKEN for authenticated access):
# agent_remote_token = ""

[settings.gaps]
# All values are in logical DIPs and scale cleanly per monitor DPI.
inner = 0
outer = 0
# Per-edge overrides (uncomment to override outer):
# top = 0
# bottom = 0
# left = 0
# right = 0

[labs]
# Hold Alt+Shift (~180 ms) to show floating quick-action cards over visible windows (OLED-safe SW_HIDE on release).
window_overlay = true

[hotkeys]
enabled = true
defaults = true

[hotkeys.bindings]
# Override any default chord or set to "none" to unbind:
# "alt+h" = "focus left"
# "alt+shift+enter" = "promote"
# "ctrl+alt+s" = "toggle-ui"

# Per-monitor overrides (optional; match against friendly name, CCD path, or "Built-in"):
#
# [[monitors]]
# match = "Primary 4K"
# layout = "dwindle"
# single_window_max_width = 2560
#
# [[monitors]]
# match = "Built-in"
# layout = "columns"
# single_window_max_width = 0

# User rules (first match wins; user rules override built-in defaults).
# Matchers: exe, class, title_contains, aumid.
# Effects: action = "float" | "tile" | "ignore", and/or monitor = "Primary 4K" | "Built-in".
#
# [[rules]]
# exe = "spotify.exe"
# action = "float"
#
# [[rules]]
# exe = "discord.exe"
# monitor = "Built-in"
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_toml_parses_cleanly() {
        let cfg: Config = toml::from_str(DEFAULT_CONFIG_TOML).expect("default config must parse");
        assert_eq!(cfg.version, 1);
        assert_eq!(cfg.settings.layout, LayoutMode::Dwindle);
        assert!(cfg.settings.show_hud);
        assert_eq!(cfg.settings.hud_position, HudPosition::Top);
        assert!(cfg.settings.recent_focus);
        assert_eq!(cfg.settings.mouse_follows_focus, MouseFollowsFocus::Off);
        assert_eq!(cfg.settings.preview_rgb(), (0x3B, 0x82, 0xF6));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+h"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+`"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+\\"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+shift+t"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+backspace"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+shift+enter"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("ctrl+alt+s"));
    }

    #[test]
    fn mouse_follows_focus_accepts_legacy_bool_and_spaceman_strings() {
        let legacy_false: Config = toml::from_str("version = 1\n[settings]\nmouse_follows_focus = false\n").unwrap();
        assert_eq!(legacy_false.settings.mouse_follows_focus, MouseFollowsFocus::Off);
        let legacy_true: Config = toml::from_str("version = 1\n[settings]\nmouse_follows_focus = true\n").unwrap();
        assert_eq!(legacy_true.settings.mouse_follows_focus, MouseFollowsFocus::Window);
        let disp: Config = toml::from_str("version = 1\n[settings]\nmouse_follows_focus = \"display\"\nhud_position = \"bottom\"\n").unwrap();
        assert_eq!(disp.settings.mouse_follows_focus, MouseFollowsFocus::Display);
        assert_eq!(disp.settings.hud_position, HudPosition::Bottom);
    }

    #[test]
    fn per_monitor_overrides_and_routing_rules_work() {
        let raw = r#"
version = 1
[settings]
layout = "dwindle"
single_window_max_width = 0

[[monitors]]
match = "Primary4K"
single_window_max_width = 2560
inner_gap = 8

[[monitors]]
match = "Built-in"
layout = "columns"
ignore = false

[[monitors]]
match = "SudoMaker"
ignore = true

[[rules]]
exe = "discord.exe"
monitor = "Built-in"
"#;
        let cfg: Config = toml::from_str(raw).expect("parse per-monitor config");
        assert_eq!(cfg.layout_for_monitor("Primary4K", "path1", false), LayoutMode::Dwindle);
        assert_eq!(cfg.spacing_for_monitor("Primary4K", "path1", false).single_window_max_width, 2560);
        assert_eq!(cfg.spacing_for_monitor("Primary4K", "path1", false).inner, 8);
        assert_eq!(cfg.layout_for_monitor(r"\\.\DISPLAY2", "path2", true), LayoutMode::Columns);
        assert!(cfg.ignores_monitor("SudoMaker Virtual Display", "smkd", false));
        assert_eq!(
            cfg.route_monitor_for("discord.exe", "Chrome_WidgetWin_1", "Discord", None),
            Some("Built-in")
        );
    }

    #[test]
    fn append_and_remove_rules_preserve_comments() {
        let dir = std::env::temp_dir().join(format!("spacewin-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);
        assert!(append_float_rule(&path, "Spotify.exe").expect("first append"));
        assert!(!append_float_rule(&path, "spotify.exe").expect("dedup"));
        let raw = fs::read_to_string(&path).expect("read back");
        assert!(raw.contains("# SpaceWin Configuration"));
        let loaded = load_config(&path).expect("reparse");
        assert_eq!(
            loaded.rule_for("spotify.exe", "Chrome_WidgetWin_1", "Spotify", None),
            Some(RuleAction::Float)
        );
        assert!(remove_rule_at(&path, 0).expect("remove rule"));
        let after = load_config(&path).expect("reparse after remove");
        assert!(after.rules.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_settings_and_monitor_override_roundtrip() {
        let dir = std::env::temp_dir().join(format!("spacewin-save-test-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);
        let mut cfg = load_or_create_config(&path).expect("create default");
        cfg.settings.layout = LayoutMode::Columns;
        cfg.settings.gaps.inner = 8;
        cfg.settings.gaps.outer = 12;
        cfg.settings.single_window_max_width = 2560;
        cfg.settings.auto_pause_fullscreen = false;
        cfg.settings.restore_on_quit = false;
        cfg.settings.focus_follows_mouse = true;
        cfg.settings.show_hud = false;

        save_settings(&path, &cfg.settings).expect("save settings");
        upsert_monitor_override(&path, "Primary4K", Some(LayoutMode::Dwindle), Some(false))
            .expect("upsert monitor");
        let raw = fs::read_to_string(&path).expect("read saved");
        assert!(raw.contains("# SpaceWin Configuration"));
        let reloaded = load_config(&path).expect("reload");
        assert_eq!(reloaded.settings.layout, LayoutMode::Columns);
        assert_eq!(reloaded.settings.gaps.inner, 8);
        assert_eq!(reloaded.settings.gaps.outer, 12);
        assert_eq!(reloaded.settings.single_window_max_width, 2560);
        assert!(!reloaded.settings.auto_pause_fullscreen);
        assert!(!reloaded.settings.restore_on_quit);
        assert!(reloaded.settings.focus_follows_mouse);
        assert!(!reloaded.settings.show_hud);
        assert_eq!(
            reloaded.layout_for_monitor("Primary4K", "ccd1", false),
            LayoutMode::Dwindle
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_config_redacts_secret_and_rules_upsert_remove() {
        let dir = std::env::temp_dir().join(format!("spacewin-agent-cfg-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);

        let mut cfg = load_or_create_config(&path).expect("create default");
        assert!(cfg.settings.agent_mcp_enabled);
        assert_eq!(cfg.settings.agent_mcp_port, DEFAULT_AGENT_MCP_PORT);
        assert_eq!(cfg.settings.agent_bind_host, DEFAULT_AGENT_BIND_HOST);

        cfg.settings.agent_remote_token = "super-secret-token-value".to_owned();
        let redacted = cfg.redacted_json();
        assert_eq!(redacted["settings"]["agent_remote_token"], "***REDACTED***");
        assert_eq!(redacted["agent_remote_token_configured"], true);
        assert!(!redacted.to_string().contains("super-secret-token-value"));

        let rule = WindowRule {
            exe: Some("notepad.exe".into()),
            class: None,
            title_contains: None,
            aumid: None,
            action: Some(RuleAction::Ignore),
            monitor: None,
            workspace: None,
        };
        assert!(upsert_window_rule(&path, &rule).expect("insert ignore rule"));
        // Updating same matcher should return Ok(false) (updated in place)
        let updated = WindowRule {
            action: Some(RuleAction::Float),
            ..rule
        };
        assert!(!upsert_window_rule(&path, &updated).expect("update rule"));
        let loaded = load_config(&path).expect("reload");
        assert_eq!(loaded.rules.len(), 1);
        assert_eq!(loaded.rules[0].action, Some(RuleAction::Float));

        let removed = remove_window_rules(&path, Some("notepad.exe"), None, None, None, None)
            .expect("remove by exe");
        assert_eq!(removed, 1);
        let after = load_config(&path).expect("reload after remove");
        assert!(after.rules.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
