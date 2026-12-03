//! Pure Spaceman-compatible numbered workspace lane model (`1..=10`).
//!
//! Supports:
//! - `WorkspaceMode::Spaceman` (default): `1..=5` belong to Primary display, `6..=10` belong to
//!   Secondary display (collapsing all `1..=10` to Primary when only 1 display is connected).
//! - `WorkspaceMode::PerMonitor`: every monitor owns its own independent `1..=10` range.
//! - `WorkspaceMode::Disabled`: single workspace (`1`) per monitor.

use serde::{Deserialize, Serialize};

pub const MIN_WORKSPACE: u8 = 1;
pub const MAX_WORKSPACE: u8 = 10;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    #[default]
    Spaceman,
    PerMonitor,
    Disabled,
}

impl WorkspaceMode {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "spaceman" | "shared" | "default" | "lanes" => Some(Self::Spaceman),
            "per_monitor" | "per-monitor" | "monitor" => Some(Self::PerMonitor),
            "disabled" | "off" | "none" | "false" => Some(Self::Disabled),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spaceman => "spaceman",
            Self::PerMonitor => "per_monitor",
            Self::Disabled => "disabled",
        }
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Spaceman => Self::PerMonitor,
            Self::PerMonitor => Self::Disabled,
            Self::Disabled => Self::Spaceman,
        }
    }
}

/// Normalize a user-supplied workspace number (`0` -> `10`, `1..=10` valid).
#[must_use]
pub fn parse_workspace_id(raw: &str) -> Option<u8> {
    let n: u8 = raw.trim().parse().ok()?;
    normalize_workspace_id(n)
}

#[must_use]
pub const fn normalize_workspace_id(n: u8) -> Option<u8> {
    match n {
        0 => Some(10),
        1..=10 => Some(n),
        _ => None,
    }
}

/// Compact display label (`1`..`9`, `0` for workspace 10 in compact strips, or `"10"` full).
#[must_use]
pub fn workspace_key_label(ws: u8) -> &'static str {
    match ws {
        1 => "1",
        2 => "2",
        3 => "3",
        4 => "4",
        5 => "5",
        6 => "6",
        7 => "7",
        8 => "8",
        9 => "9",
        10 => "0",
        _ => "?",
    }
}

/// Default starting workspace for monitor index (`0` = Primary -> `1`, `1` = Secondary -> `6` in Spaceman mode).
#[must_use]
pub const fn default_workspace_for_monitor_index(
    mode: WorkspaceMode,
    monitor_index: usize,
    total_active_monitors: usize,
) -> u8 {
    match mode {
        WorkspaceMode::Spaceman if total_active_monitors >= 2 && monitor_index == 1 => 6,
        _ => 1,
    }
}

/// Ordered list of workspace IDs assigned to `monitor_index` among `total_active_monitors`.
#[must_use]
pub fn workspaces_for_monitor_index(
    mode: WorkspaceMode,
    monitor_index: usize,
    total_active_monitors: usize,
) -> Vec<u8> {
    match mode {
        WorkspaceMode::Disabled => vec![1],
        WorkspaceMode::PerMonitor => (MIN_WORKSPACE..=MAX_WORKSPACE).collect(),
        WorkspaceMode::Spaceman => {
            if total_active_monitors <= 1 {
                (MIN_WORKSPACE..=MAX_WORKSPACE).collect()
            } else if monitor_index == 0 {
                (1..=5).collect()
            } else if monitor_index == 1 {
                (6..=10).collect()
            } else {
                (1..=5).collect()
            }
        }
    }
}

/// Resolve which monitor index owns `workspace` (in `Spaceman` mode: `1..=5` -> primary 0,
/// `6..=10` -> secondary 1 if present else 0; in `PerMonitor` mode -> `focused_monitor_index`).
#[must_use]
pub fn owner_monitor_index(
    mode: WorkspaceMode,
    workspace: u8,
    focused_monitor_index: usize,
    total_active_monitors: usize,
) -> usize {
    if total_active_monitors == 0 {
        return 0;
    }
    match mode {
        WorkspaceMode::Disabled => focused_monitor_index.min(total_active_monitors - 1),
        WorkspaceMode::PerMonitor => focused_monitor_index.min(total_active_monitors - 1),
        WorkspaceMode::Spaceman => {
            if total_active_monitors >= 2 && workspace >= 6 {
                1
            } else {
                0
            }
        }
    }
}

/// Step one workspace forward (`+1`) or backward (`-1`) within `ordered` (stops at ends, matching Spaceman).
#[must_use]
pub fn step_workspace(ordered: &[u8], current: u8, forward: bool) -> Option<u8> {
    let idx = ordered.iter().position(|&w| w == current)?;
    if forward {
        ordered.get(idx + 1).copied()
    } else {
        idx.checked_sub(1).and_then(|prev| ordered.get(prev).copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaceman_lanes_split_dual_monitor_and_collapse_single() {
        assert_eq!(
            workspaces_for_monitor_index(WorkspaceMode::Spaceman, 0, 2),
            vec![1, 2, 3, 4, 5]
        );
        assert_eq!(
            workspaces_for_monitor_index(WorkspaceMode::Spaceman, 1, 2),
            vec![6, 7, 8, 9, 10]
        );
        assert_eq!(
            workspaces_for_monitor_index(WorkspaceMode::Spaceman, 0, 1),
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10]
        );
        assert_eq!(owner_monitor_index(WorkspaceMode::Spaceman, 3, 1, 2), 0);
        assert_eq!(owner_monitor_index(WorkspaceMode::Spaceman, 7, 0, 2), 1);
        assert_eq!(owner_monitor_index(WorkspaceMode::Spaceman, 7, 0, 1), 0);
        assert_eq!(parse_workspace_id("0"), Some(10));
        assert_eq!(parse_workspace_id("10"), Some(10));
        assert_eq!(parse_workspace_id("11"), None);
    }

    #[test]
    fn step_workspace_stops_at_boundaries() {
        let lane = [1, 2, 3, 4, 5];
        assert_eq!(step_workspace(&lane, 1, false), None);
        assert_eq!(step_workspace(&lane, 1, true), Some(2));
        assert_eq!(step_workspace(&lane, 5, true), None);
        assert_eq!(step_workspace(&lane, 5, false), Some(4));
    }
}
