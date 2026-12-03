//! Platform-agnostic tiling layout core for SpaceWin.
//!
//! Geometry, spacing, and layout-tree modules are vendored and adapted from
//! `anomalyco/spaceman` (https://github.com/anomalyco/spaceman),
//! Copyright (c) 2026 Kit Langton, licensed under the MIT License.

#[allow(dead_code)]
pub mod drag;
#[allow(dead_code)]
pub mod geometry;
#[allow(dead_code)]
pub mod layout_tree;
#[allow(dead_code)]
pub mod navigation;
#[allow(dead_code)]
pub mod spacing;
#[allow(dead_code)]
pub mod window_overlay;
#[allow(dead_code)]
pub mod workspaces;

pub use geometry::{Axis, Direction, LayoutMode, Rect, ResizeDirection, SlotId};
pub use layout_tree::{LayoutTree, MIN_TILE_EXTENT, Minimums};
pub use spacing::Spacing;
