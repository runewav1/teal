//! Pixel layout for tabs, tiled splits, and floating panes.

use super::{prune_floating, FloatingState, PaneId, Workspace};
use crate::config::window::WindowShowTabBar;
use crate::datastruct::split_tree::Slot;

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
    /// True when `(px, py)` lies inside this rectangle.
    #[must_use]
    pub fn contains(self, px: u32, py: u32) -> bool {
        px >= self.x
            && py >= self.y
            && px < self.x.saturating_add(self.width)
            && py < self.y.saturating_add(self.height)
    }

    /// Scale a normalized slot into this rectangle.
    #[must_use]
    pub fn slot(self, slot: Slot) -> RectPx {
        let x = self.x + (slot.x * self.width as f32).round().max(0.0) as u32;
        let y = self.y + (slot.y * self.height as f32).round().max(0.0) as u32;
        let right =
            self.x + (slot.max_x() * self.width as f32).round().max(0.0) as u32;
        let bottom =
            self.y + (slot.max_y() * self.height as f32).round().max(0.0) as u32;
        RectPx {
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
    /// Area available for panes (below the tab bar).
    pub content: RectPx,
    /// Visible panes, back-to-front (draw in order).
    pub panes: Vec<PaneRect>,
    /// Tab bar, when present.
    pub tab_bar: Option<TabBarLayout>,
}

/// Whether the tab bar should be shown for `tab_count`.
#[must_use]
pub fn show_tab_bar(mode: WindowShowTabBar, tab_count: usize) -> bool {
    match mode {
        WindowShowTabBar::Always => true,
        WindowShowTabBar::Never => false,
        WindowShowTabBar::Auto => tab_count > 1,
    }
}

/// Height of the tab bar in physical pixels.
pub const TAB_BAR_HEIGHT: u32 = 28;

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
            for (handle, id) in tiled.iter() {
                let slot = spatial
                    .slots
                    .get(handle.idx())
                    .copied()
                    .unwrap_or(Slot {
                        x: 0.0,
                        y: 0.0,
                        width: 1.0,
                        height: 1.0,
                    });
                panes.push(PaneRect {
                    id: *id,
                    rect: content.slot(slot),
                    z: 0,
                    floating: false,
                });
            }
        }

        // Tab-local floats.
        let mut floats: Vec<(PaneId, FloatingState)> = tab
            .floating
            .iter()
            .map(|(id, state)| (*id, *state))
            .collect();
        floats.sort_by_key(|(_, state)| state.z);
        for (id, state) in floats {
            panes.push(PaneRect {
                id,
                rect: state.to_rect(content),
                z: state.z,
                floating: true,
            });
        }
    }

    // Follow floats (always on top of the active tab's content).
    let mut follow: Vec<(PaneId, FloatingState)> = workspace
        .follow
        .iter()
        .map(|(id, state)| (*id, *state))
        .collect();
    follow.sort_by_key(|(_, state)| state.z);
    for (id, state) in follow {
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
