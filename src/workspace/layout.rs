//! Pixel layout for tabs, tiled splits, and floating panes.

use super::{PaneId, Workspace, prune_floating};
use crate::config::window::WindowShowTabBar;
use crate::datastruct::split_tree::{Direction, Handle, Layout, Node, Slot};

/// A rectangle in physical window pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RectPx {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

impl RectPx {
    /// Reserve the outer gap once, before laying out splits and floats.
    pub(crate) fn content(width: u32, height: u32, gap: u32) -> Self {
        let x = gap.min(width.saturating_sub(1) / 2);
        let y = gap.min(height.saturating_sub(1) / 2);
        Self {
            x,
            y,
            width: width - 2 * x,
            height: height - 2 * y,
        }
    }

    /// Split odd gaps consistently across shared edges, keeping the
    /// perimeter flush with the content bounds.
    pub(super) fn tile(self, slot: Slot, gap: u32) -> Self {
        let mut rect = self.slot(slot);
        let inset = |start: u32, size: u32, outer: u32, extent: u32| {
            let before = if start > outer { gap / 2 } else { 0 };
            let after = if start + size < outer + extent {
                gap.div_ceil(2)
            } else {
                0
            };
            let used = (before + after).min(size - 1);
            (start + before.min(used), size - used)
        };
        (rect.x, rect.width) = inset(rect.x, rect.width, self.x, self.width);
        (rect.y, rect.height) = inset(rect.y, rect.height, self.y, self.height);
        rect
    }

    /// True when `(px, py)` lies inside this rectangle.
    #[must_use]
    pub const fn contains(self, px: u32, py: u32) -> bool {
        px >= self.x
            && py >= self.y
            && px < self.x.saturating_add(self.width)
            && py < self.y.saturating_add(self.height)
    }

    /// Scale a normalized slot into this rectangle.
    #[must_use]
    pub fn slot(self, slot: Slot) -> Self {
        let x = self.x + (slot.x * self.width as f32).round().max(0.0) as u32;
        let y = self.y + (slot.y * self.height as f32).round().max(0.0) as u32;
        let right = self.x + (slot.max_x() * self.width as f32).round().max(0.0) as u32;
        let bottom = self.y + (slot.max_y() * self.height as f32).round().max(0.0) as u32;
        Self {
            x,
            y,
            width: right.saturating_sub(x).max(1),
            height: bottom.saturating_sub(y).max(1),
        }
    }
}

/// One visible pane rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneRect {
    /// Pane id.
    pub id: PaneId,
    /// Pixel rectangle.
    pub rect: RectPx,
    /// Stacking order; tiled panes use `0`, floats use their `z`.
    pub z: u32,
    /// Whether this is a floating pane.
    pub floating: bool,
}

/// Tab bar chrome, when shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabBarLayout {
    /// Full tab bar rectangle.
    pub rect: RectPx,
    /// Per-tab hit rectangles, in tab order.
    pub tabs: Vec<RectPx>,
    /// Index of the active tab.
    pub active: usize,
}

/// Full layout for one frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentLayout {
    /// Area available for panes. The window is the terminal workspace; nothing
    /// is reserved above it.
    pub content: RectPx,
    /// Visible panes, back-to-front (draw in order).
    pub panes: Vec<PaneRect>,
    /// Tab bar, when a future host draws one. The application currently passes
    /// `false`, so the terminal fills the window.
    pub tab_bar: Option<TabBarLayout>,
    pub(crate) dividers: Vec<Divider>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Divider {
    pub(crate) split: Handle,
    pub(crate) axis: usize,
    pub(crate) position: u32,
    pub(crate) bounds: RectPx,
}

impl ContentLayout {
    /// Find a directional neighbor when floats and tiles share the layout.
    pub(super) fn focus_neighbor(&self, focused: PaneId, direction: Direction) -> Option<PaneId> {
        if self.content.width == 0 || self.content.height == 0 {
            return None;
        }
        let index = self.panes.iter().position(|pane| pane.id == focused)?;
        // Express both axes in pixels, rotating the primary axis for vertical
        // movement. Doubled centers keep half pixels exact.
        let vertical = matches!(direction, Direction::Up | Direction::Down);
        let axes = |rect: RectPx| {
            if vertical {
                [rect.y, rect.height, rect.x, rect.width]
            } else {
                [rect.x, rect.width, rect.y, rect.height]
            }
            .map(i64::from)
        };
        let forward = matches!(direction, Direction::Right | Direction::Down);
        let sign = if forward { 1 } else { -1 };
        let [origin, extent, cross, cross_extent] = axes(self.panes[index].rect);
        let wrap = 2 * axes(self.content)[1];
        let count = self.panes.len();

        self.panes
            .iter()
            .enumerate()
            .rev()
            .filter(|&(i, _)| i != index)
            .min_by_key(|&(i, pane)| {
                let [start, length, side, breadth] = axes(pane.rect);
                let along = sign * (2 * (start - origin) + length - extent);
                let across = 2 * (side - cross) + breadth - cross_extent;
                if (along, across) == (0, 0) {
                    // A centered float can share a tile's center. Traverse
                    // their stack before wrapping around the workspace.
                    let steps = if forward {
                        i + count - index
                    } else {
                        index + count - i
                    };
                    return (1, false, (steps % count) as i128);
                }
                let (rank, along) = if along > 0 {
                    (0, along)
                } else {
                    (2, along + wrap)
                };
                let outside_lane = side >= cross + cross_extent || cross >= side + breadth;
                let distance = i128::from(along).pow(2) + i128::from(across).pow(2);
                (rank, outside_lane, distance)
            })
            .map(|(_, pane)| pane.id)
    }

    pub(crate) fn float_at(&self, x: u32, y: u32) -> Option<PaneRect> {
        self.panes
            .iter()
            .rev()
            .find(|pane| pane.floating && pane.rect.contains(x, y))
            .copied()
    }

    pub(crate) fn dividers_at(&self, point: [f64; 2], slop: f64) -> [Option<Divider>; 2] {
        let mut result = [None; 2];
        let mut distance = [slop; 2];
        for &divider in &self.dividers {
            let cross = point[1 - divider.axis];
            let bounds = divider.bounds;
            let (start, extent) = if divider.axis == 0 {
                (bounds.y, bounds.height)
            } else {
                (bounds.x, bounds.width)
            };
            if cross < f64::from(start) - slop || cross > f64::from(start + extent) + slop {
                continue;
            }
            let delta = (point[divider.axis] - f64::from(divider.position)).abs();
            if delta <= distance[divider.axis] {
                distance[divider.axis] = delta;
                result[divider.axis] = Some(divider);
            }
        }
        result
    }
}

/// Whether the tab bar should be shown for `tab_count`.
#[must_use]
pub const fn show_tab_bar(mode: WindowShowTabBar, tab_count: usize) -> bool {
    match mode {
        WindowShowTabBar::Always => true,
        WindowShowTabBar::Never => false,
        WindowShowTabBar::Auto => tab_count > 1,
    }
}

/// Height of the tab bar in physical pixels.
pub const TAB_BAR_HEIGHT: u32 = 28;

/// A floating move or resize anchored to the pane rectangle at mouse-down.
pub(crate) struct FloatDrag {
    pub(crate) id: PaneId,
    pub(crate) content: RectPx,
    initial: RectPx,
    origin: [f64; 2],
    pub(crate) edges: [i32; 2],
}

impl FloatDrag {
    pub(crate) fn begin(pane: PaneRect, content: RectPx, position: [f64; 2]) -> Option<Self> {
        if !pane.floating {
            return None;
        }
        let rect = pane.rect;
        let edge = |local: f64, extent: u32| {
            let extent = f64::from(extent);
            let hit = 8.0_f64.min(extent * 0.5);
            if local < hit {
                -1
            } else if extent - local <= hit {
                1
            } else {
                0
            }
        };
        let edges = [
            edge(position[0] - f64::from(rect.x), rect.width),
            edge(position[1] - f64::from(rect.y), rect.height),
        ];
        Some(Self {
            id: pane.id,
            content,
            initial: rect,
            origin: position,
            edges,
        })
    }

    pub(crate) fn is_resize(&self) -> bool {
        self.edges != [0, 0]
    }

    pub(crate) fn sample(&self, position: [f64; 2]) -> RectPx {
        let [dx, dy] =
            std::array::from_fn(|axis| (position[axis] - self.origin[axis]).round() as i64);
        if !self.is_resize() {
            let clamp = |start: u32, delta: i64, min: u32, travel: u32| {
                i64::from(start)
                    .saturating_add(delta)
                    .clamp(i64::from(min), i64::from(min.saturating_add(travel)))
                    as u32
            };
            return RectPx {
                x: clamp(
                    self.initial.x,
                    dx,
                    self.content.x,
                    self.content.width.saturating_sub(self.initial.width),
                ),
                y: clamp(
                    self.initial.y,
                    dy,
                    self.content.y,
                    self.content.height.saturating_sub(self.initial.height),
                ),
                ..self.initial
            };
        }
        let (x, width) = resize_axis(
            self.initial.x,
            self.initial.width,
            self.content.x,
            self.content.width,
            self.edges[0],
            dx,
            220,
        );
        let (y, height) = resize_axis(
            self.initial.y,
            self.initial.height,
            self.content.y,
            self.content.height,
            self.edges[1],
            dy,
            160,
        );
        RectPx {
            x,
            y,
            width,
            height,
        }
    }
}

fn resize_axis(
    start: u32,
    size: u32,
    min: u32,
    extent: u32,
    edge: i32,
    delta: i64,
    preferred: u32,
) -> (u32, u32) {
    let start = i64::from(start);
    let end = start + i64::from(size);
    let lower = i64::from(min);
    let upper = lower + i64::from(extent);
    let minimum_size = i64::from(size.min(preferred));
    let (a, b) = match edge {
        -1 => (
            start
                .saturating_add(delta)
                .clamp(lower, (end - minimum_size).max(lower)),
            end,
        ),
        1 => (
            start,
            end.saturating_add(delta)
                .clamp((start + minimum_size).min(upper), upper),
        ),
        _ => (start, end),
    };
    (a as u32, (b - a).max(1) as u32)
}

/// Compute the layout for `workspace` inside `window`.
pub(super) fn compute(workspace: &Workspace, window: RectPx, show_bar: bool) -> ContentLayout {
    let (tab_bar, content) = if show_bar {
        let bar_height = TAB_BAR_HEIGHT.min(window.height.saturating_sub(1));
        let tab_count = workspace.tab_count().max(1);
        let tab_width = (window.width / tab_count as u32).max(1);
        let mut tabs = Vec::with_capacity(tab_count);
        for index in 0..tab_count {
            let x = window.x + index as u32 * tab_width;
            let width = if index + 1 == tab_count {
                window.width.saturating_sub(index as u32 * tab_width)
            } else {
                tab_width
            };
            tabs.push(RectPx {
                x,
                y: window.y,
                width: width.max(1),
                height: bar_height,
            });
        }
        let bar = TabBarLayout {
            rect: RectPx {
                x: window.x,
                y: window.y,
                width: window.width,
                height: bar_height,
            },
            tabs,
            active: workspace.active_tab_index(),
        };
        let content = RectPx {
            x: window.x,
            y: window.y.saturating_add(bar_height),
            width: window.width,
            height: window.height.saturating_sub(bar_height),
        };
        (Some(bar), content)
    } else {
        (None, window)
    };

    let mut panes = Vec::new();
    let mut dividers = Vec::new();
    if let Some(tab) = workspace.tabs().get(workspace.active_tab_index()) {
        let floating_ids = workspace.floating_ids_for_tab(tab);
        let tiled = prune_floating(&tab.tree, &floating_ids);

        if let Some(zoomed) = tab.tree.zoomed() {
            if let Some(&id) = tab.tree.view(zoomed)
                && !floating_ids.contains(&id)
            {
                panes.push(PaneRect {
                    id,
                    rect: content,
                    z: 0,
                    floating: false,
                });
            }
        } else if !tiled.is_empty() {
            let spatial = tiled.spatial();
            for (index, &slot) in spatial.slots.iter().enumerate() {
                let handle = Handle::from_idx(index);
                let Some(Node::Split(split)) = tiled.node(handle) else {
                    continue;
                };
                let first = content.slot(spatial.slots[split.left.idx()]);
                let (axis, position) = match split.layout {
                    Layout::Horizontal => (0, first.x + first.width),
                    Layout::Vertical => (1, first.y + first.height),
                };
                if let Some(original) = if floating_ids.is_empty() {
                    Some(handle)
                } else {
                    super::original_divider(&tab.tree, &tiled, *split)
                } {
                    dividers.push(Divider {
                        split: original,
                        axis,
                        position,
                        bounds: content.slot(slot),
                    });
                }
            }
            for (handle, id) in tiled.iter() {
                let slot = spatial.slots.get(handle.idx()).copied().unwrap_or(Slot {
                    x: 0.0,
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                });
                panes.push(PaneRect {
                    id: *id,
                    rect: content.tile(slot, workspace.gap),
                    z: 0,
                    floating: false,
                });
            }
        }

        // Tab-local floats.
        for (id, state) in super::floats_in_draw_order(&tab.floating) {
            panes.push(PaneRect {
                id,
                rect: state.to_rect(content),
                z: state.z,
                floating: true,
            });
        }
    }

    // Follow floats (always on top of the active tab's content).
    for (id, state) in super::floats_in_draw_order(&workspace.follow) {
        panes.push(PaneRect {
            id,
            rect: state.to_rect(content),
            z: state.z,
            floating: true,
        });
    }

    ContentLayout {
        content,
        panes,
        tab_bar,
        dividers,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directional_focus_moves_between_tiles_and_floats() {
        let pane = |id, x, y, width, height, floating| PaneRect {
            id: PaneId(id),
            rect: RectPx {
                x,
                y,
                width,
                height,
            },
            z: 0,
            floating,
        };
        let layout = ContentLayout {
            content: RectPx {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            panes: vec![
                pane(1, 0, 0, 300, 300, false),
                pane(2, 300, 0, 500, 300, false),
                pane(3, 300, 80, 200, 140, true),
                pane(4, 300, 350, 200, 140, true),
            ],
            tab_bar: None,
            dividers: Vec::new(),
        };
        let neighbor = |id, direction| layout.focus_neighbor(PaneId(id), direction);
        assert_eq!(neighbor(1, Direction::Right), Some(PaneId(3)));
        assert_eq!(neighbor(3, Direction::Left), Some(PaneId(1)));
        assert_eq!(neighbor(3, Direction::Right), Some(PaneId(2)));
        assert_eq!(neighbor(3, Direction::Down), Some(PaneId(4)));
        assert_eq!(neighbor(4, Direction::Down), Some(PaneId(3)));
    }

    #[test]
    fn directional_focus_can_enter_and_leave_a_centered_float() {
        let content = RectPx {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        let layout = ContentLayout {
            content,
            panes: vec![
                PaneRect {
                    id: PaneId(1),
                    rect: content,
                    z: 0,
                    floating: false,
                },
                PaneRect {
                    id: PaneId(2),
                    rect: RectPx {
                        x: 200,
                        y: 150,
                        width: 400,
                        height: 300,
                    },
                    z: 1,
                    floating: true,
                },
            ],
            tab_bar: None,
            dividers: Vec::new(),
        };
        assert_eq!(
            layout.focus_neighbor(PaneId(1), Direction::Right),
            Some(PaneId(2))
        );
        assert_eq!(
            layout.focus_neighbor(PaneId(2), Direction::Left),
            Some(PaneId(1))
        );
    }

    #[test]
    fn slot_scales_into_content() {
        let content = RectPx {
            x: 10,
            y: 20,
            width: 100,
            height: 200,
        };
        let rect = content.slot(Slot {
            x: 0.25,
            y: 0.0,
            width: 0.5,
            height: 1.0,
        });
        assert_eq!(rect.x, 35);
        assert_eq!(rect.y, 20);
        assert_eq!(rect.width, 50);
        assert_eq!(rect.height, 200);
    }

    #[test]
    fn tab_bar_auto_hides_for_one_tab() {
        assert!(!show_tab_bar(WindowShowTabBar::Auto, 1));
        assert!(show_tab_bar(WindowShowTabBar::Auto, 2));
        assert!(show_tab_bar(WindowShowTabBar::Always, 1));
        assert!(!show_tab_bar(WindowShowTabBar::Never, 3));
    }

    #[test]
    fn corner_drag_resizes_both_axes_and_anchors_far_edges() {
        let content = RectPx {
            x: 0,
            y: 28,
            width: 800,
            height: 600,
        };
        let pane = PaneRect {
            id: PaneId(1),
            rect: RectPx {
                x: 100,
                y: 128,
                width: 400,
                height: 300,
            },
            z: 0,
            floating: true,
        };
        let drag = FloatDrag::begin(pane, content, [101.0, 129.0]).unwrap();
        assert_eq!(
            drag.sample([-500.0, -500.0]),
            RectPx {
                x: 0,
                y: 28,
                width: 500,
                height: 400
            }
        );
        assert_eq!(
            drag.sample([500.0, 500.0]),
            RectPx {
                x: 280,
                y: 268,
                width: 220,
                height: 160
            }
        );
        let move_drag = FloatDrag::begin(pane, content, [150.0, 200.0]).unwrap();
        assert!(!move_drag.is_resize());
        let moved = move_drag.sample([10_000.0, -10_000.0]);
        assert_eq!(moved.width, pane.rect.width);
        assert_eq!(moved.height, pane.rect.height);
        assert_eq!(moved.x + moved.width, content.x + content.width);
        assert_eq!(moved.y, content.y);
    }
}
