//! Space around and between tiles: gaps and single-window centering.
//!
//! Adapted from `anomalyco/spaceman` (`src/spacing.rs`, MIT License, © 2026 Kit Langton).
//!
//! The *usable* rect is the monitor work area less its outer padding. The layout tree
//! partitions the *canvas* (usable grown by half the inner gap on every side), and every tile
//! is then inset by that same half gap on every side so neighbors sit exactly `inner` apart,
//! outer tiles meet `usable` cleanly, and equal weights yield equal window widths/heights.

use serde::{Deserialize, Serialize};

use super::Rect;

pub const INNER_MAX: i32 = 48;
pub const EDGE_MAX: i32 = 128;
pub const MIN_USABLE: (i32, i32) = (320, 240);
pub const MAX_WIDTH_LIMIT: i32 = 16_384;
pub const MIN_SINGLE: i32 = 320;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Spacing {
    pub inner: i32,
    pub top: i32,
    pub bottom: i32,
    pub left: i32,
    pub right: i32,
    pub single_window_max_width: i32,
    pub single_window_max_height: i32,
}

impl Spacing {
    pub const NONE: Self = Self {
        inner: 0,
        top: 0,
        bottom: 0,
        left: 0,
        right: 0,
        single_window_max_width: 0,
        single_window_max_height: 0,
    };

    /// Scale logical DIP spacing into physical pixels for a monitor's DPI scale factor
    /// (`dpi / 96.0`), so 8 DIP gaps look crisp and uniform across mixed-DPI monitors
    /// (e.g. 150% 4K desktop, 175% HiDPI laptop panel, and 100% virtual/streaming displays).
    #[must_use]
    pub fn scaled(self, scale: f32) -> Self {
        let s = if scale.is_finite() && scale > 0.25 {
            scale
        } else {
            1.0
        };
        let px = |v: i32| -> i32 {
            if v <= 0 {
                0
            } else {
                ((v as f32) * s).round() as i32
            }
        };
        Self {
            inner: px(self.inner),
            top: px(self.top),
            bottom: px(self.bottom),
            left: px(self.left),
            right: px(self.right),
            single_window_max_width: px(self.single_window_max_width),
            single_window_max_height: px(self.single_window_max_height),
        }
    }

    #[must_use]
    pub const fn with_edges(self, padding: i32) -> Self {
        Self {
            top: padding,
            bottom: padding,
            left: padding,
            right: padding,
            ..self
        }
    }

    #[must_use]
    pub fn usable(self, output: Rect) -> Rect {
        let (x, width) = inset_span(output.x, output.width, self.left, self.right, MIN_USABLE.0);
        let (y, height) = inset_span(output.y, output.height, self.top, self.bottom, MIN_USABLE.1);
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub fn canvas(self, usable: Rect) -> Rect {
        let (lead, trail) = self.halves();
        Rect {
            x: usable.x - lead,
            y: usable.y - lead,
            width: usable.width + lead + trail,
            height: usable.height + lead + trail,
        }
    }

    #[must_use]
    pub fn single(self, usable: Rect) -> Rect {
        let (x, width) = cap_span(usable.x, usable.width, self.single_window_max_width);
        let (y, height) = cap_span(usable.y, usable.height, self.single_window_max_height);
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[must_use]
    pub fn tile(self, cell: Rect) -> Rect {
        let (lead, trail) = self.halves();
        Rect {
            x: cell.x + lead,
            y: cell.y + lead,
            width: (cell.width - lead - trail).max(1),
            height: (cell.height - lead - trail).max(1),
        }
    }

    #[must_use]
    pub fn untile(self, frame: Rect) -> Rect {
        let (lead, trail) = self.halves();
        Rect {
            x: frame.x - lead,
            y: frame.y - lead,
            width: frame.width + lead + trail,
            height: frame.height + lead + trail,
        }
    }

    #[must_use]
    pub fn place<T>(self, usable: Rect, cells: Vec<(T, Rect)>) -> Vec<(T, Rect)> {
        let lone = cells.len() == 1;
        cells
            .into_iter()
            .map(|(id, cell)| {
                let frame = if lone {
                    self.single(usable)
                } else {
                    self.tile(cell)
                };
                (id, frame)
            })
            .collect()
    }

    const fn halves(self) -> (i32, i32) {
        let inner = if self.inner > 0 { self.inner } else { 0 };
        (inner - inner / 2, inner / 2)
    }
}

const fn cap_span(start: i32, length: i32, max: i32) -> (i32, i32) {
    if max <= 0 || max >= length {
        (start, length)
    } else {
        (start + (length - max) / 2, max)
    }
}

fn inset_span(start: i32, length: i32, lead: i32, trail: i32, minimum: i32) -> (i32, i32) {
    let (lead, trail) = (lead.max(0), trail.max(0));
    let room = (length - minimum).max(0);
    let total = lead + trail;
    if total == 0 || room == 0 {
        return (start, length);
    }
    let (lead, trail) = if total <= room {
        (lead, trail)
    } else {
        let lead = (i64::from(lead) * i64::from(room) / i64::from(total)) as i32;
        (lead, room - lead)
    };
    (start + lead, length - lead - trail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_window_max_width_centers_on_4k_oled() {
        let output = Rect::new(0, 32, 3840, 2128);
        let spacing = Spacing {
            inner: 8,
            top: 8,
            bottom: 8,
            left: 8,
            right: 8,
            single_window_max_width: 1800,
            single_window_max_height: 0,
        }
        .scaled(1.5);
        // 1800 DIP * 1.5 = 2700 physical px centered inside 3840 - 24 = 3816 px
        let usable = spacing.usable(output);
        assert_eq!(usable, Rect::new(12, 44, 3816, 2104));
        let single = spacing.single(usable);
        assert_eq!(single.width, 2700);
        assert_eq!(single.height, 2104);
        assert_eq!(single.x, 12 + (3816 - 2700) / 2);
        assert_eq!(single.y, 44);
    }

    #[test]
    fn inner_gap_neighbors_sit_exact_distance_apart() {
        let usable = Rect::new(10, 40, 2000, 1000);
        let spacing = Spacing {
            inner: 9,
            ..Spacing::NONE
        };
        let canvas = spacing.canvas(usable);
        let left_cell = Rect::new(canvas.x, canvas.y, canvas.width / 2, canvas.height);
        let right_cell = Rect::new(
            canvas.x + canvas.width / 2,
            canvas.y,
            canvas.width - canvas.width / 2,
            canvas.height,
        );
        let left = spacing.tile(left_cell);
        let right = spacing.tile(right_cell);
        assert_eq!(left.x, usable.x);
        assert_eq!(right.right(), usable.right());
        assert_eq!(right.x - left.right(), 9);
    }
}
