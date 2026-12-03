//! Spatial directional focus and cross-monitor neighbor resolution.
//!
//! Adapted from `anomalyco/spaceman` (`src/navigation.rs`, MIT License, © 2026 Kit Langton).

use std::collections::HashMap;

use super::{Direction, Rect, SlotId};

const EDGE_TOLERANCE: i64 = 8;
/// Maximum seam gap (including inner gaps) still treated as directly bordering for `recent_focus`.
const BORDER_NEIGHBOR_GAP: i64 = 64;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NavTile {
    pub monitor_id: String,
    pub slot: SlotId,
    pub hwnd: u32,
    pub frame: Rect,
    pub monitor_bounds: Rect,
}

/// Find the best tile in `direction` from `focused_hwnd`:
/// 1. Same monitor: tiles overlapping perpendicularly ahead, nearest edge first.
/// 2. Cross-monitor: nearest monitor in `direction`, then closest tile on it.
#[must_use]
pub fn target(
    tiles: &[NavTile],
    focused_hwnd: u32,
    direction: Direction,
) -> Option<&NavTile> {
    target_with_recency(tiles, focused_hwnd, direction, None)
}

/// Find the best tile in `direction` from `focused_hwnd`, optionally preferring the most
/// recently focused bordering tile (matching Spaceman's `recent_focus`).
/// Higher rank values in `recent_ranks` indicate more recently focused tiles.
#[must_use]
pub fn target_with_recency<'a>(
    tiles: &'a [NavTile],
    focused_hwnd: u32,
    direction: Direction,
    recent_ranks: Option<&HashMap<u32, usize>>,
) -> Option<&'a NavTile> {
    let current = tiles.iter().find(|t| t.hwnd == focused_hwnd)?;
    let local: Vec<&NavTile> = tiles
        .iter()
        .filter(|t| t.monitor_id == current.monitor_id && t.hwnd != focused_hwnd)
        .collect();
    if let Some(hit) = pick_neighbor_with_recency(local.into_iter(), current.frame, direction, recent_ranks) {
        return Some(hit);
    }

    // Cross-monitor jump: pick nearest monitor ahead in `direction`, then nearest tile on it.
    let other_monitors: Vec<&NavTile> = tiles
        .iter()
        .filter(|t| t.monitor_id != current.monitor_id)
        .collect();
    let best_mon_id = other_monitors
        .iter()
        .filter_map(|t| {
            let score = rect_direction_score(current.monitor_bounds, t.monitor_bounds, direction)?;
            Some((score, t.monitor_id.as_str()))
        })
        .min_by_key(|(score, _)| *score)
        .map(|(_, id)| id)?;

    let on_target_mon = other_monitors
        .into_iter()
        .filter(|t| t.monitor_id == best_mon_id);
    pick_neighbor_with_recency(on_target_mon, current.frame, direction, recent_ranks).or_else(|| {
        tiles
            .iter()
            .filter(|t| t.monitor_id == best_mon_id)
            .min_by_key(|t| center_distance_sq(current.frame, t.frame))
    })
}

/// Find the adjacent monitor ID in `direction` (even if that monitor currently has zero tiles!).
#[must_use]
pub fn adjacent_monitor<'a>(
    monitors: &'a [(String, Rect)],
    current_id: &str,
    direction: Direction,
) -> Option<&'a str> {
    let (_, current_rect) = monitors.iter().find(|(id, _)| id == current_id)?;
    monitors
        .iter()
        .filter(|(id, _)| id != current_id)
        .filter_map(|(id, rect)| {
            let score = rect_direction_score(*current_rect, *rect, direction)?;
            Some((score, id.as_str()))
        })
        .min_by_key(|(score, _)| *score)
        .map(|(_, id)| id)
}

fn pick_neighbor_with_recency<'a>(
    candidates: impl Iterator<Item = &'a NavTile>,
    origin: Rect,
    direction: Direction,
    recent_ranks: Option<&HashMap<u32, usize>>,
) -> Option<&'a NavTile> {
    let scored: Vec<((u8, i64, i64), &'a NavTile)> = candidates
        .filter_map(|tile| {
            let score = rect_direction_score(origin, tile.frame, direction)?;
            Some((score, tile))
        })
        .collect();

    if let Some(ranks) = recent_ranks {
        // Find the closest bordering gap (band_miss == 0). Any candidate on that shared seam
        // (within EDGE_TOLERANCE of the closest gap, capped at BORDER_NEIGHBOR_GAP) competes
        // by recency first — never reaching past a nearer tile.
        if let Some(min_gap) = scored
            .iter()
            .filter(|((band_miss, gap, _), _)| *band_miss == 0 && *gap <= BORDER_NEIGHBOR_GAP)
            .map(|((_, gap, _), _)| *gap)
            .min()
        {
            let best_recent = scored
                .iter()
                .filter(|((band_miss, gap, _), _)| {
                    *band_miss == 0 && *gap <= min_gap + EDGE_TOLERANCE
                })
                .filter_map(|(score, tile)| {
                    let rank = *ranks.get(&tile.hwnd)?;
                    Some((std::cmp::Reverse(rank), *score, *tile))
                })
                .min_by_key(|(rev_rank, score, _)| (*rev_rank, *score))
                .map(|(_, _, tile)| tile);
            if best_recent.is_some() {
                return best_recent;
            }
        }
    }

    scored
        .into_iter()
        .min_by_key(|(score, _)| *score)
        .map(|(_, tile)| tile)
}

/// Returns `(band_miss, primary_gap, secondary_distance)` where `band_miss = 0` means the
/// candidate's perpendicular span overlaps `origin` (strongly preferred over diagonal misses).
fn rect_direction_score(origin: Rect, cand: Rect, direction: Direction) -> Option<(u8, i64, i64)> {
    let (primary_gap, perp_overlap, perp_dist) = match direction {
        Direction::Right => {
            let gap = i64::from(cand.x) - i64::from(origin.right());
            if gap < -EDGE_TOLERANCE || cand.center().0 <= origin.center().0 {
                return None;
            }
            let overlap = i64::from(origin.bottom().min(cand.bottom()))
                - i64::from(origin.y.max(cand.y));
            let pdist = (i64::from(cand.center().1) - i64::from(origin.center().1)).abs();
            (gap.max(0), overlap, pdist)
        }
        Direction::Left => {
            let gap = i64::from(origin.x) - i64::from(cand.right());
            if gap < -EDGE_TOLERANCE || cand.center().0 >= origin.center().0 {
                return None;
            }
            let overlap = i64::from(origin.bottom().min(cand.bottom()))
                - i64::from(origin.y.max(cand.y));
            let pdist = (i64::from(cand.center().1) - i64::from(origin.center().1)).abs();
            (gap.max(0), overlap, pdist)
        }
        Direction::Down => {
            let gap = i64::from(cand.y) - i64::from(origin.bottom());
            if gap < -EDGE_TOLERANCE || cand.center().1 <= origin.center().1 {
                return None;
            }
            let overlap = i64::from(origin.right().min(cand.right()))
                - i64::from(origin.x.max(cand.x));
            let pdist = (i64::from(cand.center().0) - i64::from(origin.center().0)).abs();
            (gap.max(0), overlap, pdist)
        }
        Direction::Up => {
            let gap = i64::from(origin.y) - i64::from(cand.bottom());
            if gap < -EDGE_TOLERANCE || cand.center().1 >= origin.center().1 {
                return None;
            }
            let overlap = i64::from(origin.right().min(cand.right()))
                - i64::from(origin.x.max(cand.x));
            let pdist = (i64::from(cand.center().0) - i64::from(origin.center().0)).abs();
            (gap.max(0), overlap, pdist)
        }
    };
    let band_miss = u8::from(perp_overlap <= 0);
    Some((band_miss, primary_gap, perp_dist))
}

fn center_distance_sq(a: Rect, b: Rect) -> i64 {
    let dx = i64::from(a.center().0 - b.center().0);
    let dy = i64::from(a.center().1 - b.center().1);
    dx * dx + dy * dy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigates_within_monitor_and_crosses_to_left_display() {
        let primary = Rect::new(0, 0, 3840, 2160);
        let secondary = Rect::new(-2560, 292, 2560, 1600);
        let tiles = vec![
            NavTile {
                monitor_id: "secondary".into(),
                slot: SlotId(1),
                hwnd: 10,
                frame: Rect::new(-2560, 324, 2560, 1568),
                monitor_bounds: secondary,
            },
            NavTile {
                monitor_id: "primary".into(),
                slot: SlotId(2),
                hwnd: 20,
                frame: Rect::new(0, 32, 1920, 2128),
                monitor_bounds: primary,
            },
            NavTile {
                monitor_id: "primary".into(),
                slot: SlotId(3),
                hwnd: 30,
                frame: Rect::new(1920, 32, 1920, 2128),
                monitor_bounds: primary,
            },
        ];

        assert_eq!(target(&tiles, 30, Direction::Left).map(|t| t.hwnd), Some(20));
        assert_eq!(target(&tiles, 20, Direction::Left).map(|t| t.hwnd), Some(10));
        assert_eq!(target(&tiles, 10, Direction::Right).map(|t| t.hwnd), Some(20));
    }

    #[test]
    fn recent_focus_prefers_most_recent_bordering_tile_only() {
        let primary = Rect::new(0, 0, 2000, 1000);
        // Layout: 1 | (2 / 3)
        let tiles = vec![
            NavTile {
                monitor_id: "p".into(),
                slot: SlotId(1),
                hwnd: 1,
                frame: Rect::new(0, 0, 1000, 1000),
                monitor_bounds: primary,
            },
            NavTile {
                monitor_id: "p".into(),
                slot: SlotId(2),
                hwnd: 2,
                frame: Rect::new(1008, 0, 992, 496),
                monitor_bounds: primary,
            },
            NavTile {
                monitor_id: "p".into(),
                slot: SlotId(3),
                hwnd: 3,
                frame: Rect::new(1008, 504, 992, 496),
                monitor_bounds: primary,
            },
        ];
        // Without recency, center distance picks tile 2 (tie broken by first).
        assert_eq!(target(&tiles, 1, Direction::Right).map(|t| t.hwnd), Some(2));
        // With tile 3 more recently focused than tile 2, jumping right returns to tile 3!
        let mut ranks = HashMap::new();
        ranks.insert(2, 1);
        ranks.insert(3, 5);
        assert_eq!(
            target_with_recency(&tiles, 1, Direction::Right, Some(&ranks)).map(|t| t.hwnd),
            Some(3)
        );
    }
}
