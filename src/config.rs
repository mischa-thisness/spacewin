//! TOML configuration, per-monitor overrides, app routing rules, hotkey bindings, and
//! comment-preserving persistence.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use toml_edit::{ArrayOfTables, DocumentMut, Item, Table, value};
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::core::{LayoutMode, Spacing};
use crate::defaults;
use crate::win32::fs_guard;

pub const DEFAULT_AGENT_MCP_PORT: u16 = 18439;
pub const DEFAULT_AGENT_BIND_HOST: &str = "127.0.0.1";

/// Makes temp-file names unique within this process (the pid makes them unique across processes).
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Modification time and length of a file, or `None` when it does not exist.
pub type FileStamp = Option<(SystemTime, u64)>;

/// Stamps of `config.toml` just before and just after this process last wrote it.
static LAST_SELF_WRITE: Mutex<Option<(FileStamp, FileStamp)>> = Mutex::new(None);

#[must_use]
pub fn file_stamp(path: &Path) -> FileStamp {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// True if the change from `previous` to `current` is exactly this process's last write of
/// `config.toml`: nothing else changed the file before that write, and nothing after it. Used by
/// the watcher to skip reloading SpaceWin's own saves without swallowing a user's save that
/// lands close to one (as a time window would).
#[must_use]
pub fn is_own_write(previous: FileStamp, current: FileStamp) -> bool {
    let last = *LAST_SELF_WRITE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    own_write_matches(last, previous, current)
}

fn own_write_matches(
    last: Option<(FileStamp, FileStamp)>,
    previous: FileStamp,
    current: FileStamp,
) -> bool {
    last.is_some_and(|(before, after)| after.is_some() && after == current && before == previous)
}

fn record_self_write(path: &Path, before: FileStamp) {
    let after = file_stamp(path);
    *LAST_SELF_WRITE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some((before, after));
}

/// Case-insensitive substring test for window titles, AUMIDs and other text that may be
/// non-ASCII: `"übersicht"` matches `"Übersicht"`. ASCII-only inputs take a cheaper path. The one
/// place title and AUMID matching lowercases text, so a later cache can live here.
#[must_use]
pub fn contains_ignore_case(haystack: &str, needle: &str) -> bool {
    if haystack.is_ascii() && needle.is_ascii() {
        return haystack
            .to_ascii_lowercase()
            .contains(&needle.to_ascii_lowercase());
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Case-insensitive equality with the same (Unicode) folding as `contains_ignore_case`.
#[must_use]
pub fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b) || (!(a.is_ascii() && b.is_ascii()) && a.to_lowercase() == b.to_lowercase())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Float,
    Tile,
    Ignore,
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
        if let Some(needle) = &self.title_contains
            && !contains_ignore_case(title, needle)
        {
            return false;
        }
        if let Some(rule_aumid) = &self.aumid {
            let Some(actual) = aumid else {
                return false;
            };
            if !contains_ignore_case(actual, rule_aumid) {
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
                RuleAction::Tile => "tile",
                RuleAction::Ignore => "ignore",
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
    pub mouse_follows_focus: bool,
    pub auto_pause_fullscreen: bool,
    pub restore_on_quit: bool,
    pub use_default_rules: bool,
    /// Transient OLED-safe action HUD pill shown briefly (~850ms) on keyboard chords & mode changes.
    pub show_hud: bool,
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
    /// Bind host for embedded MCP server (default "127.0.0.1"). A non-loopback host needs a
    /// strong `agent_remote_token`, and must be a Tailscale address unless
    /// `agent_allow_plaintext_remote` is set. Not settable through `spacewin_config`.
    pub agent_bind_host: String,
    /// Bearer token for MCP / REST authentication (override via SPACEWIN_MCP_TOKEN). When empty,
    /// a per-user token file generated on first run is used instead (see `agent_token`).
    pub agent_remote_token: String,
    /// Include window titles (sanitised, as `untrusted_title`) in MCP / REST / pipe window
    /// listings (default false). Titles are chosen by other programs and web pages, so they are
    /// hidden from agents unless the user opts in here. Not settable through `spacewin_config`.
    pub agent_expose_titles: bool,
    /// Allow a non-loopback `agent_bind_host` that is not a Tailscale address (default false).
    /// The server speaks plain HTTP, so on such a network anyone who can see the traffic can
    /// read the Bearer token. Not settable through `spacewin_config`.
    pub agent_allow_plaintext_remote: bool,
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
            mouse_follows_focus: false,
            auto_pause_fullscreen: true,
            restore_on_quit: true,
            use_default_rules: true,
            show_hud: true,
            preview_opacity: 76,
            preview_color: "#3B82F6".to_owned(),
            ignore_monitors: Vec::new(),
            agent_mcp_enabled: true,
            agent_mcp_port: DEFAULT_AGENT_MCP_PORT,
            agent_bind_host: DEFAULT_AGENT_BIND_HOST.to_owned(),
            agent_remote_token: String::new(),
            agent_expose_titles: false,
            agent_allow_plaintext_remote: false,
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
    /// setting a chord to `"none"` unbinds it). Chords are compared as the physical key they
    /// name, so `"shift+alt+p"` or `"alt + shift + p"` overrides or unbinds the default
    /// `alt+shift+p` (which keeps its default spelling). Two user entries for the same chord are
    /// both kept, and registration reports the second as a duplicate binding.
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
        let parsed = |chord: &str| crate::win32::hotkeys::parse_chord(chord).ok();
        let same = |a: &str, b: &str| a == b || parsed(a).is_some_and(|x| parsed(b) == Some(x));
        let mut user_keys: Vec<String> = Vec::new();
        for (chord, cmd) in &self.bindings {
            let norm = chord.trim().to_ascii_lowercase();
            let val = cmd.trim();
            if val.eq_ignore_ascii_case("none") || val.is_empty() {
                map.retain(|c: &String, _| !same(c, &norm));
                continue;
            }
            // A default spelled differently is the same chord: override it under its own name.
            let target = map
                .keys()
                .find(|c| same(c, &norm) && !user_keys.contains(c))
                .cloned()
                .unwrap_or(norm);
            map.insert(target.clone(), val.to_owned());
            user_keys.push(target);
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
    ("alt+shift+h", "move left"),
    ("alt+shift+j", "move down"),
    ("alt+shift+k", "move up"),
    ("alt+shift+l", "move right"),
    ("alt+shift+enter", "promote"),
    ("alt+shift+/", "rotate"),
    ("alt+shift+n", "focus-monitor next"),
    ("alt+shift+space", "float"),
    ("alt+ctrl+space", "float-remember"),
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Config {
    pub version: u32,
    pub settings: SettingsConfig,
    pub hotkeys: HotkeysConfig,
    pub monitors: Vec<MonitorOverride>,
    pub rules: Vec<WindowRule>,
    /// Problems found while loading that did not stop it: unknown (for example misspelt) keys,
    /// which are ignored, and values outside their range, which are clamped where they are used.
    /// Filled by `parse_config`; shown in status, `spacewin_config get`, the log and the flyout.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: 1,
            settings: SettingsConfig::default(),
            hotkeys: HotkeysConfig::default(),
            monitors: Vec::new(),
            rules: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

impl Config {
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
            obj.insert("warnings".to_owned(), serde_json::json!(self.warnings));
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
                serde_json::json!(display_path(&config_path())),
            );
        }
        val
    }
}

/// `SPACEWIN_CONFIG`, unless this process is elevated: an elevated process must not let the
/// (user-writable) environment pick the files it creates and opens.
fn config_override() -> Option<PathBuf> {
    if fs_guard::active() {
        return None;
    }
    let raw = std::env::var_os("SPACEWIN_CONFIG").filter(|v| !v.is_empty())?;
    Some(absolute_path(PathBuf::from(raw)))
}

/// `path` made absolute against the current directory, so a relative `SPACEWIN_CONFIG` keeps
/// naming the same file (and has a non-empty parent folder for the config watcher).
fn absolute_path(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// The user's profile folder: `USERPROFILE`, or the token's profile folder when elevated.
fn profile_dir() -> Option<PathBuf> {
    if fs_guard::active() {
        return crate::win32::identity::current_profile_dir();
    }
    std::env::var("USERPROFILE").ok().map(PathBuf::from)
}

/// `path` as shown in status and config responses that leave the process (MCP, REST, the
/// pipe): the profile folder becomes `%USERPROFILE%`, so the Windows user name is not
/// disclosed, and a path outside the profile is reduced to `...\<file name>`.
#[must_use]
pub fn display_path(path: &Path) -> String {
    display_path_under(path, profile_dir().as_deref())
}

fn display_path_under(path: &Path, profile: Option<&Path>) -> String {
    if let Some(profile) = profile
        && !profile.as_os_str().is_empty()
        && let Ok(rest) = path.strip_prefix(profile)
    {
        return if rest.as_os_str().is_empty() {
            "%USERPROFILE%".to_owned()
        } else {
            format!("%USERPROFILE%\\{}", rest.display())
        };
    }
    match path.file_name() {
        Some(name) => format!("...\\{}", name.to_string_lossy()),
        None => "...".to_owned(),
    }
}

#[must_use]
pub fn config_dir() -> PathBuf {
    if let Some(p) = config_override()
        && let Some(parent) = p.parent()
    {
        return parent.to_path_buf();
    }
    if let Some(profile) = profile_dir() {
        return profile.join(".config").join("spacewin");
    }
    PathBuf::from(".")
}

#[must_use]
pub fn config_path() -> PathBuf {
    if let Some(explicit) = config_override() {
        return explicit;
    }
    config_dir().join("config.toml")
}

#[must_use]
pub fn state_dir() -> PathBuf {
    if let Some(profile) = profile_dir() {
        return profile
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

pub fn ensure_default_config(path: &Path) -> Result<bool, String> {
    if path.exists() {
        return Ok(false);
    }
    if let Some(parent) = path.parent() {
        fs_guard::create_dir_all(parent)
            .map_err(|e| format!("failed to create config dir {}: {e}", parent.display()))?;
    }
    write_atomic(path, DEFAULT_CONFIG_TOML.as_bytes())?;
    Ok(true)
}

pub fn load_config(path: &Path) -> Result<Config, String> {
    let raw = fs_guard::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    parse_config(&raw, path)
}

/// Parse config.toml text already read from `path` (used only in error messages).
pub fn parse_config(raw: &str, path: &Path) -> Result<Config, String> {
    let mut cfg: Config =
        toml::from_str(raw).map_err(|e| format!("invalid TOML in {}: {e}", path.display()))?;
    if cfg.version != 1 {
        return Err(format!(
            "unsupported config version {} in {} (expected 1)",
            cfg.version,
            path.display()
        ));
    }
    cfg.warnings = unknown_keys(raw)
        .into_iter()
        .map(|key| format!("unknown key `{key}` is ignored"))
        .collect();
    cfg.warnings.extend(range_warnings(&cfg));
    Ok(cfg)
}

const TOP_KEYS: &[&str] = &["version", "settings", "hotkeys", "monitors", "rules"];
const SETTINGS_KEYS: &[&str] = &[
    "layout",
    "gaps",
    "single_window_max_width",
    "single_window_max_height",
    "resize_step",
    "focus_follows_mouse",
    "mouse_follows_focus",
    "auto_pause_fullscreen",
    "restore_on_quit",
    "use_default_rules",
    "show_hud",
    "preview_opacity",
    "preview_color",
    "ignore_monitors",
    "agent_mcp_enabled",
    "agent_mcp_port",
    "agent_bind_host",
    "agent_remote_token",
    "agent_expose_titles",
    "agent_allow_plaintext_remote",
];
const GAPS_KEYS: &[&str] = &["inner", "outer", "top", "bottom", "left", "right"];
const HOTKEYS_KEYS: &[&str] = &["enabled", "defaults", "bindings"];
const MONITOR_KEYS: &[&str] = &[
    "match",
    "layout",
    "inner_gap",
    "outer_gap",
    "single_window_max_width",
    "single_window_max_height",
    "ignore",
];
const RULE_KEYS: &[&str] = &["exe", "class", "title_contains", "aumid", "action", "monitor"];

/// Dotted paths of keys in `raw` that no config field reads (serde ignores them silently),
/// such as `settings.inner_gap` or `rules[0].exe_name`. Empty if `raw` is not valid TOML.
#[must_use]
pub fn unknown_keys(raw: &str) -> Vec<String> {
    fn collect(table: &toml::Table, prefix: &str, known: &[&str], out: &mut Vec<String>) {
        for key in table.keys() {
            if !known.contains(&key.as_str()) {
                out.push(format!("{prefix}{key}"));
            }
        }
    }
    let Ok(root) = raw.parse::<toml::Table>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect(&root, "", TOP_KEYS, &mut out);
    if let Some(toml::Value::Table(settings)) = root.get("settings") {
        collect(settings, "settings.", SETTINGS_KEYS, &mut out);
        if let Some(toml::Value::Table(gaps)) = settings.get("gaps") {
            collect(gaps, "settings.gaps.", GAPS_KEYS, &mut out);
        }
    }
    if let Some(toml::Value::Table(hotkeys)) = root.get("hotkeys") {
        collect(hotkeys, "hotkeys.", HOTKEYS_KEYS, &mut out);
    }
    for (name, known) in [("monitors", MONITOR_KEYS), ("rules", RULE_KEYS)] {
        if let Some(toml::Value::Array(items)) = root.get(name) {
            for (i, item) in items.iter().enumerate() {
                if let toml::Value::Table(t) = item {
                    collect(t, &format!("{name}[{i}]."), known, &mut out);
                }
            }
        }
    }
    out
}

/// Values outside the range the engine uses; they load, and are clamped where they are applied.
fn range_warnings(cfg: &Config) -> Vec<String> {
    use crate::core::spacing::{EDGE_MAX, INNER_MAX, MAX_WIDTH_LIMIT, MIN_SINGLE};
    let mut out = Vec::new();
    let mut gap = |key: String, v: i32, max: i32| {
        if !(0..=max).contains(&v) {
            out.push(format!("{key} = {v} is outside 0..={max}; {} is used", v.clamp(0, max)));
        }
    };
    let g = &cfg.settings.gaps;
    gap("settings.gaps.inner".into(), g.inner, INNER_MAX);
    gap("settings.gaps.outer".into(), g.outer, EDGE_MAX);
    for (edge, v) in [("top", g.top), ("bottom", g.bottom), ("left", g.left), ("right", g.right)] {
        if let Some(v) = v {
            gap(format!("settings.gaps.{edge}"), v, EDGE_MAX);
        }
    }
    for (i, m) in cfg.monitors.iter().enumerate() {
        if let Some(v) = m.inner_gap {
            gap(format!("monitors[{i}].inner_gap"), v, INNER_MAX);
        }
        if let Some(v) = m.outer_gap {
            gap(format!("monitors[{i}].outer_gap"), v, EDGE_MAX);
        }
    }
    let mut single = |key: String, v: i32| {
        if v != 0 && !(MIN_SINGLE..=MAX_WIDTH_LIMIT).contains(&v) {
            out.push(format!(
                "{key} = {v} is outside {MIN_SINGLE}..={MAX_WIDTH_LIMIT} (0 = off); {} is used",
                v.clamp(MIN_SINGLE, MAX_WIDTH_LIMIT)
            ));
        }
    };
    single("settings.single_window_max_width".into(), cfg.settings.single_window_max_width);
    single("settings.single_window_max_height".into(), cfg.settings.single_window_max_height);
    for (i, m) in cfg.monitors.iter().enumerate() {
        if let Some(v) = m.single_window_max_width {
            single(format!("monitors[{i}].single_window_max_width"), v);
        }
        if let Some(v) = m.single_window_max_height {
            single(format!("monitors[{i}].single_window_max_height"), v);
        }
    }
    if cfg.settings.resize_step < 10 {
        out.push(format!(
            "settings.resize_step = {} is below 10; 10 is used",
            cfg.settings.resize_step
        ));
    }
    out
}

pub fn load_or_create_config(path: &Path) -> Result<Config, String> {
    let _ = ensure_default_config(path)?;
    load_config(path)
}

/// Advisory lock on `<config>.lock`, held across a read-modify-write of `config.toml`. The
/// Python bridge (`config_file_lock`) locks the same byte, so the daemon, `spacewin --mcp` and
/// the bridge never interleave their edits or lose each other's updates.
pub struct ConfigLock(fs::File);

impl ConfigLock {
    const TIMEOUT: Duration = Duration::from_secs(5);

    pub fn acquire(config: &Path) -> Result<Self, String> {
        Self::acquire_within(config, Self::TIMEOUT)
    }

    fn acquire_within(config: &Path, timeout: Duration) -> Result<Self, String> {
        let mut name = config
            .file_name()
            .map_or_else(|| "config.toml".into(), std::ffi::OsStr::to_os_string);
        name.push(".lock");
        let lock_path = config.with_file_name(name);
        if let Some(parent) = lock_path.parent() {
            fs_guard::create_dir_all(parent)
                .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
        }
        let file = fs_guard::open(
            &lock_path,
            fs::OpenOptions::new().read(true).write(true).create(true),
        )
        .map_err(|e| format!("failed to open {}: {e}", lock_path.display()))?;
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: a zeroed OVERLAPPED selects offset 0; the handle is owned by `file`.
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            let ok = unsafe {
                LockFileEx(
                    file.as_raw_handle().cast(),
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    0,
                    1,
                    0,
                    &mut ov,
                )
            };
            if ok != 0 {
                return Ok(Self(file));
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "{} is being changed by another SpaceWin process; try again",
                    display_path(config)
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        // SAFETY: unlocks the byte locked in `acquire` through the same handle.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        unsafe {
            UnlockFileEx(self.0.as_raw_handle().cast(), 0, 1, 0, &mut ov);
        }
    }
}

/// Lock and read `config.toml` for a comment-preserving edit, creating the default file if
/// missing. Hold the returned lock until the edit is written. Refuses a file that does not load
/// (invalid TOML, schema or version) so an edit never builds on a broken config, and never
/// stores values a caller filled in from defaults over it.
fn read_for_edit(path: &Path) -> Result<(ConfigLock, Config, DocumentMut), String> {
    let lock = ConfigLock::acquire(path)?;
    let _ = ensure_default_config(path)?;
    let raw = fs_guard::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let cfg = parse_config(&raw, path)
        .map_err(|e| format!("{e}; not changing it, fix the file by hand first"))?;
    let doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| format!("failed to parse TOML for edit: {e}"))?;
    Ok((lock, cfg, doc))
}

/// The `[[name]]` entries of `doc`, or `None` when the key is absent. A valid inline array
/// (`rules = [{ exe = "a.exe", action = "float" }]`) is converted to `[[name]]` tables with its
/// entries kept; any other value is refused rather than replaced.
fn existing_tables_mut<'a>(
    doc: &'a mut DocumentMut,
    name: &str,
) -> Result<Option<&'a mut ArrayOfTables>, String> {
    if !doc.contains_key(name) {
        return Ok(None);
    }
    let item = &mut doc[name];
    if item.as_array().is_some_and(toml_edit::Array::is_empty) {
        *item = Item::ArrayOfTables(ArrayOfTables::new());
    } else if item.is_value() {
        match std::mem::take(item).into_array_of_tables() {
            Ok(arr) => *item = Item::ArrayOfTables(arr),
            Err(original) => *item = original,
        }
    }
    item.as_array_of_tables_mut().map(Some).ok_or_else(|| {
        format!("`{name}` in config.toml is not a list of tables; not changing it, fix it by hand")
    })
}

/// The `[[name]]` entries of `doc`, created when absent (see `existing_tables_mut`).
fn tables_mut<'a>(doc: &'a mut DocumentMut, name: &str) -> Result<&'a mut ArrayOfTables, String> {
    if !doc.contains_key(name) {
        doc.insert(name, Item::ArrayOfTables(ArrayOfTables::new()));
    }
    existing_tables_mut(doc, name)?.ok_or_else(|| format!("`{name}` could not be created"))
}

/// Append a `[[rules]]` float entry for `exe` without disturbing comments or formatting.
/// Returns `Ok(true)` if added, `Ok(false)` if an identical rule already exists.
pub fn append_float_rule(path: &Path, exe: &str) -> Result<bool, String> {
    let (_lock, existing, mut doc) = read_for_edit(path)?;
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

    let mut rule_table = Table::new();
    rule_table.insert("exe", value(exe.to_ascii_lowercase()));
    rule_table.insert("action", value("float"));

    tables_mut(&mut doc, "rules")?.push(rule_table);

    write_atomic(path, doc.to_string().as_bytes())?;
    Ok(true)
}

/// Remove the user `[[rules]]` entry at `index` cleanly without disturbing comments.
pub fn remove_rule_at(path: &Path, index: usize) -> Result<bool, String> {
    let (_lock, _, mut doc) = read_for_edit(path)?;
    let removed = match existing_tables_mut(&mut doc, "rules")? {
        Some(arr) if index < arr.len() => {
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
    if rule.action.is_none() && rule.monitor.is_none() {
        return Err("rule must specify action (float|tile|ignore) and/or monitor".into());
    }

    let (_lock, _, mut doc) = read_for_edit(path)?;

    let opt_eq_ci = |a: Option<&str>, b: Option<&str>| match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => eq_ignore_case(x.trim(), y.trim()),
        _ => false,
    };
    let opt_eq_exact = |a: Option<&str>, b: Option<&str>| match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.trim() == y.trim(),
        _ => false,
    };

    let arr = tables_mut(&mut doc, "rules")?;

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

    let (_lock, _, mut doc) = read_for_edit(path)?;

    let target_action = action.map(|a| match a {
        RuleAction::Float => "float",
        RuleAction::Tile => "tile",
        RuleAction::Ignore => "ignore",
    });

    let mut removed = 0usize;
    if let Some(arr) = existing_tables_mut(&mut doc, "rules")? {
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
                    .is_some_and(|t| eq_ignore_case(t.trim(), want_title.trim()))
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
    let (_lock, _, mut doc) = read_for_edit(path)?;

    let needle = match_name.trim().to_ascii_lowercase();
    let arr = tables_mut(&mut doc, "monitors")?;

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

/// Persist the `[settings]` fields that differ between `before` and `after` into `config.toml`
/// without disturbing comments, hotkey overrides, `[[monitors]]`, `[[rules]]` or any other key.
/// `before` is the in-memory state the change started from; keys the change did not touch are
/// left as they are on disk, so an external edit the daemon has not (or could not) reload is
/// never reverted by an unrelated toggle. A file that does not load is refused even when
/// nothing changed, so the caller can report it.
pub fn save_settings(
    path: &Path,
    before: &SettingsConfig,
    after: &SettingsConfig,
) -> Result<(), String> {
    let (_lock, _, mut doc) = read_for_edit(path)?;
    if before == after {
        return Ok(());
    }

    if !doc.contains_key("settings") || !doc["settings"].is_table() {
        doc["settings"] = Item::Table(Table::new());
    }
    let st = doc["settings"]
        .as_table_mut()
        .ok_or_else(|| "settings section is not a TOML table".to_owned())?;
    macro_rules! put {
        ($key:literal, $field:ident, $val:expr) => {
            if before.$field != after.$field {
                st[$key] = value($val);
            }
        };
    }
    let a = after;
    put!("layout", layout, a.layout.as_str());
    put!("single_window_max_width", single_window_max_width, i64::from(a.single_window_max_width));
    put!("single_window_max_height", single_window_max_height, i64::from(a.single_window_max_height));
    put!("resize_step", resize_step, i64::from(a.resize_step));
    put!("auto_pause_fullscreen", auto_pause_fullscreen, a.auto_pause_fullscreen);
    put!("restore_on_quit", restore_on_quit, a.restore_on_quit);
    put!("focus_follows_mouse", focus_follows_mouse, a.focus_follows_mouse);
    put!("mouse_follows_focus", mouse_follows_focus, a.mouse_follows_focus);
    put!("use_default_rules", use_default_rules, a.use_default_rules);
    put!("show_hud", show_hud, a.show_hud);
    put!("preview_opacity", preview_opacity, i64::from(a.preview_opacity));
    put!("preview_color", preview_color, a.preview_color.as_str());
    put!("agent_mcp_enabled", agent_mcp_enabled, a.agent_mcp_enabled);
    put!("agent_mcp_port", agent_mcp_port, i64::from(a.agent_mcp_port));
    put!("agent_bind_host", agent_bind_host, a.agent_bind_host.as_str());
    put!("agent_remote_token", agent_remote_token, a.agent_remote_token.as_str());
    put!("agent_expose_titles", agent_expose_titles, a.agent_expose_titles);
    put!("agent_allow_plaintext_remote", agent_allow_plaintext_remote, a.agent_allow_plaintext_remote);
    put!(
        "ignore_monitors",
        ignore_monitors,
        a.ignore_monitors.iter().map(String::as_str).collect::<toml_edit::Array>()
    );

    if before.gaps != after.gaps {
        if !st.contains_key("gaps") || !st["gaps"].is_table() {
            st["gaps"] = Item::Table(Table::new());
        }
        if let Some(gaps) = st["gaps"].as_table_mut() {
            let (b, g) = (before.gaps, after.gaps);
            if b.inner != g.inner {
                gaps["inner"] = value(i64::from(g.inner));
            }
            if b.outer != g.outer {
                gaps["outer"] = value(i64::from(g.outer));
            }
            for (key, old, new) in [
                ("top", b.top, g.top),
                ("bottom", b.bottom, g.bottom),
                ("left", b.left, g.left),
                ("right", b.right, g.right),
            ] {
                if old == new {
                    continue;
                }
                if let Some(v) = new {
                    gaps[key] = value(i64::from(v));
                } else {
                    gaps.remove(key);
                }
            }
        }
    }

    write_atomic(path, doc.to_string().as_bytes())
}

/// Write `config.toml` and remember its stamps before and after, so the config watcher can
/// tell this write from anyone else's (see `is_own_write`).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let before = file_stamp(path);
    if fs_guard::active() {
        // Elevated: a tmp-file rename in a user-writable folder could be redirected by a
        // planted junction, so rewrite the verified file in place instead.
        return fs_guard::write_in_place(path, bytes)
            .map(|()| record_self_write(path, before))
            .map_err(|e| format!("failed to save {}: {e}", path.display()));
    }
    replace_file(path, bytes)?;
    record_self_write(path, before);
    Ok(())
}

/// Replace `path` with `bytes` through a uniquely named temp file (`<name>.<pid>.<n>.tmp`) and
/// a rename, retried with backoff while antivirus or the indexer briefly holds the file. Only if
/// every rename fails (for example an editor keeps the file open without delete sharing) is the
/// file overwritten in place, and then only after its current contents are copied to
/// `<name>.bak`. Not for use while elevated (see `fs_guard`).
pub fn replace_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    let file_name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let tmp = path.with_file_name(format!(
        "{file_name}.{}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!("failed to write {}: {e}", tmp.display()));
    }

    const ATTEMPTS: u64 = 10;
    let mut last_err = None;
    for attempt in 1..=ATTEMPTS {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt < ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(25 * attempt));
                }
            }
        }
    }
    let rename_err = last_err.map_or_else(|| "unknown error".into(), |e| e.to_string());
    let result = if path.exists() {
        let bak = path.with_file_name(format!("{file_name}.bak"));
        match fs::copy(path, &bak) {
            Ok(_) => fs::write(path, bytes).map_err(|e| {
                format!(
                    "failed to save {} ({e}); its previous contents are in {}",
                    path.display(),
                    bak.display()
                )
            }),
            Err(e) => Err(format!(
                "failed to save {}: {rename_err} (not overwriting it in place: backup failed: {e})",
                path.display()
            )),
        }
    } else {
        Err(format!("failed to save {}: {rename_err}", path.display()))
    };
    let _ = fs::remove_file(&tmp);
    result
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
mouse_follows_focus = false
# Auto-pause reframing when a fullscreen / DX12 Flip-Model game or F11 video is active.
auto_pause_fullscreen = true
# Restore pre-tiling window frames when quitting SpaceWin cleanly.
restore_on_quit = true
# Apply curated built-in Windows 11 float/ignore rules (dialogs, Raycast, 1Password, tray tools, etc.).
use_default_rules = true
# Transient OLED-safe Action HUD pill on keyboard chords & mode switches (auto-hides in ~850ms).
show_hud = true
# Drag drop-zone preview (shown ONLY while dragging a window; hidden immediately on release for OLED VRR safety).
preview_opacity = 76
preview_color = "#3B82F6"
# Optional list of monitor name/path substrings to leave untiled (e.g. ["SudoMaker"]).
ignore_monitors = []

# Embedded AI Agent / MCP / REST / SSE server (loopback-only by default, zero cloud):
agent_mcp_enabled = true
agent_mcp_port = 18439
agent_bind_host = "127.0.0.1"
# Every request needs "Authorization: Bearer <token>", loopback included. Leave this unset to use the
# per-user token file generated on first run (~/.local/state/spacewin/agent-token); `spacewin --mcp-config`
# prints a client config that carries it. Set a secret here (or SPACEWIN_MCP_TOKEN) to choose your own token.
# A non-loopback agent_bind_host additionally needs a token of at least 32 characters (`spacewin --new-token`
# prints one) and a Tailscale address (100.64.0.0/10 or fd7a:115c:a1e0::/48):
# agent_remote_token = ""
# The server speaks plain HTTP. Set true only to also allow other non-loopback addresses (LAN, 0.0.0.0),
# where anyone who can see the traffic can read the token:
# agent_allow_plaintext_remote = false
# agent_mcp_enabled, agent_mcp_port, agent_bind_host, agent_remote_token, agent_allow_plaintext_remote
# and agent_expose_titles can only be changed by editing this file, never through spacewin_config.
# Window titles come from other programs and web pages, so agents do not see them by default.
# Set true to include them (sanitised, max 120 chars) as `untrusted_title` in window listings:
agent_expose_titles = false

[settings.gaps]
# All values are in logical DIPs and scale cleanly per monitor DPI.
inner = 0
outer = 0
# Per-edge overrides (uncomment to override outer):
# top = 0
# bottom = 0
# left = 0
# right = 0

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
        assert_eq!(cfg.settings.preview_rgb(), (0x3B, 0x82, 0xF6));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+h"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("alt+shift+enter"));
        assert!(cfg.hotkeys.resolved_bindings().contains_key("ctrl+alt+s"));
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
        let before = cfg.settings.clone();
        cfg.settings.layout = LayoutMode::Columns;
        cfg.settings.gaps.inner = 8;
        cfg.settings.gaps.outer = 12;
        cfg.settings.single_window_max_width = 2560;
        cfg.settings.auto_pause_fullscreen = false;
        cfg.settings.restore_on_quit = false;
        cfg.settings.focus_follows_mouse = true;
        cfg.settings.show_hud = false;

        save_settings(&path, &before, &cfg.settings).expect("save settings");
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
    fn save_settings_writes_only_changed_keys() {
        let dir = std::env::temp_dir().join(format!("spacewin-save-diff-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        // The daemon loaded this file...
        let stale = parse_config(
            "version = 1
[settings]
show_hud = true
resize_step = 50
",
            &path,
        )
        .expect("parse");
        // ...then the user edited it, and the daemon has not reloaded yet.
        let edited = "version = 1
[settings]
show_hud = true
resize_step = 80 # mine
                      [settings.gaps]
inner = 6
";
        fs::write(&path, edited).expect("seed");
        let mut next = stale.settings.clone();
        next.show_hud = false;
        save_settings(&path, &stale.settings, &next).expect("save");
        let raw = fs::read_to_string(&path).expect("read");
        assert!(raw.contains("resize_step = 80 # mine"), "external edit reverted:
{raw}");
        assert!(!raw.contains("layout"), "unchanged key written:
{raw}");
        let reloaded = load_config(&path).expect("reload");
        assert!(!reloaded.settings.show_hud);
        assert_eq!(reloaded.settings.resize_step, 80);
        assert_eq!(reloaded.settings.gaps.inner, 6);
        // Nothing changed: the file is left byte for byte.
        save_settings(&path, &next, &next).expect("no-op save");
        assert_eq!(fs::read_to_string(&path).expect("read"), raw);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotkey_overrides_match_the_chord_not_its_spelling() {
        let mut hk = HotkeysConfig::default();
        hk.bindings.insert("shift+alt+p".into(), "none".into());
        hk.bindings.insert("Alt + Shift + R".into(), "balance".into());
        hk.bindings.insert("ctrl+alt+x".into(), "retile".into());
        hk.bindings.insert("alt+ctrl+x".into(), "float".into());
        let map = hk.resolved_bindings();
        assert!(!map.contains_key("alt+shift+p"), "unbind by another spelling ignored");
        assert_eq!(map.get("alt+shift+r").map(String::as_str), Some("balance"));
        assert!(!map.contains_key("alt + shift + r"), "default chord registered twice");
        assert_eq!(map.len(), DEFAULT_HOTKEYS.len() - 1 + 2);
        // Two user spellings of one new chord are both kept (registration reports the second).
        assert!(map.contains_key("ctrl+alt+x") && map.contains_key("alt+ctrl+x"));
    }

    #[test]
    fn title_and_aumid_rules_ignore_case_beyond_ascii() {
        let rule = WindowRule {
            exe: None,
            class: None,
            title_contains: Some("übersicht".into()),
            aumid: None,
            action: Some(RuleAction::Float),
            monitor: None,
        };
        assert!(rule.matches("a.exe", "C", "Übersicht – Projekt", None));
        assert!(!rule.matches("a.exe", "C", "Overview", None));
        let aumid_rule = WindowRule {
            title_contains: None,
            aumid: Some("ПРИЛОЖЕНИЕ".into()),
            ..rule.clone()
        };
        assert!(aumid_rule.matches("a.exe", "C", "", Some("Vendor.приложение_1")));
        assert!(contains_ignore_case("Inbox - Mail", "MAIL"));
        assert!(contains_ignore_case("anything", ""));
        assert!(eq_ignore_case("ÉTÉ", "été"));
        assert!(!eq_ignore_case("été", "ete"));
    }

    #[test]
    fn unknown_keys_and_out_of_range_values_are_reported() {
        let raw = r#"
version = 1
colour = "red"
[settings]
layuot = "columns"
inner_gap = 8
resize_step = 5
[settings.gaps]
inner = 500
[hotkeys]
enabeld = false
[hotkeys.bindings]
"alt+=" = "resize grow"
[[monitors]]
match = "Built-in"
gap = 4
[[rules]]
exe_name = "a.exe"
action = "float"
"#;
        let cfg = parse_config(raw, Path::new("config.toml")).expect("unknown keys still load");
        let mut found = unknown_keys(raw);
        found.sort();
        assert_eq!(
            found,
            [
                "colour",
                "hotkeys.enabeld",
                "monitors[0].gap",
                "rules[0].exe_name",
                "settings.inner_gap",
                "settings.layuot"
            ]
        );
        assert!(cfg.warnings.iter().any(|w| w.contains("`settings.layuot`")));
        assert!(cfg.warnings.iter().any(|w| w.starts_with("settings.gaps.inner = 500")));
        assert!(cfg.warnings.iter().any(|w| w.starts_with("settings.resize_step = 5")));
        assert_eq!(cfg.redacted_json()["warnings"].as_array().map(Vec::len), Some(cfg.warnings.len()));
        assert!(parse_config(DEFAULT_CONFIG_TOML, Path::new("c")).expect("default").warnings.is_empty());
    }

    #[test]
    fn every_serialized_config_key_is_a_known_key() {
        let mut cfg = Config::default();
        cfg.settings.gaps.top = Some(1);
        cfg.settings.gaps.bottom = Some(1);
        cfg.settings.gaps.left = Some(1);
        cfg.settings.gaps.right = Some(1);
        cfg.hotkeys.bindings.insert("alt+=".into(), "resize grow".into());
        cfg.monitors.push(MonitorOverride {
            match_name: "m".into(),
            layout: Some(LayoutMode::Columns),
            inner_gap: Some(1),
            outer_gap: Some(1),
            single_window_max_width: Some(1),
            single_window_max_height: Some(1),
            ignore: Some(true),
        });
        cfg.rules.push(WindowRule {
            exe: Some("a.exe".into()),
            class: Some("c".into()),
            title_contains: Some("t".into()),
            aumid: Some("u".into()),
            action: Some(RuleAction::Float),
            monitor: Some("m".into()),
        });
        let raw = toml::to_string(&cfg).expect("serialize");
        assert!(unknown_keys(&raw).is_empty(), "{:?}", unknown_keys(&raw));
    }

    #[test]
    fn writers_refuse_a_config_that_does_not_load() {
        let dir = std::env::temp_dir().join(format!("spacewin-invalid-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        for raw in [
            "version = 1
[settings]
layout = \"colums\"
agent_remote_token = \"placeholder-token\"
",
            "version = 2
[settings]
agent_remote_token = \"placeholder-token\"
",
        ] {
            fs::write(&path, raw).expect("seed");
            assert!(load_config(&path).is_err());
            let defaults = SettingsConfig::default();
            assert!(save_settings(&path, &defaults, &defaults).is_err());
            assert!(append_float_rule(&path, "a.exe").is_err());
            assert!(upsert_monitor_override(&path, "m", Some(LayoutMode::Columns), None).is_err());
            let rule = WindowRule {
                exe: Some("a.exe".into()),
                class: None,
                title_contains: None,
                aumid: None,
                action: Some(RuleAction::Float),
                monitor: None,
            };
            assert!(upsert_window_rule(&path, &rule).is_err());
            assert_eq!(fs::read_to_string(&path).expect("read"), raw, "file was changed");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_lock_is_exclusive_and_writes_leave_no_temp_files() {
        let dir = std::env::temp_dir().join(format!("spacewin-lock-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);
        let held = ConfigLock::acquire(&path).expect("first lock");
        let other = path.clone();
        let blocked = std::thread::spawn(move || {
            ConfigLock::acquire_within(&other, Duration::from_millis(100)).is_err()
        });
        assert!(blocked.join().expect("thread"), "second writer got the lock");
        drop(held);
        let _again = ConfigLock::acquire_within(&path, Duration::from_millis(100)).expect("relock");
        drop(_again);

        for i in 0..3 {
            replace_file(&path, format!("version = 1 # {i}
").as_bytes()).expect("replace");
        }
        assert_eq!(fs::read_to_string(&path).expect("read"), "version = 1 # 2
");
        assert!(append_float_rule(&path, "a.exe").expect("append under lock"));
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .expect("list")
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp") || n.ends_with(".bak"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writers_keep_inline_array_rules_and_monitors() {
        let dir = std::env::temp_dir().join(format!("spacewin-inline-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let seed = "version = 1
rules = [{ exe = \"keep.exe\", action = \"float\" }, { exe = \"two.exe\", action = \"tile\" }]
monitors = [{ match = \"Built-in\", layout = \"columns\" }]

[settings]
# keep this comment
layout = \"dwindle\"
";
        fs::write(&path, seed).expect("seed");

        assert!(append_float_rule(&path, "new.exe").expect("append"));
        let cfg = load_config(&path).expect("reload");
        let exes: Vec<_> = cfg.rules.iter().filter_map(|r| r.exe.as_deref()).collect();
        assert_eq!(exes, ["keep.exe", "two.exe", "new.exe"]);

        upsert_monitor_override(&path, "DELL", None, Some(true)).expect("monitor");
        let cfg = load_config(&path).expect("reload");
        assert_eq!(cfg.monitors.len(), 2);
        assert_eq!(cfg.monitors[0].layout, Some(LayoutMode::Columns));
        assert!(fs::read_to_string(&path).expect("read").contains("# keep this comment"));

        fs::write(&path, seed).expect("reseed");
        assert!(remove_rule_at(&path, 1).expect("remove inline"));
        let exes: Vec<String> = load_config(&path)
            .expect("reload")
            .rules
            .iter()
            .filter_map(|r| r.exe.clone())
            .collect();
        assert_eq!(exes, ["keep.exe"]);

        fs::write(&path, "version = 1
rules = []
").expect("empty inline");
        assert!(append_float_rule(&path, "a.exe").expect("append to empty"));
        assert_eq!(load_config(&path).expect("reload").rules.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_skips_only_an_unmixed_own_write() {
        let t = |s: u64, len: u64| Some((std::time::UNIX_EPOCH + Duration::from_secs(s), len));
        let own = Some((t(1, 10), t(2, 20)));
        assert!(own_write_matches(own, t(1, 10), t(2, 20)));
        // The user saved after SpaceWin's write: reload.
        assert!(!own_write_matches(own, t(1, 10), t(3, 20)));
        // The user saved just before SpaceWin's write and the watcher had not seen it: reload.
        assert!(!own_write_matches(own, t(0, 5), t(2, 20)));
        assert!(!own_write_matches(None, t(1, 10), t(2, 20)));
        assert!(!own_write_matches(Some((t(1, 10), None)), t(1, 10), None));
        // A real write records the stamps the watcher will see.
        let dir = std::env::temp_dir().join(format!("spacewin-stamp-{}", std::process::id()));
        let path = dir.join("config.toml");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let before = file_stamp(&path);
        assert!(before.is_none());
        write_atomic(&path, b"version = 1
").expect("write");
        assert!(file_stamp(&path).is_some_and(|(_, len)| len == 12));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_config_override_is_made_absolute() {
        let p = absolute_path(PathBuf::from("config.toml"));
        assert!(p.is_absolute());
        assert!(p.parent().is_some_and(|d| !d.as_os_str().is_empty()));
        assert!(p.ends_with("config.toml"));
    }

    #[test]
    fn display_paths_hide_the_profile_folder() {
        let profile = Path::new(r"C:\Profiles\sample-user");
        assert_eq!(
            display_path_under(
                &profile.join(".config").join("spacewin").join("config.toml"),
                Some(profile)
            ),
            r"%USERPROFILE%\.config\spacewin\config.toml"
        );
        assert_eq!(
            display_path_under(Path::new(r"D:\elsewhere\cfg\config.toml"), Some(profile)),
            r"...\config.toml"
        );
        assert_eq!(
            display_path_under(Path::new(r"D:\x\session.json"), None),
            r"...\session.json"
        );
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
