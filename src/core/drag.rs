//! Spaceman-faithful drag-to-reorder, edge-band docking, and tile-nesting geometry.
//!
//! Adapted from `anomalyco/spaceman` (`src/app/commands/drag.rs`, MIT License, © 2026 Kit Langton).

use super::{Direction, LayoutTree, Rect, SlotId, Spacing};

/// Logical DIP depth of the left/right display edge drop bands (and top/bottom on portrait monitors).
pub const DISPLAY_EDGE_DROP_BAND_DIPS: i32 = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PointerBounds {
    pub min_x: i32,
    pub max_x: i32,
    pub min_y: i32,
    pub max_y: i32,
}

impl PointerBounds {
    #[must_use]
    pub const fn new(x: i32, y: i32) -> Self {
        Self {
            min_x: x,
            max_x: x,
            min_y: y,
            max_y: y,
        }
    }

    pub fn extend(&mut self, x: i32, y: i32) {
        self.min_x = self.min_x.min(x);
        self.max_x = self.max_x.max(x);
        self.min_y = self.min_y.min(y);
        self.max_y = self.max_y.max(y);
    }

    #[must_use]
    pub const fn entirely_inside(self, rect: Rect) -> bool {
        self.min_x >= rect.x
            && self.max_x < rect.x + rect.width
            && self.min_y >= rect.y
            && self.max_y < rect.y + rect.height
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DropTarget {
    /// Dock into a full-height half-width column on the display's left/right edge
    /// (or full-width half-height row on a portrait display's top/bottom edge).
    DisplayEdge(Direction),
    /// Swap with (`direction == None`) or nest beside (`direction == Some(dir)`) a sibling tile.
    LocalTile {
        target: SlotId,
        direction: Option<Direction>,
    },
    /// Move the dragged window onto a different monitor's auto-tiling layout.
    OtherDisplay(String),
    /// Return to pre-drag layout without editing.
    None,
}

#[derive(Clone, Debug)]
pub struct DragMonitorView {
    pub id: String,
    pub bounds: Rect,
    pub work_area: Rect,
    pub usable: Rect,
    pub scale: f32,
}

#[derive(Clone, Debug)]
pub struct DragTileView {
    pub monitor_id: String,
    pub slot: SlotId,
    pub frame: Rect,
}

/// Resolve drop intent from cursor position, arming bounds, monitors, and pre-drag tile frames.
#[must_use]
pub fn resolve_drop_target(
    dragged_slot: SlotId,
    source_monitor_id: &str,
    point: (i32, i32),
    bounds: PointerBounds,
    monitors: &[DragMonitorView],
    tiles: &[DragTileView],
) -> DropTarget {
    let source = monitors.iter().find(|m| m.id == source_monitor_id);

    if let Some(src) = source {
        let band_px = ((DISPLAY_EDGE_DROP_BAND_DIPS as f32) * src.scale).round() as i32;
        if let Some(dir) = display_edge_drop(point, src.work_area, src.usable, band_px, bounds) {
            return DropTarget::DisplayEdge(dir);
        }
        if src.usable.height > src.usable.width
            && let Some(dir) =
                display_row_drop(point, src.work_area, src.usable, src.bounds, band_px, bounds)
        {
            return DropTarget::DisplayEdge(dir);
        }
    }

    // Hit-test existing tiles (excluding the dragged tile itself).
    if let Some(tile) = tiles
        .iter()
        .find(|t| t.slot != dragged_slot && t.frame.contains(point.0, point.1))
    {
        if tile.monitor_id != source_monitor_id {
            return DropTarget::OtherDisplay(tile.monitor_id.clone());
        }
        return DropTarget::LocalTile {
            target: tile.slot,
            direction: drop_direction(point, tile.frame),
        };
    }

    // Empty area on another monitor -> move to that monitor.
    if let Some(mon) = monitors
        .iter()
        .find(|m| m.bounds.contains(point.0, point.1) && m.id != source_monitor_id)
    {
        return DropTarget::OtherDisplay(mon.id.clone());
    }

    DropTarget::None
}

/// Apply `target` to a cloned pre-drag `LayoutTree` to compute the exact resulting drop preview
/// rectangle for `dragged_slot` (or full usable rect on another empty monitor).
#[must_use]
pub fn preview_rect_for_target(
    dragged_slot: SlotId,
    pre_drag_tree: &LayoutTree,
    source_usable: Rect,
    source_spacing: Spacing,
    target: &DropTarget,
    monitors: &[DragMonitorView],
) -> Option<Rect> {
    match target {
        DropTarget::None => None,
        DropTarget::OtherDisplay(target_id) => monitors
            .iter()
            .find(|m| m.id == *target_id)
            .map(|m| m.usable),
        DropTarget::DisplayEdge(dir) => {
            let mut candidate = pre_drag_tree.clone();
            if !candidate.create_implicit_split(dragged_slot, *dir) {
                return None;
            }
            let canvas = source_spacing.canvas(source_usable);
            let placed = source_spacing.place(source_usable, candidate.placements(canvas));
            placed
                .into_iter()
                .find_map(|(s, rect)| (s == dragged_slot).then_some(rect))
        }
        DropTarget::LocalTile {
            target: target_slot,
            direction,
        } => {
            let mut candidate = pre_drag_tree.clone();
            let changed = match direction {
                Some(dir) => candidate.move_relative(dragged_slot, *target_slot, *dir),
                None => candidate.swap(dragged_slot, *target_slot),
            };
            if !changed {
                return None;
            }
            let canvas = source_spacing.canvas(source_usable);
            let placed = source_spacing.place(source_usable, candidate.placements(canvas));
            placed
                .into_iter()
                .find_map(|(s, rect)| (s == dragged_slot).then_some(rect))
        }
    }
}

/// Outer 25% of each tile edge nests in that direction; inner 50% center swaps.
#[must_use]
pub fn drop_direction(point: (i32, i32), frame: Rect) -> Option<Direction> {
    let distances = [
        (point.0 - frame.x, Direction::Left, frame.width),
        (frame.right() - point.0, Direction::Right, frame.width),
        (point.1 - frame.y, Direction::Up, frame.height),
        (frame.bottom() - point.1, Direction::Down, frame.height),
    ];
    distances
        .into_iter()
        .filter(|(distance, _, extent)| *distance <= *extent / 4)
        .min_by_key(|(distance, _, _)| *distance)
        .map(|(_, direction, _)| direction)
}

fn display_edge_bands(output: Rect, usable: Rect, band_px: i32) -> (Rect, Rect) {
    let inset = band_px.min(usable.width / 6).max(0);
    let left_end = (usable.x + inset).clamp(output.x, output.right());
    let right_start = (usable.right() - inset).clamp(output.x, output.right());
    let left = Rect::new(output.x, output.y, left_end - output.x, output.height);
    let right = Rect::new(
        right_start,
        output.y,
        output.right() - right_start,
        output.height,
    );
    (left, right)
}

fn display_edge_drop(
    point: (i32, i32),
    output: Rect,
    usable: Rect,
    band_px: i32,
    bounds: PointerBounds,
) -> Option<Direction> {
    if !output.contains(point.0, point.1) {
        return None;
    }
    let (left, right) = display_edge_bands(output, usable, band_px);
    for (side, dir) in [(left, Direction::Left), (right, Direction::Right)] {
        if side.contains(point.0, point.1) {
            return (!bounds.entirely_inside(side)).then_some(dir);
        }
    }
    None
}

fn display_row_drop(
    point: (i32, i32),
    output: Rect,
    usable: Rect,
    screen: Rect,
    band_px: i32,
    bounds: PointerBounds,
) -> Option<Direction> {
    let (left, right) = display_edge_bands(output, usable, band_px);
    if left.contains(point.0, point.1) || right.contains(point.0, point.1) {
        return None;
    }
    let inset = band_px.min(usable.height / 6).max(0);
    let top_end = (usable.y + inset).clamp(output.y, output.bottom());
    let bottom_start = (usable.bottom() - inset).clamp(output.y, output.bottom());
    let top_start = screen.y.min(output.y);
    let bottom_end = screen.bottom().max(output.bottom());
    let x = screen.x.min(output.x);
    let w = screen.right().max(output.right()) - x;
    let top = Rect::new(x, top_start, w, top_end - top_start);
    let bottom = Rect::new(x, bottom_start, w, bottom_end - bottom_start);

    for (band, dir) in [(top, Direction::Up), (bottom, Direction::Down)] {
        if band.contains(point.0, point.1) {
            return (!bounds.entirely_inside(band)).then_some(dir);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Axis;

    #[test]
    fn tile_center_swaps_and_outer_quarter_nests() {
        let frame = Rect::new(1000, 0, 1000, 1000);
        assert_eq!(drop_direction((1500, 500), frame), None);
        assert_eq!(drop_direction((1100, 500), frame), Some(Direction::Left));
        assert_eq!(drop_direction((1900, 500), frame), Some(Direction::Right));
        assert_eq!(drop_direction((1500, 100), frame), Some(Direction::Up));
        assert_eq!(drop_direction((1500, 900), frame), Some(Direction::Down));
    }

    #[test]
    fn display_edge_band_requires_arming_outside_band() {
        let output = Rect::new(0, 32, 3840, 2128);
        let mon = DragMonitorView {
            id: "primary".into(),
            bounds: Rect::new(0, 0, 3840, 2160),
            work_area: output,
            usable: output,
            scale: 1.5,
        };
        let tree = LayoutTree::flat(Axis::Horizontal, [SlotId(1), SlotId(2)]);
        let tiles = vec![
            DragTileView {
                monitor_id: "primary".into(),
                slot: SlotId(1),
                frame: Rect::new(0, 32, 1920, 2128),
            },
            DragTileView {
                monitor_id: "primary".into(),
                slot: SlotId(2),
                frame: Rect::new(1920, 32, 1920, 2128),
            },
        ];

        // Starting inside right edge band without leaving -> NOT armed yet.
        let unarmed = PointerBounds::new(3820, 500);
        assert_ne!(
            resolve_drop_target(
                SlotId(1),
                "primary",
                (3820, 500),
                unarmed,
                std::slice::from_ref(&mon),
                &tiles
            ),
            DropTarget::DisplayEdge(Direction::Right)
        );

        // Moving from left half into right edge band -> ARMED -> DisplayEdge(Right)!
        let mut armed = PointerBounds::new(500, 500);
        armed.extend(3820, 500);
        let drop = resolve_drop_target(
            SlotId(1),
            "primary",
            (3820, 500),
            armed,
            std::slice::from_ref(&mon),
            &tiles,
        );
        assert_eq!(drop, DropTarget::DisplayEdge(Direction::Right));

        let preview =
            preview_rect_for_target(SlotId(1), &tree, output, Spacing::NONE, &drop, &[mon])
                .expect("preview rect");
        assert_eq!(preview, Rect::new(1920, 32, 1920, 2128));
    }
}
