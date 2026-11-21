//! Window workspace: tabs of tiled split trees, plus floating and follow panes.
//!
//! Tiled layout uses Ghostty's [`SplitTree`]. Floating panes follow Partty's
//! model: a leaf stays in the tree but is pruned from the tiled spatial layout
//! while it floats. Follow floats are visible on every tab and live in a
//! window-level map so tab switches do not hide them.

pub mod layout;

pub use layout::{show_tab_bar, ContentLayout, PaneRect, RectPx, TabBarLayout};

use std::collections::{HashMap, HashSet};

use crate::datastruct::split_tree::{
    Direction, Goto, Handle, Layout, SplitTree, Slot,
};
use crate::input::binding::{
    CloseTabMode, SplitDirection, SplitFocusDirection, SplitResizeDirection, SplitResizeParameter,
};
use crate::session::Session;

/// Stable pane identity. Handles into a [`SplitTree`] change on every tree
/// rewrite, so panes are addressed by this id instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId(u64);

impl PaneId {
    /// Numeric value for logging and debugging.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Stable tab identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabId(u64);

impl TabId {
    /// Numeric value for logging and debugging.
    #[must_use]
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Geometry of a floating pane, normalized to the content area (`0..=1`).
///
/// Partty stores pixels; Mina uses fractions so a resize keeps relative size
/// and position without an extra remap pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FloatingState {
    /// Left edge as a fraction of content width.
    pub x: f32,
    /// Top edge as a fraction of content height.
    pub y: f32,
    /// Width as a fraction of content width.
    pub width: f32,
    /// Height as a fraction of content height.
    pub height: f32,
    /// Stacking order; higher draws above lower.
    pub z: u32,
    /// When true, the float stays visible across tab switches.
    pub follow: bool,
}

impl FloatingState {
    /// Default cascaded float covering about half the content area.
    #[must_use]
    pub fn cascade(index: usize) -> Self {
        let step = 0.04 * index as f32;
        Self {
            x: (0.04 + step).min(0.4),
            y: (0.04 + step).min(0.4),
            width: 0.48,
            height: 0.48,
            z: 0,
            follow: false,
        }
    }

    /// Convert to a pixel rectangle inside `content`.
    #[must_use]
    pub fn to_rect(self, content: RectPx) -> RectPx {
        let x = (self.x * content.width as f32).round() as i32;
        let y = (self.y * content.height as f32).round() as i32;
        let width = (self.width * content.width as f32).round().max(1.0) as u32;
        let height = (self.height * content.height as f32).round().max(1.0) as u32;
        RectPx {
            x: content.x.saturating_add_signed(x),
            y: content.y.saturating_add_signed(y),
            width: width.min(content.width.max(1)),
            height: height.min(content.height.max(1)),
        }
    }
}

/// One terminal pane.
pub struct Pane {
    /// Stable id.
    pub id: PaneId,
    /// The live terminal session.
    pub session: Session,
}

/// One tab: a split tree of panes plus tab-local (non-follow) floats.
pub struct Tab {
    /// Stable id.
    pub id: TabId,
    /// Optional user title (`set_tab_title`).
    pub title: Option<String>,
    /// Tiled + floating leaves. Floating leaves are pruned when computing the
    /// tiled spatial layout.
    pub tree: SplitTree<PaneId>,
    /// Non-follow floating panes that belong to this tab.
    pub floating: HashMap<PaneId, FloatingState>,
    /// Last focused pane while this tab was active (ignoring follow floats).
    pub focused: PaneId,
}

/// All tabs, panes, and follow floats for one window.
pub struct Workspace {
    panes: HashMap<PaneId, Pane>,
    tabs: Vec<Tab>,
    active_tab: usize,
    /// Follow floats visible on every tab. Keys are also leaves in some tab's
    /// tree (the tab they were created on).
    follow: HashMap<PaneId, FloatingState>,
    /// Global keyboard focus. May be a follow float while another tab is active.
    focused: PaneId,
    next_pane_id: u64,
    next_tab_id: u64,
    floating_z: u32,
}

impl Workspace {
    /// Start with a single tab containing `session`.
    #[must_use]
    pub fn new(session: Session) -> Self {
        let pane_id = PaneId(1);
        let tab_id = TabId(1);
        let mut panes = HashMap::new();
        panes.insert(
            pane_id,
            Pane {
                id: pane_id,
                session,
            },
        );
        Self {
            panes,
            tabs: vec![Tab {
                id: tab_id,
                title: None,
                tree: SplitTree::new(pane_id),
                floating: HashMap::new(),
                focused: pane_id,
            }],
            active_tab: 0,
            follow: HashMap::new(),
            focused: pane_id,
            next_pane_id: 2,
            next_tab_id: 2,
            floating_z: 1,
        }
    }

    /// Number of tabs.
    #[must_use]
    pub fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Index of the active tab.
    #[must_use]
    pub fn active_tab_index(&self) -> usize {
        self.active_tab
    }

    /// Tabs in order.
    #[must_use]
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    /// The globally focused pane id.
    #[must_use]
    pub fn focused_id(&self) -> PaneId {
        self.focused
    }

    /// Borrow the focused session.
    #[must_use]
    pub fn focused(&self) -> &Session {
        &self.panes[&self.focused].session
    }

    /// Borrow the focused session mutably.
    pub fn focused_mut(&mut self) -> &mut Session {
        &mut self.panes.get_mut(&self.focused).expect("focused pane").session
    }

    /// Borrow a session by id.
    #[must_use]
    pub fn session(&self, id: PaneId) -> Option<&Session> {
        self.panes.get(&id).map(|pane| &pane.session)
    }

    /// Borrow a session by id mutably.
    pub fn session_mut(&mut self, id: PaneId) -> Option<&mut Session> {
        self.panes.get_mut(&id).map(|pane| &mut pane.session)
    }

    /// Iterate every pane session.
    pub fn sessions_mut(&mut self) -> impl Iterator<Item = (PaneId, &mut Session)> {
        self.panes
            .iter_mut()
            .map(|(id, pane)| (*id, &mut pane.session))
    }

    /// Drain every pane's PTY output. Returns true when any pane changed.
    pub fn drain_all(&mut self) -> bool {
        let mut changed = false;
        for pane in self.panes.values_mut() {
            if pane.session.drain() {
                changed = true;
            }
        }
        changed
    }

    /// Focus `id` if it exists. Follow floats do not change the active tab's
    /// remembered focus.
    pub fn focus(&mut self, id: PaneId) -> bool {
        if !self.panes.contains_key(&id) {
            return false;
        }
        self.focused = id;
        if self.follow.contains_key(&id) {
            return true;
        }
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.focused = id;
        }
        // Focusing a pane on another tab switches to that tab.
        if let Some(index) = self.tab_index_of_pane(id) {
            self.active_tab = index;
            self.tabs[index].focused = id;
        }
        true
    }

    /// Split the focused tiled pane, inserting `session` as the new leaf.
    ///
    /// Returns `None` when focus is on a float (Partty refuses to split floats)
    /// or the focused leaf cannot be found.
    pub fn new_split(&mut self, direction: SplitDirection, session: Session) -> Option<PaneId> {
        if self.is_floating(self.focused) {
            return None;
        }
        let dir = split_direction(direction, self.focused_slot_aspect());
        let new_id = self.alloc_pane(session);
        let tab = self.tabs.get_mut(self.active_tab)?;
        let at = tab.tree.locate(&self.focused)?;
        // `split` clears zoom.
        let insert = SplitTree::new(new_id);
        tab.tree = tab.tree.split(at, dir, 0.5, &insert);
        tab.focused = new_id;
        self.focused = new_id;
        Some(new_id)
    }

    /// Create a new floating pane grafted beside a tiled anchor.
    pub fn new_floating_pane(&mut self, session: Session) -> Option<PaneId> {
        let anchor = self.tiled_insert_anchor()?;
        let new_id = self.alloc_pane(session);
        let z = self.alloc_z();
        let follow_len = self.follow.len();
        let tab = self.tabs.get_mut(self.active_tab)?;
        let at = tab.tree.locate(&anchor)?;
        let insert = SplitTree::new(new_id);
        tab.tree = tab.tree.split(at, Direction::Right, 0.5, &insert);
        let mut state = FloatingState::cascade(tab.floating.len() + follow_len);
        state.z = z;
        tab.floating.insert(new_id, state);
        tab.focused = new_id;
        self.focused = new_id;
        Some(new_id)
    }

    /// Toggle floating for the focused pane. Refuses to float the last tiled
    /// pane on the tab.
    pub fn toggle_float(&mut self) -> bool {
        let id = self.focused;
        if self.follow.contains_key(&id) {
            // Unfollow + unfloat: move back into the owning tab as tiled.
            let Some(state) = self.follow.remove(&id) else {
                return false;
            };
            if let Some(index) = self.tab_index_of_pane(id) {
                // Stay floating on that tab unless it was follow-only intent;
                // Partty unfollows into a tab-local float. Match that.
                let mut state = state;
                state.follow = false;
                self.tabs[index].floating.insert(id, state);
                self.active_tab = index;
                self.tabs[index].focused = id;
            }
            return true;
        }

        let active = self.active_tab;
        let can_float = {
            let tab = match self.tabs.get(active) {
                Some(tab) => tab,
                None => return false,
            };
            if tab.tree.locate(&id).is_none() {
                return false;
            }
            if tab.floating.contains_key(&id) {
                let tab = match self.tabs.get_mut(active) {
                    Some(tab) => tab,
                    None => return false,
                };
                tab.floating.remove(&id);
                tab.focused = id;
                self.focused = id;
                return true;
            }
            let floating_ids = self.floating_ids_for_tab(tab);
            tab.tree
                .iter()
                .filter(|(_, pane_id)| !floating_ids.contains(pane_id))
                .count()
                > 1
        };
        if !can_float {
            return false;
        }
        let z = self.alloc_z();
        let tab = match self.tabs.get_mut(active) {
            Some(tab) => tab,
            None => return false,
        };
        let mut state = FloatingState::cascade(tab.floating.len());
        state.z = z;
        tab.floating.insert(id, state);
        tab.focused = id;
        self.focused = id;
        true
    }

    /// Toggle follow on the focused floating pane.
    pub fn toggle_float_follow(&mut self) -> bool {
        let id = self.focused;
        if let Some(mut state) = self.follow.remove(&id) {
            state.follow = false;
            if let Some(index) = self.tab_index_of_pane(id) {
                self.tabs[index].floating.insert(id, state);
                self.active_tab = index;
                self.tabs[index].focused = id;
            }
            return true;
        }

        let z = self.alloc_z();
        let tab = match self.tabs.get_mut(self.active_tab) {
            Some(tab) => tab,
            None => return false,
        };
        let Some(mut state) = tab.floating.remove(&id) else {
            return false;
        };
        state.follow = true;
        state.z = z;
        // Remember a tiled focus for this tab so switching away is sensible.
        if let Some(fallback) = first_tiled_leaf(tab) {
            tab.focused = fallback;
        }
        self.follow.insert(id, state);
        self.focused = id;
        true
    }

    /// Move focus to a neighboring split.
    pub fn goto_split(&mut self, direction: SplitFocusDirection) -> bool {
        if self.is_floating(self.focused) {
            return false;
        }
        let tab = match self.tabs.get(self.active_tab) {
            Some(tab) => tab,
            None => return false,
        };
        let tiled = prune_floating(&tab.tree, &self.floating_ids_for_tab(tab));
        let from = match tiled.locate(&self.focused) {
            Some(handle) => handle,
            None => return false,
        };
        let goto = match direction {
            SplitFocusDirection::Previous => Goto::PreviousWrapped,
            SplitFocusDirection::Next => Goto::NextWrapped,
            SplitFocusDirection::Up => Goto::Spatial(Direction::Up),
            SplitFocusDirection::Down => Goto::Spatial(Direction::Down),
            SplitFocusDirection::Left => Goto::Spatial(Direction::Left),
            SplitFocusDirection::Right => Goto::Spatial(Direction::Right),
        };
        let Some(handle) = tiled.goto(from, goto) else {
            return false;
        };
        let Some(&id) = tiled.view(handle) else {
            return false;
        };
        self.focus(id)
    }

    /// Toggle zoom on the focused tiled pane.
    pub fn toggle_split_zoom(&mut self) -> bool {
        if self.is_floating(self.focused) {
            return false;
        }
        let tab = match self.tabs.get_mut(self.active_tab) {
            Some(tab) => tab,
            None => return false,
        };
        let Some(handle) = tab.tree.locate(&self.focused) else {
            return false;
        };
        if tab.tree.zoomed() == Some(handle) {
            tab.tree.zoom(None);
        } else {
            tab.tree.zoom(Some(handle));
        }
        true
    }

    /// Equalize split ratios on the active tab.
    pub fn equalize_splits(&mut self) -> bool {
        let tab = match self.tabs.get_mut(self.active_tab) {
            Some(tab) => tab,
            None => return false,
        };
        if !tab.tree.is_split() {
            return false;
        }
        tab.tree = tab.tree.equalize();
        true
    }

    /// Resize the split that contains the focused pane.
    pub fn resize_split(&mut self, param: SplitResizeParameter) -> bool {
        if self.is_floating(self.focused) {
            return false;
        }
        let tab = match self.tabs.get_mut(self.active_tab) {
            Some(tab) => tab,
            None => return false,
        };
        let Some(from) = tab.tree.locate(&self.focused) else {
            return false;
        };
        let (layout, grow) = match param.0 {
            SplitResizeDirection::Left => (Layout::Horizontal, false),
            SplitResizeDirection::Right => (Layout::Horizontal, true),
            SplitResizeDirection::Up => (Layout::Vertical, false),
            SplitResizeDirection::Down => (Layout::Vertical, true),
        };
        // Ghostty uses pixel amounts against the window; approximate with a
        // small ratio step so bindings work before divider-drag lands.
        let delta = (f32::from(param.1) / 1000.0).clamp(0.01, 0.25);
        let current = nearest_split_ratio(&tab.tree, from, layout).unwrap_or(0.5);
        let ratio = if grow {
            (current + delta).min(0.9)
        } else {
            (current - delta).max(0.1)
        };
        tab.tree = tab.tree.resize(from, layout, ratio);
        true
    }

    /// Open a new tab containing `session`.
    pub fn new_tab(&mut self, session: Session, after_current: bool) -> PaneId {
        let new_id = self.alloc_pane(session);
        let tab_id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        let tab = Tab {
            id: tab_id,
            title: None,
            tree: SplitTree::new(new_id),
            floating: HashMap::new(),
            focused: new_id,
        };
        let insert_at = if after_current {
            self.active_tab + 1
        } else {
            self.tabs.len()
        };
        self.tabs.insert(insert_at, tab);
        self.active_tab = insert_at;
        self.focused = new_id;
        new_id
    }

    /// Activate the previous tab.
    pub fn previous_tab(&mut self) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let index = if self.active_tab == 0 {
            self.tabs.len() - 1
        } else {
            self.active_tab - 1
        };
        self.set_active_tab(index);
        true
    }

    /// Activate the next tab.
    pub fn next_tab(&mut self) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let index = (self.active_tab + 1) % self.tabs.len();
        self.set_active_tab(index);
        true
    }

    /// Activate tab `n` (1-based, matching Ghostty `goto_tab`). `0` is the
    /// last tab.
    pub fn goto_tab(&mut self, n: usize) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let index = if n == 0 {
            self.tabs.len() - 1
        } else if n <= self.tabs.len() {
            n - 1
        } else {
            return false;
        };
        self.set_active_tab(index);
        true
    }

    /// Move the active tab by `delta` positions.
    pub fn move_tab(&mut self, delta: isize) -> bool {
        if self.tabs.len() <= 1 || delta == 0 {
            return false;
        }
        let len = self.tabs.len() as isize;
        let from = self.active_tab as isize;
        let to = (from + delta).rem_euclid(len) as usize;
        if to == self.active_tab {
            return false;
        }
        let tab = self.tabs.remove(self.active_tab);
        self.tabs.insert(to, tab);
        self.active_tab = to;
        true
    }

    /// Close the focused surface. Returns [`CloseResult`].
    pub fn close_surface(&mut self) -> CloseResult {
        let id = self.focused;
        self.close_pane(id)
    }

    /// Close the pane identified by `id`.
    pub fn close_pane_id(&mut self, id: PaneId) -> CloseResult {
        self.close_pane(id)
    }

    /// Close tabs according to `mode`.
    pub fn close_tab(&mut self, mode: CloseTabMode) -> CloseResult {
        match mode {
            CloseTabMode::This => self.close_tab_at(self.active_tab),
            CloseTabMode::Other => {
                if self.tabs.len() <= 1 {
                    return CloseResult::Unchanged;
                }
                let keep_id = self.tabs[self.active_tab].id;
                let mut changed = false;
                loop {
                    let Some(index) = self.tabs.iter().position(|tab| tab.id != keep_id) else {
                        break;
                    };
                    match self.close_tab_at(index) {
                        CloseResult::Empty => return CloseResult::Empty,
                        CloseResult::Closed => changed = true,
                        CloseResult::Unchanged => break,
                    }
                }
                if changed {
                    CloseResult::Closed
                } else {
                    CloseResult::Unchanged
                }
            }
            CloseTabMode::Right => {
                if self.active_tab + 1 >= self.tabs.len() {
                    return CloseResult::Unchanged;
                }
                while self.active_tab + 1 < self.tabs.len() {
                    let _ = self.close_tab_at(self.active_tab + 1);
                }
                CloseResult::Closed
            }
        }
    }

    /// Whether `id` is currently floating (tab-local or follow).
    #[must_use]
    pub fn is_floating(&self, id: PaneId) -> bool {
        if self.follow.contains_key(&id) {
            return true;
        }
        self.tabs.iter().any(|tab| tab.floating.contains_key(&id))
    }

    /// Compute the on-screen layout for the current window content area.
    #[must_use]
    pub fn layout(&self, window: RectPx, show_tab_bar: bool) -> ContentLayout {
        layout::compute(self, window, show_tab_bar)
    }

    /// Hit-test a point against visible panes (topmost float first).
    #[must_use]
    pub fn pane_at(&self, layout: &ContentLayout, x: u32, y: u32) -> Option<PaneId> {
        for pane in layout.panes.iter().rev() {
            if pane.rect.contains(x, y) {
                return Some(pane.id);
            }
        }
        None
    }

    fn set_active_tab(&mut self, index: usize) {
        self.active_tab = index;
        if !self.follow.contains_key(&self.focused) {
            self.focused = self.tabs[index].focused;
        }
    }

    fn close_tab_at(&mut self, index: usize) -> CloseResult {
        if index >= self.tabs.len() {
            return CloseResult::Unchanged;
        }
        if self.tabs.len() == 1 {
            return CloseResult::Empty;
        }
        let tab = self.tabs.remove(index);
        for id in tab.tree.iter().map(|(_, id)| *id) {
            if !self.follow.contains_key(&id) {
                self.panes.remove(&id);
            }
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        } else if index < self.active_tab {
            self.active_tab -= 1;
        }
        if !self.panes.contains_key(&self.focused) {
            self.focused = self.tabs[self.active_tab].focused;
        }
        CloseResult::Closed
    }

    fn close_pane(&mut self, id: PaneId) -> CloseResult {
        if !self.panes.contains_key(&id) {
            return CloseResult::Unchanged;
        }

        // Follow float: remove from follow and owning tree.
        if self.follow.remove(&id).is_some() {
            if let Some(index) = self.tab_index_of_pane(id) {
                let tab = &mut self.tabs[index];
                if let Some(handle) = tab.tree.locate(&id) {
                    if tab.tree.iter().count() <= 1 {
                        // Last leaf on that tab: close the tab if others exist.
                        self.panes.remove(&id);
                        return self.close_tab_at(index);
                    }
                    tab.tree = tab.tree.remove(handle);
                }
            }
            self.panes.remove(&id);
            if self.focused == id {
                self.focused = self.tabs[self.active_tab].focused;
            }
            return if self.panes.is_empty() {
                CloseResult::Empty
            } else {
                CloseResult::Closed
            };
        }

        let Some(index) = self.tab_index_of_pane(id) else {
            return CloseResult::Unchanged;
        };
        let only_leaf = self.tabs[index].tree.iter().count() <= 1;
        if only_leaf {
            self.panes.remove(&id);
            return self.close_tab_at(index);
        }

        let tab = &mut self.tabs[index];
        tab.floating.remove(&id);
        if let Some(handle) = tab.tree.locate(&id) {
            tab.tree = tab.tree.remove(handle);
        }
        self.panes.remove(&id);
        if tab.focused == id {
            tab.focused = tab
                .tree
                .iter()
                .map(|(_, id)| *id)
                .next()
                .expect("tree still has a leaf");
        }
        if self.focused == id {
            self.active_tab = index;
            self.focused = tab.focused;
        }
        CloseResult::Closed
    }

    fn alloc_pane(&mut self, session: Session) -> PaneId {
        let id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;
        self.panes.insert(id, Pane { id, session });
        id
    }

    fn alloc_z(&mut self) -> u32 {
        let z = self.floating_z;
        self.floating_z = self.floating_z.saturating_add(1);
        z
    }

    fn tab_index_of_pane(&self, id: PaneId) -> Option<usize> {
        self.tabs
            .iter()
            .position(|tab| tab.tree.locate(&id).is_some())
    }

    fn floating_ids_for_tab(&self, tab: &Tab) -> HashSet<PaneId> {
        let mut ids: HashSet<PaneId> = tab.floating.keys().copied().collect();
        ids.extend(self.follow.keys().copied());
        ids
    }

    fn tiled_insert_anchor(&self) -> Option<PaneId> {
        let tab = self.tabs.get(self.active_tab)?;
        let floating = self.floating_ids_for_tab(tab);
        if !floating.contains(&self.focused) {
            return Some(self.focused);
        }
        first_tiled_leaf(tab)
    }

    fn focused_slot_aspect(&self) -> f32 {
        let tab = match self.tabs.get(self.active_tab) {
            Some(tab) => tab,
            None => return 1.0,
        };
        let floating = self.floating_ids_for_tab(tab);
        let tiled = prune_floating(&tab.tree, &floating);
        let Some(handle) = tiled.locate(&self.focused) else {
            return 1.0;
        };
        let spatial = tiled.spatial();
        let slot = spatial.slots.get(handle.idx()).copied().unwrap_or(Slot {
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        });
        if slot.height <= f32::EPSILON {
            return 1.0;
        }
        slot.width / slot.height
    }
}

/// Result of closing a pane or tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseResult {
    /// Nothing changed.
    Unchanged,
    /// Something closed; the workspace still has panes.
    Closed,
    /// The last pane/tab was closed; the window should exit.
    Empty,
}

fn first_tiled_leaf(tab: &Tab) -> Option<PaneId> {
    tab.tree
        .iter()
        .map(|(_, id)| *id)
        .find(|id| !tab.floating.contains_key(id))
}

fn prune_floating(tree: &SplitTree<PaneId>, floating: &HashSet<PaneId>) -> SplitTree<PaneId> {
    let mut result = tree.clone();
    loop {
        let Some(handle) = result
            .iter()
            .find_map(|(handle, id)| floating.contains(id).then_some(handle))
        else {
            break;
        };
        if result.iter().count() <= 1 {
            break;
        }
        result = result.remove(handle);
    }
    result
}

fn split_direction(direction: SplitDirection, aspect: f32) -> Direction {
    match direction {
        SplitDirection::Left => Direction::Left,
        SplitDirection::Right => Direction::Right,
        SplitDirection::Up => Direction::Up,
        SplitDirection::Down => Direction::Down,
        SplitDirection::Auto => {
            if aspect >= 1.0 {
                Direction::Right
            } else {
                Direction::Down
            }
        }
    }
}

fn nearest_split_ratio(tree: &SplitTree<PaneId>, from: Handle, layout: Layout) -> Option<f32> {
    // Walk toward root via spatial parent search: check every split of the
    // requested layout that contains `from` as a descendant.
    for (handle, _) in tree.iter() {
        let _ = handle;
    }
    find_ancestor_split(tree, Handle::ROOT, from, layout, None)
}

fn find_ancestor_split(
    tree: &SplitTree<PaneId>,
    current: Handle,
    target: Handle,
    layout: Layout,
    best: Option<f32>,
) -> Option<f32> {
    if current == target {
        return best;
    }
    match tree.node(current)? {
        crate::datastruct::split_tree::Node::Leaf(_) => None,
        crate::datastruct::split_tree::Node::Split(split) => {
            let next_best = if split.layout == layout {
                Some(split.ratio)
            } else {
                best
            };
            find_ancestor_split(tree, split.left, target, layout, next_best)
                .or_else(|| find_ancestor_split(tree, split.right, target, layout, next_best))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_removes_floating_leaves() {
        let a = PaneId(1);
        let b = PaneId(2);
        let tree = SplitTree::new(a).split(
            Handle::ROOT,
            Direction::Right,
            0.5,
            &SplitTree::new(b),
        );
        let mut floating = HashSet::new();
        floating.insert(b);
        let tiled = prune_floating(&tree, &floating);
        assert_eq!(tiled.iter().count(), 1);
        assert_eq!(tiled.view(Handle::ROOT), Some(&a));
    }

    #[test]
    fn auto_split_picks_direction_from_aspect() {
        assert_eq!(split_direction(SplitDirection::Auto, 2.0), Direction::Right);
        assert_eq!(split_direction(SplitDirection::Auto, 0.5), Direction::Down);
        assert_eq!(split_direction(SplitDirection::Left, 2.0), Direction::Left);
    }
}
