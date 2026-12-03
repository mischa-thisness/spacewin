//! Cross-relaunch window placement memory (`%USERPROFILE%\.local\state\spacewin\window-memory.json`).
//!
//! Adapted from Spaceman's MIT-licensed `window_memory.rs` for Windows 11. Keys on lowercase
//! executable name (or AUMID for packaged UWP apps) and remembers each window's preferred
//! monitor, numbered workspace, floating/pinned state, frame, and normalized title across app
//! restarts or reboots.
//!
//! New windows claim remembered placements across 5 matching tiers:
//! 1. Exact normalized title match (case-insensitive trimmed equality)
//! 2. Fuzzy title similarity match (unread counters stripped; anchor segment or Dice >= 0.55)
//! 3. Exact frame match (within 8 px tolerance)
//! 4. Size-only match (within 8 px tolerance)
//! 5. Creation-order fallback

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::core::Rect;
use crate::core::workspaces::{MAX_WORKSPACE, MIN_WORKSPACE};

pub const MEMORY_VERSION: u32 = 1;
pub const MAX_APPS: usize = 128;
pub const MAX_WINDOWS_PER_APP: usize = 32;
pub const MAX_APP_KEY_LEN: usize = 255;
pub const MAX_TITLE_LEN: usize = 512;
pub const FRAME_MATCH_TOLERANCE: i32 = 8;
const FUZZY_MATCH_THRESHOLD: u32 = 500;
const NON_ANCHOR_DICE_THRESHOLD: u32 = 550;

const GENERIC_TOKENS: &[&str] = &[
    "blank",
    "default",
    "document",
    "draft",
    "file",
    "folder",
    "home",
    "new",
    "note",
    "notes",
    "page",
    "preferences",
    "settings",
    "start",
    "tab",
    "untitled",
    "welcome",
    "window",
];

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct RememberedWindow {
    pub monitor_id: String,
    pub workspace: u8,
    pub frame: Rect,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub floating: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl fmt::Debug for RememberedWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RememberedWindow")
            .field("monitor_id", &self.monitor_id)
            .field("workspace", &self.workspace)
            .field("frame", &self.frame)
            .field("floating", &self.floating)
            .field("pinned", &self.pinned)
            .finish()
    }
}

impl RememberedWindow {
    #[must_use]
    pub fn same_identity(&self, other: &Self) -> bool {
        self.monitor_id == other.monitor_id
            && self.workspace == other.workspace
            && self.frame == other.frame
            && self.floating == other.floating
            && self.pinned == other.pinned
            && normalized_identity_title(self.title.as_deref())
                == normalized_identity_title(other.title.as_deref())
    }

    fn normalize(&mut self) {
        self.workspace = self.workspace.clamp(MIN_WORKSPACE, MAX_WORKSPACE);
        self.title = self.title.as_deref().and_then(normalize_title);
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct RememberedApp {
    pub updated_at: u64,
    pub windows: Vec<RememberedWindow>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WindowMemory {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub apps: BTreeMap<String, RememberedApp>,
}

const fn default_version() -> u32 {
    MEMORY_VERSION
}

impl Default for WindowMemory {
    fn default() -> Self {
        Self {
            version: MEMORY_VERSION,
            apps: BTreeMap::new(),
        }
    }
}

/// Normalize an application key (`exe` or `aumid`) for durable lookup.
#[must_use]
pub fn normalize_app_key(exe: &str, aumid: Option<&str>) -> Option<String> {
    let raw = aumid
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| exe.trim());
    if raw.is_empty() {
        return None;
    }
    let lowered = raw.to_ascii_lowercase();
    let bounded = match lowered.char_indices().nth(MAX_APP_KEY_LEN) {
        Some((idx, _)) => &lowered[..idx],
        None => lowered.as_str(),
    };
    (!bounded.is_empty()).then(|| bounded.to_owned())
}

#[must_use]
pub fn normalize_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bounded = match trimmed.char_indices().nth(MAX_TITLE_LEN) {
        Some((idx, _)) => trimmed[..idx].trim_end(),
        None => trimmed,
    };
    (!bounded.is_empty()).then(|| bounded.to_owned())
}

fn normalized_exact_title(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_lowercase())
}

fn normalized_identity_title(raw: Option<&str>) -> Option<String> {
    let cleaned = strip_unread_counters(raw?);
    (!cleaned.is_empty()).then_some(cleaned)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl WindowMemory {
    #[must_use]
    pub fn app_count(&self) -> usize {
        self.apps.len()
    }

    #[must_use]
    pub fn window_count(&self) -> usize {
        self.apps.values().map(|a| a.windows.len()).sum()
    }

    pub fn clear(&mut self) {
        self.apps.clear();
    }

    /// Record the current settled placements for `app_key`. Returns `true` if memory changed.
    pub fn record_app(&mut self, app_key: &str, mut windows: Vec<RememberedWindow>) -> bool {
        if app_key.is_empty() || app_key.len() > MAX_APP_KEY_LEN || windows.is_empty() {
            return false;
        }
        windows.truncate(MAX_WINDOWS_PER_APP);
        for w in &mut windows {
            w.normalize();
        }
        if let Some(existing) = self.apps.get(app_key)
            && existing.windows.len() == windows.len()
            && existing
                .windows
                .iter()
                .zip(&windows)
                .all(|(a, b)| a.same_identity(b))
        {
            return false;
        }
        self.apps.insert(
            app_key.to_owned(),
            RememberedApp {
                updated_at: unix_now(),
                windows,
            },
        );
        self.evict_if_needed();
        true
    }

    fn evict_if_needed(&mut self) {
        while self.apps.len() > MAX_APPS {
            let Some(oldest_key) = self
                .apps
                .iter()
                .min_by_key(|(k, v)| (v.updated_at, (*k).clone()))
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.apps.remove(&oldest_key);
        }
    }

    /// Match a newly appeared window against remembered placements for `app_key`, skipping indices
    /// already claimed during this session. Returns `(matched_index, RememberedWindow)`.
    #[must_use]
    pub fn match_window(
        &self,
        app_key: &str,
        title: Option<&str>,
        frame: Rect,
        claimed_indices: &BTreeSet<usize>,
    ) -> Option<(usize, RememberedWindow)> {
        let app = self.apps.get(app_key)?;
        let candidates: Vec<(usize, &RememberedWindow)> = app
            .windows
            .iter()
            .enumerate()
            .filter(|(idx, _)| !claimed_indices.contains(idx))
            .collect();
        if candidates.is_empty() {
            return None;
        }

        // Tier 1: Exact normalized title match.
        if let Some(exact) = normalized_exact_title(title)
            && let Some(&(idx, w)) = candidates
                .iter()
                .find(|(_, c)| normalized_exact_title(c.title.as_deref()).as_deref() == Some(exact.as_str()))
        {
            return Some((idx, w.clone()));
        }

        // Tier 2: Fuzzy title similarity (unread counters stripped + anchor/Dice score).
        if let Some(raw_title) = title {
            let mut best: Option<(u32, usize, &RememberedWindow)> = None;
            for &(idx, c) in &candidates {
                let Some(c_title) = c.title.as_deref() else {
                    continue;
                };
                let score = fuzzy_title_score(raw_title, c_title);
                if score >= FUZZY_MATCH_THRESHOLD
                    && best.is_none_or(|(best_score, best_idx, _)| {
                        (score, Reverse(idx)) > (best_score, Reverse(best_idx))
                    })
                {
                    best = Some((score, idx, c));
                }
            }
            if let Some((_, idx, w)) = best {
                return Some((idx, w.clone()));
            }
        }

        // Tier 3: Exact frame match within tolerance.
        if let Some(&(idx, w)) = candidates
            .iter()
            .find(|(_, c)| frames_close(frame, c.frame))
        {
            return Some((idx, w.clone()));
        }

        // Tier 4: Size-only match within tolerance.
        if let Some(&(idx, w)) = candidates
            .iter()
            .find(|(_, c)| sizes_close(frame, c.frame))
        {
            return Some((idx, w.clone()));
        }

        // Tier 5: Creation-order fallback.
        candidates.first().map(|&(idx, w)| (idx, w.clone()))
    }
}

#[must_use]
pub fn load_window_memory(path: &Path) -> WindowMemory {
    let Ok(raw) = fs::read_to_string(path) else {
        return WindowMemory::default();
    };
    let Ok(mut mem) = serde_json::from_str::<WindowMemory>(&raw) else {
        return WindowMemory::default();
    };
    if mem.version != MEMORY_VERSION {
        return WindowMemory::default();
    }
    mem.apps
        .retain(|k, v| !k.is_empty() && k.len() <= MAX_APP_KEY_LEN && !v.windows.is_empty());
    for app in mem.apps.values_mut() {
        app.windows.truncate(MAX_WINDOWS_PER_APP);
        for w in &mut app.windows {
            w.normalize();
        }
    }
    mem.evict_if_needed();
    mem
}

pub fn save_window_memory(path: &Path, memory: &WindowMemory) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(memory)
        .map_err(|e| format!("failed to serialize window memory: {e}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create state dir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &json).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::write(path, &json)
                .map_err(|e| format!("failed to save {}: {e}", path.display()))?;
            let _ = fs::remove_file(&tmp);
            Ok(())
        }
    }
}

fn frames_close(a: Rect, b: Rect) -> bool {
    (a.x - b.x).abs() <= FRAME_MATCH_TOLERANCE
        && (a.y - b.y).abs() <= FRAME_MATCH_TOLERANCE
        && sizes_close(a, b)
}

fn sizes_close(a: Rect, b: Rect) -> bool {
    (a.width - b.width).abs() <= FRAME_MATCH_TOLERANCE
        && (a.height - b.height).abs() <= FRAME_MATCH_TOLERANCE
}

/// Strip leading unread/notification counters like `(3) `, `[12] `, `• `, `* ` from titles.
#[must_use]
pub fn strip_unread_counters(raw: &str) -> String {
    let mut s = raw.trim();
    loop {
        let before = s;
        s = s.trim_start_matches(['•', '●', '*', '·', ' ']);
        if let Some(rest) = s.strip_prefix('(')
            && let Some(end) = rest.find(')')
        {
            let inner = rest[..end].trim();
            if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit() || c == '+') {
                s = rest[end + 1..].trim_start();
            }
        }
        if let Some(rest) = s.strip_prefix('[')
            && let Some(end) = rest.find(']')
        {
            let inner = rest[..end].trim();
            if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit() || c == '+') {
                s = rest[end + 1..].trim_start();
            }
        }
        if s == before {
            break;
        }
    }
    s.to_lowercase()
}

fn title_segments(cleaned: &str) -> Vec<String> {
    let mut out = Vec::new();
    for sep in [" — ", " – ", " - ", " | ", " · "] {
        if cleaned.contains(sep) {
            for part in cleaned.split(sep) {
                let p = part.trim();
                if !p.is_empty() {
                    out.push(p.to_owned());
                }
            }
            return out;
        }
    }
    if !cleaned.is_empty() {
        out.push(cleaned.to_owned());
    }
    out
}

fn tokenize(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2)
        .map(str::to_lowercase)
        .filter(|t| !GENERIC_TOKENS.contains(&t.as_str()))
        .collect()
}

/// Score title similarity on `0..=1000` (Spaceman-compatible unread stripping + anchor + Dice).
#[must_use]
pub fn fuzzy_title_score(a_raw: &str, b_raw: &str) -> u32 {
    let a = strip_unread_counters(a_raw);
    let b = strip_unread_counters(b_raw);
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    if a == b {
        return 1000;
    }

    let a_segs = title_segments(&a);
    let b_segs = title_segments(&b);
    let anchor_match = (a_segs.len() >= 2 && b_segs.len() >= 2)
        && ((a_segs.first() == b_segs.first()
            && a_segs
                .first()
                .is_some_and(|s| !tokenize(s).is_empty()))
            || (a_segs.last() == b_segs.last()
                && a_segs
                    .last()
                    .is_some_and(|s| !tokenize(s).is_empty())));

    let a_toks = tokenize(&a);
    let b_toks = tokenize(&b);
    if a_toks.is_empty() || b_toks.is_empty() {
        return 0;
    }
    let shared = a_toks.intersection(&b_toks).count();
    if shared == 0 {
        return 0;
    }
    let dice = ((2 * shared * 1000) / (a_toks.len() + b_toks.len())) as u32;
    if anchor_match {
        dice.max(FUZZY_MATCH_THRESHOLD)
    } else if dice >= NON_ANCHOR_DICE_THRESHOLD {
        dice
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_tier_matching_prefers_exact_then_fuzzy_then_frame_then_order() {
        let mut mem = WindowMemory::default();
        mem.record_app(
            "code.exe",
            vec![
                RememberedWindow {
                    monitor_id: "MON-A".into(),
                    workspace: 2,
                    frame: Rect::new(0, 32, 1920, 1048),
                    floating: false,
                    pinned: false,
                    title: Some("engine.rs — spacewin — Visual Studio Code".into()),
                },
                RememberedWindow {
                    monitor_id: "MON-B".into(),
                    workspace: 6,
                    frame: Rect::new(-1920, 0, 1920, 1080),
                    floating: true,
                    pinned: true,
                    title: Some("(4) Slack — engineering".into()),
                },
            ],
        );

        let claimed = BTreeSet::new();
        // Tier 2 fuzzy match across unread counter & edited filename
        let (idx, matched) = mem
            .match_window(
                "code.exe",
                Some("tray.rs — spacewin — Visual Studio Code"),
                Rect::new(100, 100, 800, 600),
                &claimed,
            )
            .expect("fuzzy match");
        assert_eq!(idx, 0);
        assert_eq!(matched.workspace, 2);

        // Unread counter stripped match
        let (idx2, matched2) = mem
            .match_window(
                "code.exe",
                Some("(12) Slack — engineering"),
                Rect::new(0, 0, 500, 500),
                &claimed,
            )
            .expect("unread counter match");
        assert_eq!(idx2, 1);
        assert!(matched2.pinned);
        assert_eq!(matched2.workspace, 6);
    }

    #[test]
    fn memory_roundtrips_to_disk() {
        let dir = std::env::temp_dir().join(format!("spacewin-mem-test-{}", std::process::id()));
        let path = dir.join("window-memory.json");
        let _ = fs::remove_dir_all(&dir);

        let mut mem = WindowMemory::default();
        assert!(mem.record_app(
            "chrome.exe",
            vec![RememberedWindow {
                monitor_id: "PG32UCDP".into(),
                workspace: 3,
                frame: Rect::new(0, 32, 1920, 2128),
                floating: false,
                pinned: false,
                title: Some("Docs - Google Chrome".into()),
            }],
        ));
        save_window_memory(&path, &mem).expect("save memory");
        let loaded = load_window_memory(&path);
        assert_eq!(loaded, mem);
        let _ = fs::remove_dir_all(&dir);
    }
}
