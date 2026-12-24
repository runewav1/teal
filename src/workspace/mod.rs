//! Window workspace: tabs of tiled split trees, plus floating and follow panes.
//!
//! Tiled layout uses Ghostty's [`SplitTree`]. Floating panes follow Partty's
//! model: a leaf stays in the tree but is pruned from the tiled spatial layout
//! while it floats. Follow floats are visible on every tab and live in a
//! window-level map so tab switches do not hide them.

pub mod layout;
pub(crate) mod motion;

pub use layout::{ContentLayout, PaneRect, RectPx, TabBarLayout, show_tab_bar};

use std::collections::{HashMap, HashSet};

use crate::datastruct::split_tree::{Direction, Goto, Handle, Layout, Slot, SplitTree};
use crate::input::binding::{
    CloseTabMode, SplitDirection, SplitFocusDirection, SplitResizeDirection, SplitResizeParameter,
};
use crate::session::Session;

/// Stable pane identity. Handles into a [`SplitTree`] change on every tree
/// rewrite, so panes are addressed by this id instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId(u64);

impl PaneId {
    pub(crate) const FIRST: Self = Self(1);

    /// Numeric value for logging and debugging.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Stable tab identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TabId(u64);

impl TabId {
    /// Numeric value for logging and debugging.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Geometry of a floating pane, normalized to the content area (`0..=1`).
///
/// Partty stores pixels; Teal uses fractions so a resize keeps relative size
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
    /// Center a new float covering about half the content area.
    #[must_use]
    pub fn centered() -> Self {
        let size = 0.48;
        let inset = (1.0 - size) / 2.0;
        Self {
            x: inset,
            y: inset,
            width: size,
            height: size,
            z: 0,
            follow: false,
        }
    }

    /// Use the first vacant position in a cascade starting at the center.
    fn cascade<'a>(visible: impl Iterator<Item = &'a Self> + Clone) -> Self {
        const STEP: f32 = 0.04;
        let center = Self::centered();
        // Continue toward the upper left when the lower right fills up.
        (0..=6)
            .chain((-6..0).rev())
            .map(|index| {
                let offset = index as f32 * STEP;
                Self {
                    x: center.x + offset,
                    y: center.y + offset,
                    ..center
                }
            })
            .find(|slot| {
                !visible.clone().any(|pane| {
                    (pane.x - slot.x).abs() < STEP / 2.0 && (pane.y - slot.y).abs() < STEP / 2.0
                })
            })
            .unwrap_or(center)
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
    /// Physical pixels between tiled panes, updated with the window scale.
    pub(crate) gap: u32,
    /// Physical width contributed by a pair of adjacent tiled borders.
    pub(crate) shared_border: u32,
    panes: HashMap<PaneId, Pane>,
    tabs: Vec<Tab>,
    active_tab: usize,
    /// Open tabs ordered from least to most recently accessed.
    tab_history: Vec<TabId>,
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
        let pane_id = PaneId::FIRST;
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
            gap: 0,
            shared_border: 0,
            panes,
            tabs: vec![Tab {
                id: tab_id,
                title: None,
                tree: SplitTree::new(pane_id),
                floating: HashMap::new(),
                focused: pane_id,
            }],
            active_tab: 0,
            tab_history: vec![tab_id],
            follow: HashMap::new(),
            focused: pane_id,
            next_pane_id: 2,
            next_tab_id: 2,
            floating_z: 1,
        }
    }

    /// Number of tabs.
    #[must_use]
    pub const fn tab_count(&self) -> usize {
        self.tabs.len()
    }

    /// Index of the active tab.
    #[must_use]
    pub const fn active_tab_index(&self) -> usize {
        self.active_tab
    }

    /// Tabs in order.
    #[must_use]
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub(crate) fn set_tab_title(&mut self, index: usize, title: Option<String>) {
        self.tabs[index].title = title;
    }

    pub(crate) fn tiled_tree(&self, tab: &Tab) -> SplitTree<PaneId> {
        prune_floating(&tab.tree, &self.floating_ids_for_tab(tab))
    }

    pub(crate) fn floating_state(&self, tab: &Tab, id: PaneId) -> Option<FloatingState> {
        self.follow
            .get(&id)
            .or_else(|| tab.floating.get(&id))
            .copied()
    }

    /// Reveal a specific pane, including tiles hidden by a different tile's zoom.
    pub(crate) fn reveal(&mut self, id: PaneId) -> bool {
        if !self.focus(id) {
            return false;
        }
        if self.is_floating(id) {
            self.raise_float(id);
        } else {
            let tree = &mut self.tabs[self.active_tab].tree;
            if tree
                .zoomed()
                .is_some_and(|handle| tree.view(handle) != Some(&id))
            {
                tree.zoom(None);
            }
        }
        true
    }

    /// The globally focused pane id.
    #[must_use]
    pub const fn focused_id(&self) -> PaneId {
        self.focused
    }

    /// Borrow the focused session.
    #[must_use]
    pub fn focused(&self) -> &Session {
        &self.panes[&self.focused].session
    }

    /// Borrow the focused session mutably.
    pub fn focused_mut(&mut self) -> &mut Session {
        &mut self
            .panes
            .get_mut(&self.focused)
            .expect("focused pane")
            .session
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
        // Focusing a pane on another tab switches to that tab.
        if !self.follow.contains_key(&id)
            && let Some(index) = self.tab_index_of_pane(id)
        {
            self.set_active_tab(index);
            self.tabs[index].focused = id;
        }
        self.focused = id;
        true
    }

    /// Split the focused tiled pane, inserting `session` as the new leaf.
    ///
    /// Returns `None` when focus is on a float (Partty refuses to split floats)
    /// or the focused leaf cannot be found.
    pub fn new_split(&mut self, direction: SplitDirection, session: Session) -> Option<PaneId> {
        let direction = split_direction(direction, self.focused_slot_aspect());
        self.insert_split_at(
            self.active_tab,
            self.focused,
            direction,
            Box::new(session),
            true,
        )
        .ok()
        .map(|split| split.pane)
    }

    /// Resolve `Auto` and preview the new pane's grid before spawning its PTY.
    pub(crate) fn preview_split(
        &self,
        direction: SplitDirection,
        content: RectPx,
    ) -> Option<(Direction, RectPx)> {
        if self.is_floating(self.focused) {
            return None;
        }
        let tab = self.tabs.get(self.active_tab)?;
        let at = tab.tree.locate(&self.focused)?;
        let dir = split_direction(direction, self.focused_slot_aspect());
        let new_id = PaneId(self.next_pane_id);
        let tree = tab.tree.split(at, dir, 0.5, &SplitTree::new(new_id));
        let tiled = prune_floating(&tree, &self.floating_ids_for_tab(tab));
        let handle = tiled.locate(&new_id)?;
        Some((
            dir,
            content.tile(tiled.spatial().slots[handle.idx()], self.gap),
        ))
    }

    pub(crate) fn insert_split_at(
        &mut self,
        index: usize,
        source: PaneId,
        dir: Direction,
        session: Box<Session>,
        activate: bool,
    ) -> Result<motion::SplitOrigin, Box<Session>> {
        if self.is_floating(source) {
            return Err(session);
        }
        let Some(at) = self
            .tabs
            .get(index)
            .and_then(|tab| tab.tree.locate(&source))
        else {
            return Err(session);
        };
        let new_id = self.alloc_pane(*session);
        let tab = &mut self.tabs[index];
        // `split` clears zoom.
        let insert = SplitTree::new(new_id);
        tab.tree = tab.tree.split(at, dir, 0.5, &insert);
        if activate {
            tab.focused = new_id;
            self.focused = new_id;
        }
        Ok(motion::SplitOrigin {
            pane: new_id,
            source,
            direction: dir,
        })
    }

    /// Create a new floating pane grafted beside a tiled anchor.
    pub fn new_floating_pane(&mut self, session: Session) -> Option<PaneId> {
        self.insert_float_at(self.active_tab, self.focused, Box::new(session), true)
            .ok()
    }

    const ACTION_FLOAT: FloatingState = FloatingState {
        x: 0.14,
        y: 0.16,
        width: 0.72,
        height: 0.68,
        z: 0,
        follow: false,
    };

    pub(crate) fn action_bounds(content: RectPx) -> RectPx {
        Self::ACTION_FLOAT.to_rect(content)
    }

    pub(crate) fn float_bounds(&self, content: RectPx) -> RectPx {
        let tab = &self.tabs[self.active_tab];
        FloatingState::cascade(tab.floating.values().chain(self.follow.values())).to_rect(content)
    }

    pub(crate) fn insert_float_at(
        &mut self,
        index: usize,
        source: PaneId,
        session: Box<Session>,
        activate: bool,
    ) -> Result<PaneId, Box<Session>> {
        if !self.panes.contains_key(&source) {
            return Err(session);
        }
        let Some(tab) = self.tabs.get(index) else {
            return Err(session);
        };
        let anchor = if session.action.is_some() || self.is_floating(source) {
            first_tiled_leaf(tab, &self.follow)
        } else {
            Some(source)
        };
        let Some(at) = anchor.and_then(|id| tab.tree.locate(&id)) else {
            return Err(session);
        };
        let state = if session.action.is_some() {
            Self::ACTION_FLOAT
        } else {
            FloatingState::cascade(tab.floating.values().chain(self.follow.values()))
        };
        Ok(self.insert_float(index, at, *session, state, activate))
    }

    fn insert_float(
        &mut self,
        index: usize,
        at: Handle,
        session: Session,
        mut state: FloatingState,
        activate: bool,
    ) -> PaneId {
        let is_action = session.action.is_some();
        let new_id = self.alloc_pane(session);
        state.z = self.alloc_z();
        let tab = &mut self.tabs[index];
        let zoomed = if is_action {
            tab.tree
                .zoomed()
                .and_then(|handle| tab.tree.view(handle))
                .copied()
        } else {
            None
        };
        let insert = SplitTree::new(new_id);
        tab.tree = tab.tree.split(at, Direction::Right, 0.5, &insert);
        if let Some(zoomed) = zoomed {
            tab.tree.zoom(tab.tree.locate(&zoomed));
        }
        tab.floating.insert(new_id, state);
        if activate {
            tab.focused = new_id;
            self.focused = new_id;
        }
        new_id
    }

    /// Toggle floating for the focused pane. Refuses to float the last tiled
    /// pane on the tab.
    pub fn toggle_float(&mut self) -> bool {
        if self.focused().action.is_some() {
            return false;
        }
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
                self.set_active_tab(index);
                self.tabs[index].focused = id;
                self.focused = id;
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
        let mut state = FloatingState::cascade(tab.floating.values().chain(self.follow.values()));
        state.z = z;
        tab.floating.insert(id, state);
        tab.focused = id;
        self.focused = id;
        true
    }

    /// Toggle follow on the focused floating pane.
    pub fn toggle_float_follow(&mut self) -> bool {
        if self.focused().action.is_some() {
            return false;
        }
        let id = self.focused;
        if let Some(mut state) = self.follow.remove(&id) {
            state.follow = false;
            if let Some(index) = self.tab_index_of_pane(id) {
                self.tabs[index].floating.insert(id, state);
                self.set_active_tab(index);
                self.tabs[index].focused = id;
                self.focused = id;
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
        self.follow.insert(id, state);
        // Remember a tiled focus for this tab so switching away is sensible.
        if let Some(fallback) = first_tiled_leaf(tab, &self.follow) {
            tab.focused = fallback;
        }
        self.focused = id;
        true
    }

    /// Cycle visible panes, or move focus to a spatial neighbor in `window`.
    pub fn goto_split(&mut self, direction: SplitFocusDirection, window: RectPx) -> bool {
        self.split_focus_target(direction, window)
            .is_some_and(|id| self.focus(id))
    }

    pub(crate) fn split_focus_target(
        &self,
        direction: SplitFocusDirection,
        window: RectPx,
    ) -> Option<PaneId> {
        let tab = &self.tabs[self.active_tab];
        if matches!(
            direction,
            SplitFocusDirection::Previous | SplitFocusDirection::Next
        ) {
            let mut visible: Vec<_> = tab
                .tree
                .iter()
                .filter(|&(handle, id)| {
                    tab.tree.zoomed().is_none_or(|zoomed| zoomed == handle)
                        && !self.is_floating(*id)
                })
                .map(|(_, &id)| id)
                .collect();
            for floats in [&tab.floating, &self.follow] {
                visible.extend(floats_in_draw_order(floats).into_iter().map(|(id, _)| id));
            }
            return cycle_target(
                &visible,
                self.focused,
                direction == SplitFocusDirection::Previous,
            );
        }

        let direction = match direction {
            SplitFocusDirection::Previous | SplitFocusDirection::Next => unreachable!(),
            SplitFocusDirection::Up => Direction::Up,
            SplitFocusDirection::Down => Direction::Down,
            SplitFocusDirection::Left => Direction::Left,
            SplitFocusDirection::Right => Direction::Right,
        };
        if !tab.floating.is_empty() || !self.follow.is_empty() {
            let layout = self.layout(window, false);
            return layout.focus_neighbor(self.focused, direction);
        }
        if tab.tree.zoomed().is_some() {
            return None;
        }
        tab.tree
            .locate(&self.focused)
            .and_then(|from| tab.tree.goto(from, Goto::Spatial(direction)))
            .and_then(|handle| tab.tree.view(handle).copied())
    }

    /// Whether a visible tiled neighbor exists in the requested direction.
    pub(crate) fn can_swap_split(&self, direction: SplitResizeDirection) -> bool {
        self.swap_split_handles(direction).is_some()
    }

    pub(crate) fn swap_split(&mut self, direction: SplitResizeDirection) -> bool {
        let Some((from, to)) = self.swap_split_handles(direction) else {
            return false;
        };
        let tab = &mut self.tabs[self.active_tab];
        tab.tree = tab.tree.swap(from, to);
        true
    }

    fn swap_split_handles(&self, direction: SplitResizeDirection) -> Option<(Handle, Handle)> {
        let tab = &self.tabs[self.active_tab];
        if self.is_floating(self.focused) || tab.tree.zoomed().is_some() {
            return None;
        }
        let tiled = prune_floating(&tab.tree, &self.floating_ids_for_tab(tab));
        let from = tiled.locate(&self.focused)?;
        let direction = match direction {
            SplitResizeDirection::Up => Direction::Up,
            SplitResizeDirection::Down => Direction::Down,
            SplitResizeDirection::Left => Direction::Left,
            SplitResizeDirection::Right => Direction::Right,
        };
        let to = tiled.view(tiled.spatial_neighbor(from, direction)?)?;
        Some((tab.tree.locate(&self.focused)?, tab.tree.locate(to)?))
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

    /// Resize the focused pane, split or floating.
    ///
    /// Tiled panes move the nearest matching split boundary. Floating panes
    /// move a single edge by the same amount and keep the opposite edge
    /// anchored: `right`/`down` grow, `left`/`up` shrink.
    pub fn resize_split(&mut self, param: SplitResizeParameter) -> bool {
        let delta = resize_delta(param);
        let id = self.focused;
        if let Some(state) = self.follow.get_mut(&id) {
            return resize_floating(state, param.0, delta);
        }
        if let Some(tab) = self.tabs.get_mut(self.active_tab)
            && let Some(state) = tab.floating.get_mut(&id)
        {
            return resize_floating(state, param.0, delta);
        }
        let tab = &self.tabs[self.active_tab];
        if tab.tree.zoomed().is_some() {
            return false;
        }
        let (layout, signed_delta) = match param.0 {
            SplitResizeDirection::Left => (Layout::Horizontal, -delta),
            SplitResizeDirection::Right => (Layout::Horizontal, delta),
            SplitResizeDirection::Up => (Layout::Vertical, -delta),
            SplitResizeDirection::Down => (Layout::Vertical, delta),
        };
        let floating = self.floating_ids_for_tab(tab);
        let Some(tree) = resize_tiled(&tab.tree, &floating, id, layout, signed_delta) else {
            return false;
        };
        self.tabs[self.active_tab].tree = tree;
        true
    }

    /// Open a new tab containing `session`.
    pub fn new_tab(&mut self, session: Session, after_current: bool) -> PaneId {
        let insert_at = if after_current {
            self.active_tab + 1
        } else {
            self.tabs.len()
        };
        self.new_tab_at(session, insert_at, true)
    }

    pub(crate) fn new_tab_at(
        &mut self,
        session: Session,
        insert_at: usize,
        activate: bool,
    ) -> PaneId {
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
        self.tabs.insert(insert_at, tab);
        if insert_at <= self.active_tab {
            self.active_tab += 1;
        }
        if activate {
            self.set_active_tab(insert_at);
            self.focused = new_id;
        }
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
        self.set_active_tab(index)
    }

    /// Activate the next tab.
    pub fn next_tab(&mut self) -> bool {
        if self.tabs.len() <= 1 {
            return false;
        }
        let index = (self.active_tab + 1) % self.tabs.len();
        self.set_active_tab(index)
    }

    /// Index of the most recently accessed open tab other than the active one.
    pub(crate) fn last_accessed_tab_index(&self) -> Option<usize> {
        let id = self.tab_history.iter().rev().nth(1)?;
        self.tabs.iter().position(|tab| tab.id == *id)
    }

    /// Toggle back to the most recently accessed open tab.
    pub(crate) fn last_accessed_tab(&mut self) -> bool {
        self.last_accessed_tab_index()
            .is_some_and(|index| self.set_active_tab(index))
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
        self.set_active_tab(index)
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

    /// A close shortcut must leave a terminal in the grid. A child exiting
    /// on its own goes through `close_pane_id` and may end the tab.
    pub(crate) fn can_close_surface(&self) -> bool {
        let tab = &self.tabs[self.active_tab];
        self.is_floating(self.focused)
            || !self.last_tile(tab, self.focused)
            || self.replacement_float(tab).is_some()
            || !self.follow.is_empty()
    }

    pub fn close_surface(&mut self) -> CloseResult {
        if !self.can_close_surface() {
            return CloseResult::Unchanged;
        }
        self.close_pane(self.focused)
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
                while let Some(index) = self.tabs.iter().position(|tab| tab.id != keep_id) {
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

    pub(crate) fn set_float_rect(&mut self, id: PaneId, rect: RectPx, content: RectPx) -> bool {
        if content.width == 0 || content.height == 0 {
            return false;
        }
        let Some(state) = self
            .follow
            .get_mut(&id)
            .or_else(|| self.tabs[self.active_tab].floating.get_mut(&id))
        else {
            return false;
        };
        let old = *state;
        let x = rect.x.saturating_sub(content.x).min(content.width - 1);
        let y = rect.y.saturating_sub(content.y).min(content.height - 1);
        state.x = x as f32 / content.width as f32;
        state.y = y as f32 / content.height as f32;
        state.width = rect.width.clamp(1, content.width - x) as f32 / content.width as f32;
        state.height = rect.height.clamp(1, content.height - y) as f32 / content.height as f32;
        *state != old
    }

    pub(crate) fn raise_float(&mut self, id: PaneId) {
        let z = self.alloc_z();
        if let Some(state) = self
            .follow
            .get_mut(&id)
            .or_else(|| self.tabs[self.active_tab].floating.get_mut(&id))
        {
            state.z = z;
        }
    }

    pub(crate) fn divider_ratios(
        &self,
        dividers: [Option<layout::Divider>; 2],
    ) -> [Option<f32>; 2] {
        dividers.map(
            |divider| match self.tabs[self.active_tab].tree.node(divider?.split)? {
                crate::datastruct::split_tree::Node::Split(split) => Some(split.ratio),
                _ => None,
            },
        )
    }

    pub(crate) fn drag_dividers(
        &mut self,
        grips: [Option<(layout::Divider, f32)>; 2],
        delta: [f64; 2],
    ) -> bool {
        use crate::datastruct::split_tree::Node;
        let tree = &mut self.tabs[self.active_tab].tree;
        let mut changed = false;
        for (divider, initial) in grips.into_iter().flatten() {
            let Some(Node::Split(split)) = tree.node(divider.split) else {
                continue;
            };
            let extent = if divider.axis == 0 {
                divider.bounds.width
            } else {
                divider.bounds.height
            };
            let ratio =
                (initial + delta[divider.axis] as f32 / extent.max(1) as f32).clamp(0.1, 0.9);
            if split.ratio != ratio {
                tree.resize_in_place(divider.split, ratio);
                changed = true;
            }
        }
        changed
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

    fn set_active_tab(&mut self, index: usize) -> bool {
        if self.active_tab == index {
            return false;
        }
        self.active_tab = index;
        self.remember_active_tab();
        if !self.follow.contains_key(&self.focused) {
            self.focused = self.tabs[index].focused;
        }
        true
    }

    fn remember_active_tab(&mut self) {
        let id = self.tabs[self.active_tab].id;
        self.tab_history.retain(|&previous| previous != id);
        self.tab_history.push(id);
    }

    fn close_tab_at(&mut self, index: usize) -> CloseResult {
        if index >= self.tabs.len() {
            return CloseResult::Unchanged;
        }
        if self.tabs.len() == 1 {
            return CloseResult::Empty;
        }
        let tab = self.tabs.remove(index);
        self.tab_history.retain(|&id| id != tab.id);
        if index == self.active_tab {
            self.active_tab = self.active_tab.min(self.tabs.len() - 1);
            self.remember_active_tab();
        } else if index < self.active_tab {
            self.active_tab -= 1;
        }
        // A follow pane still needs a tree leaf when its original tab goes
        // away, so it can later be unfollowed or become the last tile.
        let destination = &mut self.tabs[self.active_tab];
        let zoomed = destination
            .tree
            .zoomed()
            .and_then(|h| destination.tree.view(h))
            .copied();
        for (_, &id) in tab.tree.iter() {
            if self.follow.contains_key(&id) {
                destination.tree = destination.tree.split(
                    Handle::ROOT,
                    Direction::Right,
                    0.5,
                    &SplitTree::new(id),
                );
            } else {
                self.panes.remove(&id);
            }
        }
        if let Some(id) = zoomed {
            destination.tree.zoom(destination.tree.locate(&id));
        }
        if !self.panes.contains_key(&self.focused) {
            self.focused = destination.focused;
        }
        CloseResult::Closed
    }

    fn last_tile(&self, tab: &Tab, id: PaneId) -> bool {
        tab.tree
            .iter()
            .all(|(_, &other)| other == id || self.floating_state(tab, other).is_some())
    }

    /// Temporary action surfaces cannot take over the terminal grid.
    fn replacement_float(&self, tab: &Tab) -> Option<PaneId> {
        tab.floating
            .iter()
            .filter(|(id, _)| self.panes[id].session.action.is_none())
            .max_by_key(|(id, state)| (state.z, id.get()))
            .map(|(&id, _)| id)
    }

    fn close_pane(&mut self, id: PaneId) -> CloseResult {
        let Some(index) = self.tab_index_of_pane(id) else {
            return CloseResult::Unchanged;
        };

        if self.follow.remove(&id).is_some() {
            let tree = &mut self.tabs[index].tree;
            *tree = tree.remove(tree.locate(&id).unwrap());
            self.panes.remove(&id);
            if self.focused == id {
                self.focused = self.tabs[self.active_tab].focused;
            }
            return CloseResult::Closed;
        }

        let tab = &self.tabs[index];
        if !tab.floating.contains_key(&id) && self.last_tile(tab, id) {
            if let Some(replacement) = self.replacement_float(tab) {
                self.tabs[index].floating.remove(&replacement);
            } else if self.tabs.len() == 1
                && let Some((&replacement, _)) = self
                    .follow
                    .iter()
                    .max_by_key(|(id, state)| (state.z, id.get()))
            {
                self.follow.remove(&replacement);
            } else {
                return self.close_tab_at(index);
            }
        }

        let action_origin = self
            .session(id)
            .and_then(|session| session.action.as_ref())
            .map(|action| action.origin);
        let tab = &self.tabs[index];
        let next = if tab.focused == id {
            action_origin
                .filter(|origin| tab.tree.locate(origin).is_some())
                .or_else(|| self.close_neighbor(tab, id))
        } else {
            None
        };
        let tab = &mut self.tabs[index];
        tab.floating.remove(&id);
        if let Some(handle) = tab.tree.locate(&id) {
            tab.tree = tab.tree.remove(handle);
        }
        self.panes.remove(&id);
        if let Some(next) = next {
            tab.focused = next;
        }
        if self.focused == id {
            let focused = tab.focused;
            self.set_active_tab(index);
            self.focused = focused;
        }
        CloseResult::Closed
    }

    /// Focus the branch expanding into the vacated split. Skip floating
    /// siblings, walking up to the next split with a tiled alternative.
    fn close_neighbor(&self, tab: &Tab, id: PaneId) -> Option<PaneId> {
        let mut floating = self.floating_ids_for_tab(tab);
        floating.remove(&id);
        let tree = prune_floating(&tab.tree, &floating);
        let target = tree.locate(&id)?;
        fn sibling(tree: &SplitTree<PaneId>, at: Handle, target: Handle) -> Option<Handle> {
            let crate::datastruct::split_tree::Node::Split(split) = tree.node(at)? else {
                return None;
            };
            if split.left == target {
                Some(split.right)
            } else if split.right == target {
                Some(split.left)
            } else {
                sibling(tree, split.left, target).or_else(|| sibling(tree, split.right, target))
            }
        }
        first_leaf_at(&tree, sibling(&tree, Handle::ROOT, target)?)
    }

    fn alloc_pane(&mut self, session: Session) -> PaneId {
        let id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;
        self.panes.insert(id, Pane { id, session });
        id
    }

    const fn alloc_z(&mut self) -> u32 {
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

/// Minimum floating pane width as a fraction of the content area.
///
/// Partty enforces 220x160 pixels; normalized Teal geometry approximates that
/// with a floor so keyboard resizing cannot collapse a float.
const FLOAT_MIN_WIDTH: f32 = 0.1;

/// Minimum floating pane height as a fraction of the content area.
const FLOAT_MIN_HEIGHT: f32 = 0.1;

/// Fraction of the content area to move per resize action.
///
/// Ghostty expresses `resize_split` amounts in pixels. Teal has no window size
/// in the workspace, so the amount is treated as pixels against a 1000-unit
/// content dimension, matching the tiled approximation.
fn resize_delta(param: SplitResizeParameter) -> f32 {
    (f32::from(param.1) / 1000.0).clamp(0.01, 0.25)
}

/// Resize one floating pane, anchored at the edge opposite `direction`.
///
/// `right` grows toward the right edge and `down` grows toward the bottom;
/// `left` and `up` shrink from their edges. The opposite edge and the
/// remaining axis stay fixed. The result is clamped to the content area and
/// to the minimum floating size. Returns whether the geometry changed.
fn resize_floating(state: &mut FloatingState, direction: SplitResizeDirection, delta: f32) -> bool {
    let before = *state;
    let delta = if delta.is_finite() {
        delta.max(0.0)
    } else {
        0.0
    };
    match direction {
        SplitResizeDirection::Right => {
            let max_width = (1.0 - state.x).max(FLOAT_MIN_WIDTH);
            state.width = (state.width + delta).min(max_width);
        }
        SplitResizeDirection::Left => {
            let right = state.x + state.width;
            state.width = (state.width - delta).max(FLOAT_MIN_WIDTH);
            state.x = right - state.width;
        }
        SplitResizeDirection::Down => {
            let max_height = (1.0 - state.y).max(FLOAT_MIN_HEIGHT);
            state.height = (state.height + delta).min(max_height);
        }
        SplitResizeDirection::Up => {
            let bottom = state.y + state.height;
            state.height = (state.height - delta).max(FLOAT_MIN_HEIGHT);
            state.y = bottom - state.height;
        }
    }
    state.width = state.width.clamp(FLOAT_MIN_WIDTH, 1.0);
    state.height = state.height.clamp(FLOAT_MIN_HEIGHT, 1.0);
    state.x = state.x.clamp(0.0, 1.0 - state.width);
    state.y = state.y.clamp(0.0, 1.0 - state.height);
    *state != before
}

/// Floating panes in back-to-front stacking order, with stable id tie-breaking.
fn floats_in_draw_order(floats: &HashMap<PaneId, FloatingState>) -> Vec<(PaneId, FloatingState)> {
    let mut ordered: Vec<_> = floats.iter().map(|(&id, &state)| (id, state)).collect();
    ordered.sort_unstable_by_key(|(id, state)| (state.z, id.get()));
    ordered
}

fn cycle_target(visible: &[PaneId], focused: PaneId, previous: bool) -> Option<PaneId> {
    let target = match visible.iter().position(|&id| id == focused) {
        Some(index) if previous => index
            .checked_sub(1)
            .or_else(|| visible.len().checked_sub(1)),
        Some(index) => Some((index + 1) % visible.len()),
        None if previous => visible.len().checked_sub(1),
        None => Some(0),
    };
    target
        .and_then(|index| visible.get(index).copied())
        .filter(|&id| id != focused)
}

#[cfg(test)]
#[test]
fn pane_focus_cycles_and_recovers_from_hidden_focus() {
    let visible = [PaneId(1), PaneId(3), PaneId(4)];
    assert_eq!(cycle_target(&visible, PaneId(4), false), Some(PaneId(1)));
    assert_eq!(cycle_target(&visible, PaneId(1), true), Some(PaneId(4)));
    assert_eq!(cycle_target(&visible, PaneId(2), false), Some(PaneId(1)));
    assert_eq!(cycle_target(&visible[..1], PaneId(1), false), None);
    assert_eq!(cycle_target(&[], PaneId(1), true), None);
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

fn first_tiled_leaf(tab: &Tab, follow: &HashMap<PaneId, FloatingState>) -> Option<PaneId> {
    tab.tree
        .iter()
        .map(|(_, id)| *id)
        .find(|id| !tab.floating.contains_key(id) && !follow.contains_key(id))
}

fn prune_floating(tree: &SplitTree<PaneId>, floating: &HashSet<PaneId>) -> SplitTree<PaneId> {
    let mut result = tree.clone();
    while let Some(handle) = result
        .iter()
        .find_map(|(handle, id)| floating.contains(id).then_some(handle))
    {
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

fn resize_tiled(
    tree: &SplitTree<PaneId>,
    floating: &HashSet<PaneId>,
    id: PaneId,
    layout: Layout,
    delta: f32,
) -> Option<SplitTree<PaneId>> {
    let tiled = prune_floating(tree, floating);
    let from = tiled.locate(&id)?;
    let divider = find_ancestor_split(&tiled, Handle::ROOT, from, layout, None)?;
    let crate::datastruct::split_tree::Node::Split(split) = tiled.node(divider)? else {
        return None;
    };
    let original = original_divider(tree, &tiled, *split)?;
    let slot = tiled.spatial().slots[divider.idx()];
    let scale = if layout == Layout::Horizontal {
        slot.width
    } else {
        slot.height
    };
    if scale <= 0.0 {
        return None;
    }
    let ratio = (split.ratio + delta / scale).clamp(0.1, 0.9);
    if ratio == split.ratio {
        return None;
    }
    let mut result = tree.clone();
    result.resize_in_place(original, ratio);
    Some(result)
}

fn original_divider(
    tree: &SplitTree<PaneId>,
    tiled: &SplitTree<PaneId>,
    split: crate::datastruct::split_tree::Split,
) -> Option<Handle> {
    let left = first_leaf_at(tiled, split.left)?;
    let right = first_leaf_at(tiled, split.right)?;
    common_ancestor(
        tree,
        tree.locate(&left)?,
        tree.locate(&right)?,
        Handle::ROOT,
    )
}

fn first_leaf_at(tree: &SplitTree<PaneId>, at: Handle) -> Option<PaneId> {
    use crate::datastruct::split_tree::Node;
    match tree.node(at)? {
        Node::Leaf(id) => Some(*id),
        Node::Split(split) => first_leaf_at(tree, split.left),
    }
}

fn common_ancestor(tree: &SplitTree<PaneId>, a: Handle, b: Handle, at: Handle) -> Option<Handle> {
    use crate::datastruct::split_tree::Node;
    fn search(tree: &SplitTree<PaneId>, a: Handle, b: Handle, at: Handle) -> (u8, Option<Handle>) {
        if at == a || at == b {
            return (1, None);
        }
        let Some(Node::Split(split)) = tree.node(at) else {
            return (0, None);
        };
        let (left_count, left) = search(tree, a, b, split.left);
        let (right_count, right) = search(tree, a, b, split.right);
        let count = left_count + right_count;
        (count, left.or(right).or_else(|| (count == 2).then_some(at)))
    }
    search(tree, a, b, at).1
}

fn find_ancestor_split(
    tree: &SplitTree<PaneId>,
    current: Handle,
    target: Handle,
    layout: Layout,
    best: Option<Handle>,
) -> Option<Handle> {
    if current == target {
        return best;
    }
    match tree.node(current)? {
        crate::datastruct::split_tree::Node::Leaf(_) => None,
        crate::datastruct::split_tree::Node::Split(split) => {
            let next_best = if split.layout == layout {
                Some(current)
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

    fn shell() -> Session {
        let (sender, _) = std::sync::mpsc::channel();
        let command = if cfg!(windows) {
            vec!["cmd.exe".into(), "/d".into(), "/q".into()]
        } else {
            vec!["/bin/sh".into()]
        };
        Session::spawn_headless(80, 24, sender, &Default::default(), Some(&command)).unwrap()
    }

    #[test]
    fn gap_matches_split_preview_and_keeps_dividers_draggable() {
        let mut workspace = Workspace::new(shell());
        workspace.gap = 9;
        let bounds = RectPx::content(801, 600, workspace.gap);
        let (_, preview) = workspace
            .preview_split(SplitDirection::Right, bounds)
            .unwrap();
        let right = workspace.new_split(SplitDirection::Right, shell()).unwrap();
        let layout = workspace.layout(bounds, false);
        let rect = |id| layout.panes.iter().find(|pane| pane.id == id).unwrap().rect;
        let left = rect(PaneId::FIRST);
        assert_eq!(rect(right), preview);
        assert_eq!(preview.x - (left.x + left.width), 9);
        assert_eq!(preview.x + preview.width, 801 - 9);
        assert_eq!((left.x, left.y, left.height), (9, 9, 600 - 18));
        assert_eq!(workspace.pane_at(&layout, 8, 20), None);
        assert_eq!(workspace.pane_at(&layout, 401, 20), None);
        assert!(layout.dividers_at([401.0, 20.0], 4.0)[0].is_some());
        assert_eq!(workspace.pane_at(&layout, preview.x, 20), Some(right));
        workspace.gap = u32::MAX;
        assert!(
            workspace
                .layout(bounds, false)
                .panes
                .iter()
                .all(|pane| pane.rect.width == 1)
        );
        workspace.toggle_split_zoom();
        assert_eq!(workspace.layout(bounds, false).panes[0].rect, bounds);
    }

    #[test]
    fn close_shortcut_preserves_the_last_tile_but_shell_exit_can_end_it() {
        let mut workspace = Workspace::new(shell());
        assert!(!workspace.can_close_surface());
        assert_eq!(workspace.close_surface(), CloseResult::Unchanged);
        assert_eq!(workspace.focused_id(), PaneId::FIRST);
        let second = workspace.new_tab(shell(), true);
        assert_eq!(workspace.close_surface(), CloseResult::Unchanged);
        assert_eq!(workspace.close_pane_id(second), CloseResult::Closed);
        assert_eq!(workspace.focused_id(), PaneId::FIRST);
        assert_eq!(workspace.close_pane_id(PaneId::FIRST), CloseResult::Empty);
    }

    #[test]
    fn last_tile_is_replaced_by_the_topmost_local_float() {
        let mut workspace = Workspace::new(shell());
        let first = workspace.new_floating_pane(shell()).unwrap();
        let second = workspace.new_floating_pane(shell()).unwrap();
        workspace.focus(PaneId::FIRST);
        assert!(workspace.can_close_surface());
        assert_eq!(workspace.close_surface(), CloseResult::Closed);
        assert_eq!(workspace.focused_id(), second);
        assert!(!workspace.is_floating(second));
        assert!(workspace.is_floating(first));
        assert_eq!(workspace.close_pane_id(second), CloseResult::Closed);
        assert_eq!(workspace.focused_id(), first);
        assert!(!workspace.is_floating(first));
        assert_eq!(workspace.close_surface(), CloseResult::Unchanged);
    }

    #[test]
    fn follow_survives_its_tab_then_replaces_the_last_tile() {
        let mut workspace = Workspace::new(shell());
        let follow = workspace.new_floating_pane(shell()).unwrap();
        assert!(workspace.toggle_float_follow());
        let next = workspace.new_tab(shell(), true);
        workspace.focus(PaneId::FIRST);
        assert_eq!(workspace.close_surface(), CloseResult::Closed);
        assert_eq!(workspace.tab_count(), 1);
        assert_eq!(workspace.focused_id(), next);
        assert!(workspace.follow.contains_key(&follow));
        assert_eq!(workspace.tab_index_of_pane(follow), Some(0));
        assert_eq!(workspace.close_surface(), CloseResult::Closed);
        assert_eq!(workspace.focused_id(), follow);
        assert!(!workspace.is_floating(follow));
        assert_eq!(workspace.tabs[0].tree.view(Handle::ROOT), Some(&follow));
        assert_eq!(workspace.close_surface(), CloseResult::Unchanged);
    }

    #[test]
    fn local_float_takes_priority_over_a_follow_from_another_tab() {
        let mut workspace = Workspace::new(shell());
        let follow = workspace.new_floating_pane(shell()).unwrap();
        assert!(workspace.toggle_float_follow());
        let tile = workspace.new_tab(shell(), true);
        let local = workspace.new_floating_pane(shell()).unwrap();
        workspace.focus(tile);
        assert_eq!(workspace.close_surface(), CloseResult::Closed);
        assert_eq!(workspace.focused_id(), local);
        assert_eq!(workspace.tab_count(), 2);
        assert!(workspace.follow.contains_key(&follow));
        assert_eq!(workspace.close_pane_id(local), CloseResult::Closed);
        assert_eq!(workspace.focused_id(), PaneId::FIRST);
        assert_eq!(workspace.tab_count(), 1);
        workspace.focus(follow);
        assert!(workspace.toggle_float_follow());
        assert!(workspace.tabs[0].floating.contains_key(&follow));
    }

    #[test]
    fn closing_a_follow_restores_tiled_focus_even_when_it_was_the_first_leaf() {
        let mut workspace = Workspace::new(shell());
        let tile = workspace.new_split(SplitDirection::Right, shell()).unwrap();
        workspace.focus(PaneId::FIRST);
        assert!(workspace.toggle_float());
        assert!(workspace.toggle_float_follow());
        assert_eq!(workspace.close_surface(), CloseResult::Closed);
        assert_eq!(workspace.focused_id(), tile);
        assert_eq!(workspace.close_surface(), CloseResult::Unchanged);
    }

    #[test]
    fn closing_nested_splits_retraces_the_visible_tree() {
        let mut workspace = Workspace::new(shell());
        let right = workspace.new_split(SplitDirection::Right, shell()).unwrap();
        let lower = workspace.new_split(SplitDirection::Down, shell()).unwrap();
        let float = workspace.new_floating_pane(shell()).unwrap();
        workspace.focus(lower);
        let left = workspace.new_split(SplitDirection::Left, shell()).unwrap();
        assert_eq!(workspace.focused_id(), left);
        workspace.close_surface();
        assert_eq!(workspace.focused_id(), lower);
        workspace.close_pane_id(lower);
        assert_eq!(workspace.focused_id(), right);
        workspace.close_surface();
        assert_eq!(workspace.focused_id(), PaneId::FIRST);
        assert!(workspace.is_floating(float));
    }

    #[test]
    fn prune_removes_floating_leaves() {
        let a = PaneId(1);
        let b = PaneId(2);
        let tree = SplitTree::new(a).split(Handle::ROOT, Direction::Right, 0.5, &SplitTree::new(b));
        let mut floating = HashSet::new();
        floating.insert(b);
        let tiled = prune_floating(&tree, &floating);
        assert_eq!(tiled.iter().count(), 1);
        assert_eq!(tiled.view(Handle::ROOT), Some(&a));
    }

    #[test]
    fn tiled_resize_moves_visible_divider_by_the_delta_not_its_ratio() {
        let a = PaneId(1);
        let b = PaneId(2);
        let floating = PaneId(3);
        let tree = SplitTree::new(a).split(Handle::ROOT, Direction::Right, 0.5, &SplitTree::new(b));
        let tree = tree.split(
            tree.locate(&a).unwrap(),
            Direction::Down,
            0.5,
            &SplitTree::new(floating),
        );
        let floats = HashSet::from([floating]);
        let result = resize_tiled(&tree, &floats, a, Layout::Horizontal, -0.025).unwrap();
        let tiled = prune_floating(&result, &floats);
        assert!(
            (tiled.spatial().slots[tiled.locate(&a).unwrap().idx()].width - 0.475).abs() < 1e-6
        );
        assert!(result.locate(&floating).is_some());
        assert!(resize_tiled(&tree, &floats, a, Layout::Vertical, 0.025).is_none());
    }

    #[test]
    fn auto_split_picks_direction_from_aspect() {
        assert_eq!(split_direction(SplitDirection::Auto, 2.0), Direction::Right);
        assert_eq!(split_direction(SplitDirection::Auto, 0.5), Direction::Down);
        assert_eq!(split_direction(SplitDirection::Left, 2.0), Direction::Left);
    }

    fn floating(x: f32, y: f32, width: f32, height: f32) -> FloatingState {
        FloatingState {
            x,
            y,
            width,
            height,
            z: 1,
            follow: false,
        }
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-5,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn floating_cascade_uses_the_first_vacant_position() {
        let center = FloatingState::centered();
        let moved = floating(0.02, 0.8, 0.48, 0.2);
        assert_eq!(FloatingState::cascade([&moved].into_iter()), center);

        let second = FloatingState::cascade([&center, &moved].into_iter());
        assert_close(second.x, 0.30);
        assert_close(second.y, 0.30);

        let third = FloatingState::cascade([&center, &moved, &second].into_iter());
        assert_close(third.x, 0.34);
        assert_close(third.y, 0.34);
        assert_eq!(
            FloatingState::cascade([&center, &third].into_iter()),
            second
        );
        assert_eq!(
            FloatingState::cascade([&second, &third].into_iter()),
            center
        );
    }

    #[test]
    fn floating_resize_right_grows_with_left_edge_anchored() {
        let mut state = floating(0.2, 0.3, 0.4, 0.3);
        assert!(resize_floating(
            &mut state,
            SplitResizeDirection::Right,
            0.05
        ));
        assert_close(state.x, 0.2);
        assert_close(state.y, 0.3);
        assert_close(state.width, 0.45);
        assert_close(state.height, 0.3);
    }

    #[test]
    fn floating_resize_left_shrinks_with_right_edge_anchored() {
        let mut state = floating(0.2, 0.3, 0.4, 0.3);
        let right = state.x + state.width;
        assert!(resize_floating(
            &mut state,
            SplitResizeDirection::Left,
            0.05
        ));
        assert_close(state.x, 0.25);
        assert_close(state.y, 0.3);
        assert_close(state.width, 0.35);
        assert_close(state.x + state.width, right);
        assert_close(state.height, 0.3);
    }

    #[test]
    fn floating_resize_down_grows_with_top_edge_anchored() {
        let mut state = floating(0.2, 0.3, 0.4, 0.2);
        assert!(resize_floating(
            &mut state,
            SplitResizeDirection::Down,
            0.05
        ));
        assert_close(state.x, 0.2);
        assert_close(state.y, 0.3);
        assert_close(state.width, 0.4);
        assert_close(state.height, 0.25);
    }

    #[test]
    fn floating_resize_up_shrinks_with_bottom_edge_anchored() {
        let mut state = floating(0.2, 0.3, 0.4, 0.2);
        let bottom = state.y + state.height;
        assert!(resize_floating(&mut state, SplitResizeDirection::Up, 0.05));
        assert_close(state.x, 0.2);
        assert_close(state.y, 0.35);
        assert_close(state.width, 0.4);
        assert_close(state.height, 0.15);
        assert_close(state.y + state.height, bottom);
    }

    #[test]
    fn floating_resize_clamps_to_content_bounds() {
        let mut state = floating(0.7, 0.8, 0.25, 0.15);
        for _ in 0..8 {
            resize_floating(&mut state, SplitResizeDirection::Right, 0.25);
            resize_floating(&mut state, SplitResizeDirection::Down, 0.25);
        }
        assert_close(state.x, 0.7);
        assert_close(state.y, 0.8);
        assert_close(state.x + state.width, 1.0);
        assert_close(state.y + state.height, 1.0);
    }

    #[test]
    fn floating_resize_clamps_to_minimum_size() {
        let mut state = floating(0.2, 0.2, 0.3, 0.2);
        let right = state.x + state.width;
        let bottom = state.y + state.height;
        for _ in 0..8 {
            resize_floating(&mut state, SplitResizeDirection::Left, 0.25);
            resize_floating(&mut state, SplitResizeDirection::Up, 0.25);
        }
        assert_close(state.width, FLOAT_MIN_WIDTH);
        assert_close(state.height, FLOAT_MIN_HEIGHT);
        assert_close(state.x + state.width, right);
        assert_close(state.y + state.height, bottom);
        assert!(state.x >= 0.0);
        assert!(state.y >= 0.0);
    }

    #[test]
    fn floating_resize_reports_no_change_at_bounds() {
        let mut state = floating(0.9, 0.9, FLOAT_MIN_WIDTH, FLOAT_MIN_HEIGHT);
        assert!(!resize_floating(
            &mut state,
            SplitResizeDirection::Left,
            0.05
        ));
        assert!(!resize_floating(&mut state, SplitResizeDirection::Up, 0.05));
        assert_close(state.width, FLOAT_MIN_WIDTH);
        assert_close(state.height, FLOAT_MIN_HEIGHT);
    }

    #[test]
    fn resize_delta_reuses_action_amount() {
        assert_close(
            resize_delta(SplitResizeParameter(SplitResizeDirection::Right, 20)),
            0.02,
        );
        assert_close(
            resize_delta(SplitResizeParameter(SplitResizeDirection::Right, 0)),
            0.01,
        );
        assert_close(
            resize_delta(SplitResizeParameter(SplitResizeDirection::Right, 500)),
            0.25,
        );
    }
}
