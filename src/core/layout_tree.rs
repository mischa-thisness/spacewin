//! Nested Dwindle / Columns binary-and-n-ary split tree.
//!
//! Vendored and adapted from `anomalyco/spaceman` (`src/layout_tree.rs`, MIT License,
//! © 2026 Kit Langton).

mod fitting;
mod retain;
mod sizing;

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use super::{Axis, Direction, LayoutMode, Rect, SlotId};
use retain::{collapse, extract, retain_root};
pub use sizing::Minimums;

/// The smallest cell a split gives a tile, before the inner gap.
pub const MIN_TILE_EXTENT: i32 = 50;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LayoutTree {
    root: Node,
}

impl Default for LayoutTree {
    fn default() -> Self {
        Self::flat(Axis::Horizontal, [])
    }
}

const fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
enum Node {
    Leaf(SlotId),
    Split {
        axis: Axis,
        #[serde(default, skip_serializing_if = "is_false")]
        auto_axis: bool,
        children: Vec<Child>,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Child {
    weight: u32,
    node: Node,
}

impl LayoutTree {
    #[must_use]
    pub fn flat(axis: Axis, slots: impl IntoIterator<Item = SlotId>) -> Self {
        Self {
            root: Node::Split {
                axis,
                auto_axis: false,
                children: slots
                    .into_iter()
                    .map(|slot| Child {
                        weight: 1,
                        node: Node::Leaf(slot),
                    })
                    .collect(),
            },
        }
    }

    #[must_use]
    pub const fn root_axis(&self) -> Axis {
        match &self.root {
            Node::Split { axis, .. } => *axis,
            Node::Leaf(_) => Axis::Horizontal,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots().is_empty()
    }

    pub fn sync_near(
        &mut self,
        fallback_axis: Axis,
        slots: &[SlotId],
        anchor: Option<SlotId>,
        mode: LayoutMode,
        output: Rect,
    ) -> bool {
        self.sync_shown(fallback_axis, slots, anchor, mode, output, None)
    }

    /// Synchronize the tree with `slots`, dropping leaves that closed/floated (and in
    /// Dwindle, auto-reorienting surviving auto-chosen splits to their new longer side),
    /// then inserting new slots via Dwindle (splitting `anchor` along its longer side)
    /// or Columns (joining `anchor`'s split as a sibling).
    pub fn sync_shown(
        &mut self,
        fallback_axis: Axis,
        slots: &[SlotId],
        mut anchor: Option<SlotId>,
        mode: LayoutMode,
        output: Rect,
        mut shown: Option<&Self>,
    ) -> bool {
        let retained = slots.iter().copied().collect::<HashSet<_>>();
        let current = self.slots();
        let existing = current.iter().copied().collect::<HashSet<_>>();
        let duplicated = existing.len() != current.len();
        if !duplicated && existing == retained && existing.len() == slots.len() {
            return false;
        }
        if duplicated {
            self.dedupe_leaves();
        }
        if !existing.is_subset(&retained) {
            shown = None;
        }
        let reorient = mode == LayoutMode::Dwindle && output.width > 0 && output.height > 0;
        let root = std::mem::replace(
            &mut self.root,
            Node::Split {
                axis: fallback_axis,
                auto_axis: false,
                children: Vec::new(),
            },
        );
        self.root = retain_root(root, &retained, fallback_axis, output, reorient);
        self.unwrap_single_split_root();
        for &slot in slots.iter().filter(|slot| !existing.contains(slot)) {
            match mode {
                LayoutMode::Dwindle => {
                    anchor = Some(self.insert_dwindle(slot, anchor, output, shown));
                    shown = None;
                }
                LayoutMode::Columns => {
                    if let Some(previous) = anchor
                        && insert_sibling(&mut self.root, previous, slot)
                    {
                        anchor = Some(slot);
                    } else {
                        self.append(fallback_axis, slot, 1);
                    }
                }
            }
        }
        true
    }

    #[must_use]
    pub fn slots(&self) -> Vec<SlotId> {
        let mut slots = Vec::new();
        collect_slots(&self.root, &mut slots);
        slots
    }

    #[must_use]
    pub fn contains(&self, slot: SlotId) -> bool {
        self.root.contains(slot)
    }

    pub fn validate(&self, slots: &[SlotId]) -> Result<(), String> {
        let expected: HashSet<_> = slots.iter().copied().collect();
        if expected.len() != slots.len() {
            return Err("layout slots contain duplicate IDs".into());
        }
        let mut leaves = HashSet::new();
        validate_node(&self.root, true, &mut leaves)?;
        if leaves != expected {
            return Err("layout leaves do not exactly match monitor slots".into());
        }
        Ok(())
    }

    #[must_use]
    pub fn placements(&self, output: Rect) -> Vec<(SlotId, Rect)> {
        let mut placements = Vec::new();
        place(&self.root, output, &mut placements);
        placements
    }

    /// Describe the live split tree, child ratios, and resolved leaf metadata as JSON.
    #[must_use]
    pub fn describe_json(
        &self,
        output: Rect,
        resolve_slot: &dyn Fn(SlotId) -> serde_json::Value,
    ) -> serde_json::Value {
        describe_node_json(&self.root, output, resolve_slot)
    }

    pub fn swap(&mut self, first: SlotId, second: SlotId) -> bool {
        if first == second || !self.root.contains(first) || !self.root.contains(second) {
            return false;
        }
        swap_slots(&mut self.root, first, second);
        true
    }

    /// Rotate every leaf tile one position forward in tree order (useful on 3–4 tile 4K layouts).
    pub fn rotate_slots(&mut self) -> bool {
        let slots = self.slots();
        if slots.len() < 2 {
            return false;
        }
        let mut map = HashMap::with_capacity(slots.len());
        for i in 0..slots.len() {
            map.insert(slots[i], slots[(i + 1) % slots.len()]);
        }
        self.remap_slots(&map);
        true
    }

    /// Remap leaf slot IDs in place (used for rotation and session restoration).
    pub fn remap_slots(&mut self, map: &HashMap<SlotId, SlotId>) {
        remap_node(&mut self.root, map);
    }

    /// Rebuild a tree loaded from `session.json` for the live session. `map` sends each
    /// saved slot ID whose window is still alive to its newly assigned live ID. Leaves of
    /// saved windows that did not survive are pruned *before* renaming, so a stale saved
    /// ID can never collide with a freshly assigned live one.
    ///
    /// The file is untrusted input: a tree with zero weights, repeated leaves or empty
    /// nested splits, or one whose surviving leaves do not exactly match `map`, is rejected
    /// so the caller can start that monitor fresh instead of panicking in later sizing code.
    pub fn restore(self, map: &HashMap<SlotId, SlotId>) -> Result<Self, String> {
        validate_node(&self.root, true, &mut HashSet::new())?;
        let fallback_axis = self.root_axis();
        let matched = map.keys().copied().collect::<HashSet<_>>();
        let unused_frame = Rect::new(0, 0, 0, 0);
        let mut tree = Self {
            root: retain_root(self.root, &matched, fallback_axis, unused_frame, false),
        };
        tree.unwrap_single_split_root();
        tree.remap_slots(map);
        tree.validate(&map.values().copied().collect::<Vec<_>>())?;
        Ok(tree)
    }

    /// Drop every repeated leaf after its first occurrence, collapsing splits left empty
    /// or with a single child. A healthy tree never repeats a slot; this repairs one that does.
    fn dedupe_leaves(&mut self) {
        let mut seen = HashSet::new();
        if let Node::Split { children, .. } = &mut self.root {
            *children = dedupe_children(std::mem::take(children), &mut seen);
        }
        self.unwrap_single_split_root();
    }

    pub fn create_implicit_split(&mut self, slot: SlotId, direction: Direction) -> bool {
        let Some((remaining, moved)) = self.take_slot(slot) else {
            return false;
        };
        self.root = split_pair(direction, moved, remaining);
        true
    }

    pub fn move_relative(
        &mut self,
        moved: SlotId,
        target: SlotId,
        direction: Direction,
    ) -> bool {
        if moved == target || !self.root.contains(target) {
            return false;
        }
        let Some((mut remaining, extracted)) = self.take_slot(moved) else {
            return false;
        };
        if !insert_relative(&mut remaining, target, extracted, direction) {
            return false;
        }
        self.root = remaining;
        true
    }

    pub fn toggle_root_axis(&mut self) {
        if let Node::Split {
            axis, auto_axis, ..
        } = &mut self.root
        {
            *axis = match *axis {
                Axis::Horizontal => Axis::Vertical,
                Axis::Vertical => Axis::Horizontal,
            };
            *auto_axis = false;
        }
    }

    fn take_slot(&self, slot: SlotId) -> Option<(Node, Node)> {
        match extract(self.root.clone(), slot) {
            (Some(remaining), Some(moved)) => Some((remaining, moved)),
            _ => None,
        }
    }

    fn insert_dwindle(
        &mut self,
        slot: SlotId,
        anchor: Option<SlotId>,
        output: Rect,
        shown: Option<&Self>,
    ) -> SlotId {
        let target = anchor
            .filter(|&id| self.root.contains(id))
            .or_else(|| self.slots().last().copied());
        let Some(target) = target else {
            self.root = Node::Split {
                axis: longer_axis(output),
                auto_axis: true,
                children: vec![Child {
                    weight: 1,
                    node: Node::Leaf(slot),
                }],
            };
            return slot;
        };
        if join_lone_manual_split(&mut self.root, target, slot) {
            return slot;
        }
        let frame = shown
            .and_then(|shown| tile_frame(&shown.root, target, output))
            .or_else(|| tile_frame(&self.root, target, output))
            .unwrap_or(output);
        let axis = longer_axis(frame);
        split_leaf(&mut self.root, target, slot, axis);
        self.unwrap_single_split_root();
        slot
    }

    fn unwrap_single_split_root(&mut self) {
        while let Node::Split { children, .. } = &mut self.root
            && children.len() == 1
            && matches!(children[0].node, Node::Split { .. })
        {
            self.root = children.remove(0).node;
        }
    }

    fn append(&mut self, axis: Axis, slot: SlotId, weight: u32) {
        match &mut self.root {
            Node::Split { children, .. } => {
                let weight = if children.is_empty() {
                    weight.max(1)
                } else {
                    average_weight(children)
                };
                children.push(Child {
                    weight,
                    node: Node::Leaf(slot),
                });
            }
            root => {
                let previous = std::mem::replace(root, Node::Leaf(slot));
                *root = Node::Split {
                    axis,
                    auto_axis: false,
                    children: vec![
                        Child {
                            weight: 1,
                            node: previous,
                        },
                        Child {
                            weight,
                            node: Node::Leaf(slot),
                        },
                    ],
                };
            }
        }
    }
}

const fn longer_axis(rect: Rect) -> Axis {
    if rect.height > rect.width {
        Axis::Vertical
    } else {
        Axis::Horizontal
    }
}

fn tile_frame(node: &Node, target: SlotId, frame: Rect) -> Option<Rect> {
    match node {
        Node::Leaf(slot) => (*slot == target).then_some(frame),
        Node::Split { axis, children, .. } => {
            for (child, child_frame) in children
                .iter()
                .zip(partition_children(frame, *axis, children))
            {
                if let Some(found) = tile_frame(&child.node, target, child_frame) {
                    return Some(found);
                }
            }
            None
        }
    }
}

fn split_leaf(node: &mut Node, target: SlotId, inserted: SlotId, axis: Axis) -> bool {
    match node {
        Node::Leaf(existing) if *existing == target => {
            *node = Node::Split {
                axis,
                auto_axis: true,
                children: vec![
                    Child {
                        weight: 1,
                        node: Node::Leaf(target),
                    },
                    Child {
                        weight: 1,
                        node: Node::Leaf(inserted),
                    },
                ],
            };
            true
        }
        Node::Leaf(_) => false,
        Node::Split { children, .. } => children
            .iter_mut()
            .any(|child| split_leaf(&mut child.node, target, inserted, axis)),
    }
}

fn join_lone_manual_split(node: &mut Node, target: SlotId, inserted: SlotId) -> bool {
    let Node::Split {
        auto_axis,
        children,
        ..
    } = node
    else {
        return false;
    };
    if !*auto_axis && children.len() == 1 && children[0].node == Node::Leaf(target) {
        children.push(Child {
            weight: children[0].weight,
            node: Node::Leaf(inserted),
        });
        return true;
    }
    children
        .iter_mut()
        .any(|child| join_lone_manual_split(&mut child.node, target, inserted))
}

fn insert_sibling(node: &mut Node, anchor: SlotId, slot: SlotId) -> bool {
    let Node::Split { children, .. } = node else {
        return false;
    };
    if let Some(i) = children.iter().position(|c| c.node == Node::Leaf(anchor)) {
        children.insert(
            i + 1,
            Child {
                weight: average_weight(children),
                node: Node::Leaf(slot),
            },
        );
        return true;
    }
    children
        .iter_mut()
        .any(|child| insert_sibling(&mut child.node, anchor, slot))
}

fn describe_node_json(
    node: &Node,
    frame: Rect,
    resolve_slot: &dyn Fn(SlotId) -> serde_json::Value,
) -> serde_json::Value {
    match node {
        Node::Leaf(slot) => serde_json::json!({
            "kind": "leaf",
            "slot_id": slot.0,
            "rect": frame,
            "window": resolve_slot(*slot),
        }),
        Node::Split {
            axis,
            auto_axis,
            children,
        } => {
            let frames = partition_children(frame, *axis, children);
            let total_weight: u64 = children.iter().map(|c| u64::from(c.weight)).sum();
            let child_json: Vec<serde_json::Value> = children
                .iter()
                .zip(frames)
                .map(|(child, child_frame)| {
                    let ratio = if total_weight > 0 {
                        ((f64::from(child.weight) / total_weight as f64) * 10_000.0).round()
                            / 10_000.0
                    } else {
                        0.0
                    };
                    serde_json::json!({
                        "weight": child.weight,
                        "ratio": ratio,
                        "node": describe_node_json(&child.node, child_frame, resolve_slot),
                    })
                })
                .collect();
            serde_json::json!({
                "kind": "split",
                "axis": axis,
                "auto_axis": *auto_axis,
                "rect": frame,
                "total_weight": total_weight,
                "children": child_json,
            })
        }
    }
}

fn validate_node(node: &Node, root: bool, leaves: &mut HashSet<SlotId>) -> Result<(), String> {
    match node {
        Node::Leaf(slot) => {
            if !leaves.insert(*slot) {
                return Err(format!("layout contains duplicate leaf {}", slot.0));
            }
        }
        Node::Split { children, .. } => {
            if !root && children.is_empty() {
                return Err("layout contains an empty nested split".into());
            }
            for child in children {
                if child.weight == 0 {
                    return Err("layout contains a zero-weight child".into());
                }
                validate_node(&child.node, false, leaves)?;
            }
        }
    }
    Ok(())
}

const fn direction_axis(direction: Direction) -> Axis {
    match direction {
        Direction::Left | Direction::Right => Axis::Horizontal,
        Direction::Down | Direction::Up => Axis::Vertical,
    }
}

fn split_pair(direction: Direction, moved: Node, anchor: Node) -> Node {
    let moved = Child {
        weight: 1,
        node: moved,
    };
    let anchor = Child {
        weight: 1,
        node: anchor,
    };
    Node::Split {
        axis: direction_axis(direction),
        auto_axis: false,
        children: if matches!(direction, Direction::Left | Direction::Up) {
            vec![moved, anchor]
        } else {
            vec![anchor, moved]
        },
    }
}

fn insert_relative(node: &mut Node, target: SlotId, moved: Node, direction: Direction) -> bool {
    let axis = direction_axis(direction);
    let before = matches!(direction, Direction::Left | Direction::Up);
    match node {
        Node::Leaf(existing) if *existing == target => {
            let target = std::mem::replace(node, Node::Leaf(target));
            *node = split_pair(direction, moved, target);
            true
        }
        Node::Leaf(_) => false,
        Node::Split {
            axis: parent_axis,
            auto_axis,
            children,
        } => {
            let Some(index) = children
                .iter()
                .position(|child| child.node.contains(target))
            else {
                return false;
            };
            if *parent_axis == axis
                && matches!(children[index].node, Node::Leaf(existing) if existing == target)
            {
                let weight = average_weight(children);
                children.insert(
                    index + usize::from(!before),
                    Child {
                        weight,
                        node: moved,
                    },
                );
                *auto_axis = false;
                true
            } else {
                insert_relative(&mut children[index].node, target, moved, direction)
            }
        }
    }
}

fn average_weight(children: &[Child]) -> u32 {
    let total = children
        .iter()
        .map(|child| u64::from(child.weight))
        .sum::<u64>();
    u32::try_from(total / children.len().max(1) as u64)
        .unwrap_or(u32::MAX)
        .max(1)
}

fn collect_slots(node: &Node, slots: &mut Vec<SlotId>) {
    match node {
        Node::Leaf(slot) => slots.push(*slot),
        Node::Split { children, .. } => {
            for child in children {
                collect_slots(&child.node, slots);
            }
        }
    }
}

fn place(node: &Node, frame: Rect, placements: &mut Vec<(SlotId, Rect)>) {
    match node {
        Node::Leaf(slot) => placements.push((*slot, frame)),
        Node::Split { axis, children, .. } => {
            for (child, child_frame) in children
                .iter()
                .zip(partition_children(frame, *axis, children))
            {
                place(&child.node, child_frame, placements);
            }
        }
    }
}

fn partition_children(frame: Rect, axis: Axis, children: &[Child]) -> Vec<Rect> {
    let total = children
        .iter()
        .map(|child| u64::from(child.weight))
        .sum::<u64>();
    if total == 0 {
        return Vec::new();
    }
    let length = extent(frame, axis);
    let mut cursor = 0;
    let mut cumulative = 0_u64;
    children
        .iter()
        .enumerate()
        .map(|(index, child)| {
            cumulative += u64::from(child.weight);
            let end = if index + 1 == children.len() {
                length
            } else {
                (i64::from(length) * cumulative as i64 / total as i64) as i32
            };
            let result = match axis {
                Axis::Horizontal => Rect {
                    x: frame.x + cursor,
                    width: end - cursor,
                    ..frame
                },
                Axis::Vertical => Rect {
                    y: frame.y + cursor,
                    height: end - cursor,
                    ..frame
                },
            };
            cursor = end;
            result
        })
        .collect()
}

const fn extent(frame: Rect, axis: Axis) -> i32 {
    match axis {
        Axis::Horizontal => frame.width,
        Axis::Vertical => frame.height,
    }
}

const fn leading(frame: Rect, axis: Axis) -> i32 {
    match axis {
        Axis::Horizontal => frame.x,
        Axis::Vertical => frame.y,
    }
}

const fn trailing(frame: Rect, axis: Axis) -> i32 {
    leading(frame, axis) + extent(frame, axis)
}

impl Node {
    fn contains(&self, slot: SlotId) -> bool {
        match self {
            Self::Leaf(existing) => *existing == slot,
            Self::Split { children, .. } => children.iter().any(|child| child.node.contains(slot)),
        }
    }
}

fn swap_slots(node: &mut Node, first: SlotId, second: SlotId) {
    match node {
        Node::Leaf(slot) if *slot == first => *slot = second,
        Node::Leaf(slot) if *slot == second => *slot = first,
        Node::Leaf(_) => {}
        Node::Split { children, .. } => {
            for child in children {
                swap_slots(&mut child.node, first, second);
            }
        }
    }
}

fn dedupe_children(children: Vec<Child>, seen: &mut HashSet<SlotId>) -> Vec<Child> {
    children
        .into_iter()
        .filter_map(|child| {
            dedupe_node(child.node, seen).map(|node| Child {
                weight: child.weight,
                node,
            })
        })
        .collect()
}

fn dedupe_node(node: Node, seen: &mut HashSet<SlotId>) -> Option<Node> {
    match node {
        Node::Leaf(slot) => seen.insert(slot).then_some(Node::Leaf(slot)),
        Node::Split {
            axis,
            auto_axis,
            children,
        } => collapse(axis, auto_axis, dedupe_children(children, seen)),
    }
}

fn remap_node(node: &mut Node, map: &HashMap<SlotId, SlotId>) {
    match node {
        Node::Leaf(slot) => {
            if let Some(&next) = map.get(slot) {
                *slot = next;
            }
        }
        Node::Split { children, .. } => {
            for child in children {
                remap_node(&mut child.node, map);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::core::ResizeDirection;

    #[test]
    fn dwindle_splits_one_through_four_windows_on_4k_landscape() {
        let output = Rect::new(0, 32, 3840, 2128);
        let mut tree = LayoutTree::default();
        let s1 = SlotId(1);
        let s2 = SlotId(2);
        let s3 = SlotId(3);
        let s4 = SlotId(4);

        tree.sync_near(Axis::Horizontal, &[s1], None, LayoutMode::Dwindle, output);
        assert_eq!(tree.placements(output), vec![(s1, output)]);

        tree.sync_near(Axis::Horizontal, &[s1, s2], Some(s1), LayoutMode::Dwindle, output);
        let p2 = tree.placements(output);
        assert_eq!(p2[0], (s1, Rect::new(0, 32, 1920, 2128)));
        assert_eq!(p2[1], (s2, Rect::new(1920, 32, 1920, 2128)));

        // s2 is 1920 x 2128 (taller than wide), so Dwindle splits s2 vertically!
        tree.sync_near(Axis::Horizontal, &[s1, s2, s3], Some(s2), LayoutMode::Dwindle, output);
        let p3 = tree.placements(output);
        assert_eq!(p3[0], (s1, Rect::new(0, 32, 1920, 2128)));
        assert_eq!(p3[1], (s2, Rect::new(1920, 32, 1920, 1064)));
        assert_eq!(p3[2], (s3, Rect::new(1920, 1096, 1920, 1064)));

        // s3 is 1920 x 1064 (wider than tall), so Dwindle splits s3 horizontally!
        tree.sync_near(Axis::Horizontal, &[s1, s2, s3, s4], Some(s3), LayoutMode::Dwindle, output);
        let p4 = tree.placements(output);
        assert_eq!(p4[2], (s3, Rect::new(1920, 1096, 960, 1064)));
        assert_eq!(p4[3], (s4, Rect::new(2880, 1096, 960, 1064)));

        // Closing s1 expands s2/(s3|s4) to full 3840x2128 and re-orients auto split to horizontal!
        tree.sync_near(Axis::Horizontal, &[s2, s3, s4], Some(s2), LayoutMode::Dwindle, output);
        let after_close = tree.placements(output);
        assert_eq!(after_close[0], (s2, Rect::new(0, 32, 1920, 2128)));
    }

    #[test]
    fn fitted_redistributes_and_temporarily_stacks_when_minimums_overflow() {
        let output = Rect::new(0, 0, 1600, 1000);
        let s1 = SlotId(1);
        let s2 = SlotId(2);
        let s3 = SlotId(3);
        let tree = LayoutTree::flat(Axis::Horizontal, [s1, s2, s3]);

        // Case 1: s2 refuses width < 800, s1 & s3 can give up space proportionally
        let mut mins = HashMap::from([(s2, (800, 300))]);
        let fitted = tree.fitted(output, &mins).expect("should redistribute");
        let p = fitted.placements(output);
        assert_eq!(p[1].1.width, 800);
        assert!((p[0].1.width - 400).abs() <= 1);
        assert!((p[2].1.width - 400).abs() <= 1);
        assert_eq!(p[0].1.width + p[1].1.width + p[2].1.width, 1600);
        assert!(!fitted.regroups(&tree));

        // Case 2: All three require 700px wide (2100 > 1600) -> temporarily stacks s2 & s3 vertically!
        mins.insert(s1, (700, 300));
        mins.insert(s2, (700, 300));
        mins.insert(s3, (700, 300));
        let stacked = tree.fitted(output, &mins).expect("should temporarily stack");
        assert!(stacked.regroups(&tree));
        let ps = stacked.placements(output);
        assert!(ps[0].1.width >= 700);
        assert!(ps[1].1.width >= 700);
        assert!(ps[2].1.width >= 700);
    }

    #[test]
    fn corner_drag_and_keyboard_resize_update_seams() {
        let output = Rect::new(0, 0, 2000, 1000);
        let s1 = SlotId(1);
        let s2 = SlotId(2);
        let mut tree = LayoutTree::flat(Axis::Horizontal, [s1, s2]);
        assert!(tree.resize_by_within(s1, ResizeDirection::Grow, 100, output, Minimums::FLOOR));
        let p = tree.placements(output);
        assert_eq!(p[0].1.width, 1100);
        assert_eq!(p[1].1.width, 900);

        // Dragging s1's right edge back to 800
        assert!(tree.resize_within(s1, Rect::new(0, 0, 800, 1000), output, Minimums::FLOOR));
        let p2 = tree.placements(output);
        assert_eq!(p2[0].1.width, 800);
        assert_eq!(p2[1].1.width, 1200);
    }

    #[test]
    fn shrinking_right_tile_expands_left_tile_and_persists_across_sync() {
        let output = Rect::new(0, 32, 3840, 2128);
        let antigravity = SlotId(1);
        let chrome = SlotId(2);
        let mut tree = LayoutTree::default();
        tree.sync_near(
            Axis::Horizontal,
            &[antigravity, chrome],
            Some(antigravity),
            LayoutMode::Dwindle,
            output,
        );
        // Drag Chrome's left edge rightwards so Chrome becomes 900px narrow (x=2940..3840)
        assert!(tree.resize_within(
            chrome,
            Rect::new(2940, 32, 900, 2128),
            output,
            Minimums::FLOOR
        ));
        let p = tree.placements(output);
        assert_eq!(p[0], (antigravity, Rect::new(0, 32, 2940, 2128)));
        assert_eq!(p[1], (chrome, Rect::new(2940, 32, 900, 2128)));

        // Reconciling the same slots must preserve the custom weights (never snap back to 50/50)
        assert!(!tree.sync_near(
            Axis::Horizontal,
            &[antigravity, chrome],
            Some(chrome),
            LayoutMode::Dwindle,
            output,
        ));
        let p_after = tree.placements(output);
        assert_eq!(p_after[0], (antigravity, Rect::new(0, 32, 2940, 2128)));
        assert_eq!(p_after[1], (chrome, Rect::new(2940, 32, 900, 2128)));
    }

    #[test]
    fn describe_json_and_resize_ratio_and_equalize_work() {
        let output = Rect::new(0, 0, 2000, 1000);
        let (s1, s2) = (SlotId(1), SlotId(2));
        let mut tree = LayoutTree::default();
        tree.sync_near(
            Axis::Horizontal,
            &[s1, s2],
            Some(s1),
            LayoutMode::Dwindle,
            output,
        );
        assert!(tree.resize_ratio_within(s1, 0.70, None, output, Minimums::FLOOR));
        let p = tree.placements(output);
        assert_eq!(p[0].1.width, 1400);
        assert_eq!(p[1].1.width, 600);

        let desc = tree.describe_json(output, &|slot| serde_json::json!({ "id": slot.0 }));
        assert_eq!(desc["kind"], "split");
        assert_eq!(desc["children"].as_array().unwrap().len(), 2);
        assert!((desc["children"][0]["ratio"].as_f64().unwrap() - 0.70).abs() < 0.01);

        assert!(tree.equalize_all());
        let p_eq = tree.placements(output);
        assert_eq!(p_eq[0].1.width, 1000);
        assert_eq!(p_eq[1].1.width, 1000);
    }

    #[test]
    fn restore_prunes_stale_saved_leaves_before_remapping() {
        let output = Rect::new(0, 0, 3000, 1000);
        // Saved leaves {1: closed window, 2: B, 3: C}; B and C get fresh live IDs 1 and 2.
        let saved = LayoutTree::flat(Axis::Horizontal, [SlotId(1), SlotId(2), SlotId(3)]);
        let map = HashMap::from([(SlotId(2), SlotId(1)), (SlotId(3), SlotId(2))]);

        let tree = saved.restore(&map).expect("valid saved tree");
        assert_eq!(tree.slots(), vec![SlotId(1), SlotId(2)]);
        assert!(tree.validate(&[SlotId(1), SlotId(2)]).is_ok());
        let placements = tree.placements(output);
        assert_eq!(placements.len(), 2);
        assert_eq!(placements[0], (SlotId(1), Rect::new(0, 0, 1500, 1000)));
        assert_eq!(placements[1], (SlotId(2), Rect::new(1500, 0, 1500, 1000)));
    }

    #[test]
    fn restore_collapses_splits_emptied_by_pruning() {
        let output = Rect::new(0, 0, 2000, 1000);
        let mut saved = LayoutTree::default();
        saved.sync_near(
            Axis::Horizontal,
            &[SlotId(1), SlotId(2), SlotId(3)],
            None,
            LayoutMode::Dwindle,
            output,
        );
        let map = HashMap::from([(SlotId(3), SlotId(1))]);

        let tree = saved.restore(&map).expect("valid saved tree");
        assert_eq!(tree.slots(), vec![SlotId(1)]);
        assert!(tree.validate(&[SlotId(1)]).is_ok());
        assert_eq!(tree.placements(output), vec![(SlotId(1), output)]);
    }

    #[test]
    fn sync_prunes_duplicate_leaves_even_when_the_slot_set_is_unchanged() {
        let output = Rect::new(0, 0, 3000, 1000);
        let mut tree = LayoutTree::flat(Axis::Horizontal, [SlotId(1), SlotId(1), SlotId(2)]);
        assert!(tree.validate(&[SlotId(1), SlotId(2)]).is_err());

        assert!(tree.sync_near(
            Axis::Horizontal,
            &[SlotId(1), SlotId(2)],
            None,
            LayoutMode::Columns,
            output,
        ));
        assert_eq!(tree.slots(), vec![SlotId(1), SlotId(2)]);
        assert!(tree.validate(&[SlotId(1), SlotId(2)]).is_ok());
        assert_eq!(tree.placements(output).len(), 2);
    }

    /// Round-trip a tree through JSON, letting the test corrupt it the way a hand-edited,
    /// truncated or crafted `session.json` could.
    fn tampered(tree: &LayoutTree, edit: impl FnOnce(&mut serde_json::Value)) -> LayoutTree {
        let mut json = serde_json::to_value(tree).unwrap();
        edit(&mut json);
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn restore_rejects_zero_weight_children() {
        let saved = LayoutTree::flat(Axis::Horizontal, [SlotId(1), SlotId(2)]);
        let saved = tampered(&saved, |json| {
            json["root"]["Split"]["children"][0]["weight"] = 0.into();
            json["root"]["Split"]["children"][1]["weight"] = 0.into();
        });
        let map = HashMap::from([(SlotId(1), SlotId(1)), (SlotId(2), SlotId(2))]);
        assert!(saved.restore(&map).is_err());
    }

    #[test]
    fn restore_rejects_duplicate_saved_leaves() {
        let saved = LayoutTree::flat(Axis::Horizontal, [SlotId(1), SlotId(2), SlotId(2)]);
        let map = HashMap::from([(SlotId(1), SlotId(1)), (SlotId(2), SlotId(2))]);
        assert!(saved.restore(&map).is_err());
    }

    #[test]
    fn restore_rejects_empty_nested_splits() {
        let saved = LayoutTree::flat(Axis::Horizontal, [SlotId(1), SlotId(2)]);
        let saved = tampered(&saved, |json| {
            json["root"]["Split"]["children"][1]["node"] =
                serde_json::json!({ "Split": { "axis": "vertical", "children": [] } });
        });
        let map = HashMap::from([(SlotId(1), SlotId(1))]);
        assert!(saved.restore(&map).is_err());
    }

    #[test]
    fn restore_rejects_matched_slots_missing_from_the_tree() {
        let saved = LayoutTree::flat(Axis::Horizontal, [SlotId(1)]);
        let map = HashMap::from([(SlotId(1), SlotId(1)), (SlotId(9), SlotId(2))]);
        assert!(saved.restore(&map).is_err());
    }
}
