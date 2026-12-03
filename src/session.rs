//! Crash-safe session & layout-tree persistence (`%USERPROFILE%\.local\state\spacewin\session.json`).
//!
//! Stores original pre-tiling window frames, manual float states, home monitors, and per-monitor
//! `LayoutTree` split ratios keyed by `(hwnd, launched_at, exe)` so restarts and Gaming Mode
//! lockdown/restore cycles preserve your exact layout without matching stale recycled HWNDs.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config;
use crate::core::{LayoutTree, Rect};
use crate::win32::fs_guard;

pub const SESSION_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SavedWindowSig {
    pub hwnd: u32,
    pub exe: String,
    pub launched_at: u64,
}

impl SavedWindowSig {
    #[must_use]
    pub fn matches_live(&self, hwnd: u32, exe: &str, launched_at: u64) -> bool {
        if self.hwnd != hwnd {
            return false;
        }
        if self.launched_at != 0 && launched_at != 0 {
            return self.launched_at == launched_at;
        }
        !self.exe.is_empty() && self.exe.eq_ignore_ascii_case(exe)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SavedSlot {
    pub slot_id: u64,
    pub sig: SavedWindowSig,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SavedMonitor {
    pub tree: LayoutTree,
    pub slots: Vec<SavedSlot>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SavedOriginalFrame {
    pub sig: SavedWindowSig,
    pub rect: Rect,
    /// Set when the window was maximised before tiling: its restored ("normal") rect in
    /// workspace coordinates, so restore can maximise it again. Absent in older files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maximized_normal: Option<Rect>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SavedHomeMonitor {
    pub sig: SavedWindowSig,
    pub monitor_id: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionState {
    pub version: u32,
    pub monitors: HashMap<String, SavedMonitor>,
    pub original_frames: Vec<SavedOriginalFrame>,
    pub manual_floats: Vec<SavedWindowSig>,
    pub home_monitors: Vec<SavedHomeMonitor>,
}

pub fn load_session(path: &Path) -> Option<SessionState> {
    let raw = fs_guard::read_to_string(path).ok()?;
    if raw.trim().is_empty() {
        // `clear_session` empties the file when elevated: that is "no session", not damage.
        return None;
    }
    let state: SessionState = match serde_json::from_str(&raw) {
        Ok(state) => state,
        Err(err) => {
            crate::sw_log!("session.json is unreadable, starting without it: {err}");
            return None;
        }
    };
    if state.version != SESSION_VERSION {
        crate::sw_log!(
            "session.json has version {}, expected {SESSION_VERSION}; starting without it",
            state.version
        );
        return None;
    }
    Some(state)
}

pub fn save_session(path: &Path, state: &SessionState) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(state)
        .map_err(|e| format!("failed to serialize session: {e}"))?;
    if fs_guard::active() {
        // Elevated: no tmp-file rename in the user-writable state folder (see fs_guard).
        return fs_guard::write_in_place(path, &json)
            .map_err(|e| format!("failed to save {}: {e}", path.display()));
    }
    config::replace_file(path, &json)
}

pub fn clear_session() {
    let p = config::session_path();
    if fs_guard::active() {
        // Elevated: empty the verified file instead of deleting by path. An empty session
        // fails to parse and loads as "no session".
        if fs::symlink_metadata(&p).is_ok() {
            let _ = fs_guard::write_in_place(&p, b"");
        }
        return;
    }
    let _ = fs::remove_file(p);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Axis, SlotId};

    #[test]
    fn original_frames_without_maximized_state_still_load() {
        // Files written before maximised state was recorded have no `maximized_normal`.
        let raw = r#"{"sig":{"hwnd":4660,"exe":"notepad.exe","launched_at":1},
            "rect":{"x":10,"y":20,"width":800,"height":600}}"#;
        let frame: SavedOriginalFrame = serde_json::from_str(raw).expect("old frame parses");
        assert_eq!(frame.rect, Rect::new(10, 20, 800, 600));
        assert_eq!(frame.maximized_normal, None);
        let json = serde_json::to_string(&frame).expect("serialize");
        assert!(!json.contains("maximized_normal"));
    }

    #[test]
    fn session_roundtrips_and_rejects_stale_hwnd_reuse() {
        let dir = std::env::temp_dir().join(format!("spacewin-session-test-{}", std::process::id()));
        let path = dir.join("session.json");
        let _ = fs::remove_dir_all(&dir);

        let sig = SavedWindowSig {
            hwnd: 0x1234,
            exe: "chrome.exe".into(),
            launched_at: 999_888_777,
        };
        let mut monitors = HashMap::new();
        monitors.insert(
            "DISPLAY-PRIMARY".into(),
            SavedMonitor {
                tree: LayoutTree::flat(Axis::Horizontal, [SlotId(1), SlotId(2)]),
                slots: vec![SavedSlot {
                    slot_id: 1,
                    sig: sig.clone(),
                }],
            },
        );
        let session = SessionState {
            version: SESSION_VERSION,
            monitors,
            original_frames: vec![SavedOriginalFrame {
                sig: sig.clone(),
                rect: Rect::new(100, 100, 1200, 800),
                maximized_normal: Some(Rect::new(200, 150, 900, 600)),
            }],
            manual_floats: vec![sig.clone()],
            home_monitors: vec![SavedHomeMonitor {
                sig: sig.clone(),
                monitor_id: "DISPLAY-PRIMARY".into(),
            }],
        };

        save_session(&path, &session).expect("save session");
        let loaded = load_session(&path).expect("load session");
        assert_eq!(loaded, session);
        assert!(sig.matches_live(0x1234, "chrome.exe", 999_888_777));
        assert!(!sig.matches_live(0x1234, "chrome.exe", 111_222_333));
        assert!(!sig.matches_live(0x9999, "chrome.exe", 999_888_777));
        let _ = fs::remove_dir_all(&dir);
    }
}
