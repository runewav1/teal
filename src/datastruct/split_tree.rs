//! Split tree for pane layouts.
//!
//! This is a port of `src/datastruct/split_tree.zig`. A tree is either empty,
//! a single leaf (one pane), or a split between two subtrees. Operations return
//! a new tree so a window can keep layout history for undo/redo; the one
//! exception is [`SplitTree::resize_in_place`], used while dragging a divider.
//!
//! # Divergence from Ghostty
//!
//! - Views are owned values and are cloned on tree operations, replacing
//!   upstream's `ref`/`unref` protocol. Use a cheap handle (`PaneId`,
//!   `Arc<Pane>`) as the view type.
//! - Ratios are `f32` instead of `f16`.
//! - Allocation is infallible from the caller's point of view. A tree that
//!   would overflow the 16-bit handle space panics instead of returning
//!   `error.OutOfMemory`.
//! - The ASCII diagram formatter and GObject boxed-type support are not
//!   ported. [`SplitTree::format_text`] covers debugging.
//! - The tree does not render or store pixel sizes. Use
//!   [`SplitTree::spatial`] to get normalized pane rectangles, then scale them
//!   by the terminal viewport.

use std::fmt::Write as _;

/// A handle into the tree's node array.
///
/// The root is always handle zero. Handles are indexes and are invalidated by
/// operations that return a new tree; use the new tree's handles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Handle(u16);

impl Handle {
    /// The root node.
    pub const ROOT: Self = Self(0);

    /// The index into the node array.
    #[must_use]
    pub fn idx(self) -> usize {
        usize::from(self.0)
    }

    /// Build a handle from an index, guarding the 16-bit handle space.
    pub(crate) fn from_idx(idx: usize) -> Self {
        assert!(idx <= usize::from(u16::MAX), "split tree handle overflow");
        Self(idx as u16)
    }

    fn offset(self, amount: usize) -> Self {
        Self::from_idx(self.idx() + amount)
    }
}

/// How a split divides space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layout {
    /// Left and right.
    Horizontal,
    /// Top and bottom.
    Vertical,
}

/// Where a new split is inserted relative to an existing node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Insert to the left.
    Left,
    /// Insert to the right.
    Right,
    /// Insert above.
    Up,
    /// Insert below.
    Down,
}

/// One split node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Split {
    /// Whether this split is left/right or top/bottom.
    pub layout: Layout,
    /// Fraction of the space occupied by the left/top subtree.
    pub ratio: f32,
    /// Left or top subtree.
    pub left: Handle,
    /// Right or bottom subtree.
    pub right: Handle,
}

/// A node in the tree.
#[derive(Debug, Clone, PartialEq)]
pub enum Node<V> {
    /// A pane.
    Leaf(V),
    /// A division between two subtrees.
    Split(Split),
}

/// A normalized rectangle in the spatial representation.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Slot {
    /// Left edge, `0..=1`.
    pub x: f32,
    /// Top edge, `0..=1`.
    pub y: f32,
    /// Width, `0..=1`.
    pub width: f32,
    /// Height, `0..=1`.
    pub height: f32,
}

impl Slot {
    /// Right edge.
    #[must_use]
    pub fn max_x(self) -> f32 {
        self.x + self.width
    }

    /// Bottom edge.
    #[must_use]
    pub fn max_y(self) -> f32 {
        self.y + self.height
    }
}

/// The normalized layout of every node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Spatial {
    /// Slots indexed by [`Handle::idx`].
    pub slots: Vec<Slot>,
}

impl Spatial {
    /// The slot for a handle.
    #[must_use]
    pub fn slot(&self, handle: Handle) -> Option<&Slot> {
        self.slots.get(handle.idx())
    }
}

/// A navigation request for [`SplitTree::goto`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Goto {
    /// Previous leaf in in-order traversal.
    Previous,
    /// Next leaf in in-order traversal.
    Next,
    /// Previous leaf, wrapping to the last.
    PreviousWrapped,
    /// Next leaf, wrapping to the first.
    NextWrapped,
    /// Closest leaf visually in the given direction, wrapping.
    Spatial(Direction),
}

/// Side used by [`SplitTree::deepest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Follow left children.
    Left,
    /// Follow right children.
    Right,
}

#[derive(Debug, Clone, Copy)]
enum Backtrack {
    DeadEnd,
    Ascend,
    Found(Handle),
}

/// A tree of panes.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitTree<V> {
    nodes: Vec<Node<V>>,
    zoomed: Option<Handle>,
}

impl<V> Default for SplitTree<V> {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            zoomed: None,
        }
    }
}

impl<V> SplitTree<V> {
    /// An empty tree.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// True when the tree has no panes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// True when the root is a split, meaning there is more than one pane.
    #[must_use]
    pub fn is_split(&self) -> bool {
        matches!(self.nodes.first(), Some(Node::Split(_)))
    }

    /// Number of nodes, including split nodes.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.nodes.len()
    }

    /// The zoomed node, if any.
    #[must_use]
    pub const fn zoomed(&self) -> Option<Handle> {
        self.zoomed
    }

    /// Get a node.
    #[must_use]
    pub fn node(&self, handle: Handle) -> Option<&Node<V>> {
        self.nodes.get(handle.idx())
    }

    /// Get the pane for a leaf handle.
    #[must_use]
    pub fn view(&self, handle: Handle) -> Option<&V> {
        match self.node(handle)? {
            Node::Leaf(view) => Some(view),
            Node::Split(_) => None,
        }
    }

    /// Iterate every pane in node order.
    pub fn iter(&self) -> ViewIter<'_, V> {
        ViewIter {
            nodes: &self.nodes,
            index: 0,
        }
    }

    /// Change the zoomed node.
    ///
    /// Panics if the handle is not in this tree.
    pub fn zoom(&mut self, handle: Option<Handle>) {
        if let Some(handle) = handle {
            assert!(handle.idx() < self.nodes.len(), "invalid split tree handle");
        }
        self.zoomed = handle;
    }

    /// The deepest leaf below `from` on the given side.
    ///
    /// `from` must be a valid, non-empty handle.
    #[must_use]
    pub fn deepest(&self, side: Side, from: Handle) -> Handle {
        let mut current = from;
        loop {
            match &self.nodes[current.idx()] {
                Node::Leaf(_) => return current,
                Node::Split(split) => {
                    current = match side {
                        Side::Left => split.left,
                        Side::Right => split.right,
                    };
                }
            }
        }
    }

    /// Navigate from one pane to another.
    ///
    /// `from` must be a valid handle and the tree must not be empty.
    #[must_use]
    pub fn goto(&self, from: Handle, to: Goto) -> Option<Handle> {
        assert!(from.idx() < self.nodes.len(), "invalid split tree handle");
        match to {
            Goto::Previous => self.previous(from),
            Goto::Next => self.next(from),
            Goto::PreviousWrapped => self
                .previous(from)
                .or_else(|| Some(self.deepest(Side::Right, Handle::ROOT))),
            Goto::NextWrapped => self
                .next(from)
                .or_else(|| Some(self.deepest(Side::Left, Handle::ROOT))),
            Goto::Spatial(direction) => self.nearest_wrapped(self.spatial(), from, direction),
        }
    }

    /// The closest leaf in `direction` without wrapping.
    ///
    /// Unlike [`Goto::Spatial`], which wraps to the opposite edge, this returns
    /// `None` when no leaf lies in that direction. Workspace pane swaps use it
    /// so a swap at the edge is a no-op instead of jumping across the layout.
    ///
    /// `from` must be a valid handle.
    #[must_use]
    pub fn spatial_neighbor(&self, from: Handle, direction: Direction) -> Option<Handle> {
        assert!(from.idx() < self.nodes.len(), "invalid split tree handle");
        self.nearest(self.spatial(), from, direction)
    }

    fn previous(&self, from: Handle) -> Option<Handle> {
        match self.previous_backtrack(from, Handle::ROOT) {
            Backtrack::Found(handle) => Some(handle),
            Backtrack::Ascend | Backtrack::DeadEnd => None,
        }
    }

    fn next(&self, from: Handle) -> Option<Handle> {
        match self.next_backtrack(from, Handle::ROOT) {
            Backtrack::Found(handle) => Some(handle),
            Backtrack::Ascend | Backtrack::DeadEnd => None,
        }
    }

    fn previous_backtrack(&self, from: Handle, current: Handle) -> Backtrack {
        if from == current {
            return Backtrack::Ascend;
        }

        match &self.nodes[current.idx()] {
            Node::Leaf(_) => Backtrack::DeadEnd,
            Node::Split(split) => match self.previous_backtrack(from, split.left) {
                result @ Backtrack::Found(_) => result,
                Backtrack::Ascend => Backtrack::Ascend,
                Backtrack::DeadEnd => match self.previous_backtrack(from, split.right) {
                    result @ Backtrack::Found(_) => result,
                    Backtrack::DeadEnd => Backtrack::DeadEnd,
                    Backtrack::Ascend => Backtrack::Found(self.deepest(Side::Right, split.left)),
                },
            },
        }
    }

    fn next_backtrack(&self, from: Handle, current: Handle) -> Backtrack {
        if from == current {
            return Backtrack::Ascend;
        }

        match &self.nodes[current.idx()] {
            Node::Leaf(_) => Backtrack::DeadEnd,
            Node::Split(split) => match self.next_backtrack(from, split.right) {
                result @ Backtrack::Found(_) => result,
                Backtrack::Ascend => Backtrack::Ascend,
                Backtrack::DeadEnd => match self.next_backtrack(from, split.left) {
                    result @ Backtrack::Found(_) => result,
                    Backtrack::DeadEnd => Backtrack::DeadEnd,
                    Backtrack::Ascend => Backtrack::Found(self.deepest(Side::Left, split.right)),
                },
            },
        }
    }

    fn nearest(&self, spatial: Spatial, from: Handle, direction: Direction) -> Option<Handle> {
        let target = *spatial.slots.get(from.idx())?;
        let mut result: Option<(Handle, f32)> = None;

        for (index, slot) in spatial.slots.iter().enumerate() {
            let handle = Handle::from_idx(index);
            if handle == from {
                continue;
            }
            match &self.nodes[index] {
                Node::Leaf(_) => {}
                Node::Split(_) => continue,
            }

            let in_direction = match direction {
                Direction::Left => slot.max_x() <= target.x,
                Direction::Right => slot.x >= target.max_x(),
                Direction::Up => slot.max_y() <= target.y,
                Direction::Down => slot.y >= target.max_y(),
            };
            if !in_direction {
                continue;
            }

            let dx = slot.x - target.x;
            let dy = slot.y - target.y;
            let distance = dx.hypot(dy);
            if let Some((_, best)) = result
                && distance >= best
            {
                continue;
            }
            result = Some((handle, distance));
        }

        result.map(|(handle, _)| handle)
    }

    fn nearest_wrapped(
        &self,
        spatial: Spatial,
        from: Handle,
        direction: Direction,
    ) -> Option<Handle> {
        let target = spatial.slots.get(from.idx()).copied()?;
        if let Some(handle) = self.nearest(spatial.clone(), from, direction) {
            return Some(handle);
        }

        // The grid is normalized to 1x1, so wrapping is a shift by one full
        // grid in the opposite direction.
        let mut shifted = target;
        assert!(shifted.x >= 0.0 && shifted.y >= 0.0);
        assert!(shifted.max_x() <= 1.0 && shifted.max_y() <= 1.0);
        match direction {
            Direction::Left => shifted.x += 1.0,
            Direction::Right => shifted.x -= 1.0,
            Direction::Up => shifted.y += 1.0,
            Direction::Down => shifted.y -= 1.0,
        }
        let mut result = spatial;
        result.slots[from.idx()] = shifted;
        self.nearest(result, from, direction)
    }

    /// Resize a split node in place.
    ///
    /// This is the only mutating operation and exists for live divider drags.
    /// `at` must be a split node.
    pub fn resize_in_place(&mut self, at: Handle, ratio: f32) {
        match &mut self.nodes[at.idx()] {
            Node::Split(split) => split.ratio = ratio,
            Node::Leaf(_) => panic!("resize_in_place requires a split node"),
        }
    }

    /// Compute the normalized spatial layout of every node.
    #[must_use]
    pub fn spatial(&self) -> Spatial {
        if self.nodes.is_empty() {
            return Spatial::default();
        }

        let (width, height) = self.dimensions(Handle::ROOT);
        let mut slots = vec![
            Slot {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
            };
            self.nodes.len()
        ];
        self.fill_spatial_slots(&mut slots, Handle::ROOT);

        let width = width as f32;
        let height = height as f32;
        for slot in &mut slots {
            slot.x /= width;
            slot.y /= height;
            slot.width /= width;
            slot.height /= height;
        }

        Spatial { slots }
    }

    fn fill_spatial_slots(&self, slots: &mut [Slot], current: Handle) {
        let index = current.idx();
        let slot = slots[index];
        match &self.nodes[index] {
            Node::Leaf(_) => {}
            Node::Split(split) => {
                match split.layout {
                    Layout::Horizontal => {
                        slots[split.left.idx()] = Slot {
                            x: slot.x,
                            y: slot.y,
                            width: slot.width * split.ratio,
                            height: slot.height,
                        };
                        slots[split.right.idx()] = Slot {
                            x: slot.width.mul_add(split.ratio, slot.x),
                            y: slot.y,
                            width: slot.width * (1.0 - split.ratio),
                            height: slot.height,
                        };
                    }
                    Layout::Vertical => {
                        slots[split.left.idx()] = Slot {
                            x: slot.x,
                            y: slot.y,
                            width: slot.width,
                            height: slot.height * split.ratio,
                        };
                        slots[split.right.idx()] = Slot {
                            x: slot.x,
                            y: slot.height.mul_add(split.ratio, slot.y),
                            width: slot.width,
                            height: slot.height * (1.0 - split.ratio),
                        };
                    }
                }

                self.fill_spatial_slots(slots, split.left);
                self.fill_spatial_slots(slots, split.right);
            }
        }
    }

    fn dimensions(&self, current: Handle) -> (u32, u32) {
        match &self.nodes[current.idx()] {
            Node::Leaf(_) => (1, 1),
            Node::Split(split) => {
                let left = self.dimensions(split.left);
                let right = self.dimensions(split.right);
                match split.layout {
                    Layout::Horizontal => (left.0 + right.0, left.1.max(right.1)),
                    Layout::Vertical => (left.0.max(right.0), left.1 + right.1),
                }
            }
        }
    }

    /// Format the tree as indented text.
    ///
    /// `label` supplies the pane label. Leaf lines look like `leaf: A`; split
    /// lines include the layout and two-decimal ratio.
    #[must_use]
    pub fn format_text(&self, label: impl Fn(&V) -> String) -> String {
        if self.nodes.is_empty() {
            return "empty".to_owned();
        }
        let mut out = String::new();
        self.format_text_inner(&mut out, Handle::ROOT, 0, &label);
        out
    }

    fn format_text_inner(
        &self,
        out: &mut String,
        current: Handle,
        depth: usize,
        label: &impl Fn(&V) -> String,
    ) {
        for _ in 0..depth {
            out.push_str("  ");
        }

        if self.zoomed == Some(current) {
            out.push_str("(zoomed) ");
        }

        match &self.nodes[current.idx()] {
            Node::Leaf(view) => {
                let _ = writeln!(out, "leaf: {}", label(view));
            }
            Node::Split(split) => {
                let layout = match split.layout {
                    Layout::Horizontal => "horizontal",
                    Layout::Vertical => "vertical",
                };
                let _ = writeln!(out, "split (layout: {layout}, ratio: {:.2})", split.ratio);
                self.format_text_inner(out, split.left, depth + 1, label);
                self.format_text_inner(out, split.right, depth + 1, label);
            }
        }
    }
}

impl<V: PartialEq> SplitTree<V> {
    /// Find the handle whose pane equals `view`.
    #[must_use]
    pub fn locate(&self, view: &V) -> Option<Handle> {
        self.iter()
            .find(|(_, candidate)| *candidate == view)
            .map(|(handle, _)| handle)
    }
}

impl<V: Clone> SplitTree<V> {
    /// Create a tree with one pane.
    #[must_use]
    pub fn new(view: V) -> Self {
        Self {
            nodes: vec![Node::Leaf(view)],
            zoomed: None,
        }
    }

    /// Insert `insert` next to `at`.
    ///
    /// `ratio` is the share of the split given to the left/top side. Splitting
    /// clears zoom, matching upstream.
    #[must_use]
    pub fn split(&self, at: Handle, direction: Direction, ratio: f32, insert: &Self) -> Self {
        assert!(at.idx() < self.nodes.len(), "invalid split tree handle");
        assert!(!insert.nodes.is_empty(), "cannot insert an empty tree");

        let mut nodes = Vec::with_capacity(self.nodes.len() + insert.nodes.len() + 1);
        nodes.extend(self.nodes.iter().cloned());

        let insert_base = self.nodes.len();
        for node in &insert.nodes {
            nodes.push(match node {
                Node::Leaf(view) => Node::Leaf(view.clone()),
                Node::Split(split) => Node::Split(Split {
                    layout: split.layout,
                    ratio: split.ratio,
                    left: split.left.offset(insert_base),
                    right: split.right.offset(insert_base),
                }),
            });
        }

        // Placeholder for the new split; the old `at` node moves to the end.
        nodes.push(Node::Split(Split {
            layout: Layout::Horizontal,
            ratio: 0.5,
            left: Handle::ROOT,
            right: Handle::ROOT,
        }));
        let moved = nodes.len() - 1;
        let old = nodes[at.idx()].clone();
        nodes[moved] = old;

        let (layout, left, right) = match direction {
            Direction::Left => (Layout::Horizontal, insert_base, moved),
            Direction::Right => (Layout::Horizontal, moved, insert_base),
            Direction::Up => (Layout::Vertical, insert_base, moved),
            Direction::Down => (Layout::Vertical, moved, insert_base),
        };

        nodes[at.idx()] = Node::Split(Split {
            layout,
            ratio,
            left: Handle::from_idx(left),
            right: Handle::from_idx(right),
        });

        Self {
            nodes,
            zoomed: None,
        }
    }

    /// Remove the node at `at`, collapsing its parent split.
    ///
    /// Removing the root returns an empty tree. Removing an interior split
    /// removes everything below it. Zoom is cleared unless the zoomed node
    /// survives.
    #[must_use]
    pub fn remove(&self, at: Handle) -> Self {
        assert!(at.idx() < self.nodes.len(), "invalid split tree handle");
        if at == Handle::ROOT {
            return Self::default();
        }

        let mut nodes = Vec::with_capacity(self.nodes.len());
        let mut zoomed = None;
        let count = self.remove_node(&mut nodes, &mut zoomed, Handle::ROOT, at);
        debug_assert_eq!(count, nodes.len());
        Self { nodes, zoomed }
    }

    fn remove_node(
        &self,
        new: &mut Vec<Node<V>>,
        new_zoomed: &mut Option<Handle>,
        current: Handle,
        target: Handle,
    ) -> usize {
        assert!(current != target);

        let offset = new.len();
        if self.zoomed == Some(current) {
            *new_zoomed = Some(Handle::from_idx(offset));
        }

        match &self.nodes[current.idx()] {
            Node::Leaf(view) => {
                new.push(Node::Leaf(view.clone()));
                1
            }
            Node::Split(split) => {
                if split.left == target {
                    return self.remove_node(new, new_zoomed, split.right, target);
                }
                if split.right == target {
                    return self.remove_node(new, new_zoomed, split.left, target);
                }

                new.push(Node::Split(Split {
                    layout: split.layout,
                    ratio: split.ratio,
                    left: Handle::ROOT,
                    right: Handle::ROOT,
                }));
                let left = self.remove_node(new, new_zoomed, split.left, target);
                let right = self.remove_node(new, new_zoomed, split.right, target);
                new[offset] = Node::Split(Split {
                    layout: split.layout,
                    ratio: split.ratio,
                    left: Handle::from_idx(offset + 1),
                    right: Handle::from_idx(offset + 1 + left),
                });
                left + right + 1
            }
        }
    }

    /// Exchange the pane values of two leaves.
    ///
    /// Topology, split ratios, and the zoomed handle are preserved: only the
    /// values move, so the spatial layout is unchanged. The original tree is
    /// left untouched.
    ///
    /// Panics if either handle is invalid, refers to a split node, or both
    /// handles are equal.
    #[must_use]
    pub fn swap(&self, a: Handle, b: Handle) -> Self {
        assert!(a != b, "cannot swap a split tree leaf with itself");
        self.assert_leaf(a);
        self.assert_leaf(b);

        let mut result = self.clone();
        // Both nodes are leaves, so swapping the nodes exchanges the values
        // without touching the surrounding topology.
        result.nodes.swap(a.idx(), b.idx());
        result
    }

    fn assert_leaf(&self, handle: Handle) {
        assert!(handle.idx() < self.nodes.len(), "invalid split tree handle");
        assert!(
            matches!(self.nodes[handle.idx()], Node::Leaf(_)),
            "swap requires leaf handles"
        );
    }

    /// Return a tree where every split ratio is weighted by leaf count.
    #[must_use]
    pub fn equalize(&self) -> Self {
        if self.nodes.is_empty() {
            return Self::default();
        }

        let mut nodes = self.nodes.clone();
        for node in &mut nodes {
            let ratio = match node {
                Node::Leaf(_) => continue,
                Node::Split(split) => {
                    let left_weight = self.weight(split.left, split.layout);
                    let right_weight = self.weight(split.right, split.layout);
                    left_weight as f32 / (left_weight + right_weight) as f32
                }
            };
            if let Node::Split(split) = node {
                split.ratio = ratio;
            }
        }

        Self {
            nodes,
            zoomed: self.zoomed,
        }
    }

    fn weight(&self, from: Handle, layout: Layout) -> usize {
        match &self.nodes[from.idx()] {
            Node::Leaf(_) => 1,
            Node::Split(split) => {
                if split.layout == layout {
                    self.weight(split.left, layout) + self.weight(split.right, layout)
                } else {
                    1
                }
            }
        }
    }

    /// Move the nearest matching split divider.
    ///
    /// `ratio` is a signed fraction of the whole grid, not of the split. A
    /// positive value moves the divider right/down.
    #[must_use]
    pub fn resize(&self, from: Handle, layout: Layout, ratio: f32) -> Self {
        assert!((0.0..=1.0).contains(&ratio.abs()));
        assert!(!ratio.is_nan(), "ratio must be finite");

        if self.nodes.is_empty() {
            return Self::default();
        }

        let mut result = self.clone();
        let parent = match self.find_parent_split(layout, from, Handle::ROOT) {
            Backtrack::Found(handle) => handle,
            Backtrack::DeadEnd | Backtrack::Ascend => return result,
        };

        let spatial = result.spatial();
        let scale = match layout {
            Layout::Horizontal => {
                spatial.slots[parent.idx()].width / spatial.slots[Handle::ROOT.idx()].width
            }
            Layout::Vertical => {
                spatial.slots[parent.idx()].height / spatial.slots[Handle::ROOT.idx()].height
            }
        };
        if scale == 0.0 {
            return result;
        }

        let old_ratio = match result.nodes[parent.idx()] {
            Node::Split(split) => split.ratio,
            Node::Leaf(_) => unreachable!("parent split must be a split node"),
        };
        result.resize_in_place(parent, (old_ratio + ratio / scale).clamp(0.0, 1.0));
        result
    }

    fn find_parent_split(&self, layout: Layout, from: Handle, current: Handle) -> Backtrack {
        if from == current {
            return Backtrack::Ascend;
        }
        match &self.nodes[current.idx()] {
            Node::Leaf(_) => Backtrack::DeadEnd,
            Node::Split(split) => match self.find_parent_split(layout, from, split.left) {
                result @ Backtrack::Found(_) => result,
                Backtrack::Ascend => {
                    if split.layout == layout {
                        Backtrack::Found(current)
                    } else {
                        Backtrack::Ascend
                    }
                }
                Backtrack::DeadEnd => match self.find_parent_split(layout, from, split.right) {
                    result @ Backtrack::Found(_) => result,
                    Backtrack::DeadEnd => Backtrack::DeadEnd,
                    Backtrack::Ascend => {
                        if split.layout == layout {
                            Backtrack::Found(current)
                        } else {
                            Backtrack::Ascend
                        }
                    }
                },
            },
        }
    }
}

/// Iterator over the panes in a tree.
#[derive(Debug)]
pub struct ViewIter<'a, V> {
    nodes: &'a [Node<V>],
    index: usize,
}

impl<'a, V> Iterator for ViewIter<'a, V> {
    type Item = (Handle, &'a V);

    fn next(&mut self) -> Option<Self::Item> {
        while self.index < self.nodes.len() {
            let index = self.index;
            self.index += 1;
            if let Node::Leaf(view) = &self.nodes[index] {
                return Some((Handle::from_idx(index), view));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct TestView {
        label: &'static str,
    }

    fn tree(label: &'static str) -> SplitTree<TestView> {
        SplitTree::new(TestView { label })
    }

    fn handle_of(tree: &SplitTree<TestView>, label: &'static str) -> Handle {
        tree.locate(&TestView { label })
            .unwrap_or_else(|| panic!("missing view {label}"))
    }

    fn text(tree: &SplitTree<TestView>) -> String {
        tree.format_text(|view| view.label.to_owned())
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "expected {expected}, got {actual}"
        );
    }

    // Mirrors "SplitTree: isSplit".
    #[test]
    fn is_split() {
        let empty: SplitTree<TestView> = SplitTree::default();
        assert!(!empty.is_split());

        let single = tree("A");
        assert!(!single.is_split());

        let split = single.split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        assert!(split.is_split());
    }

    // Mirrors "SplitTree: empty tree".
    #[test]
    fn empty_tree() {
        let tree: SplitTree<TestView> = SplitTree::default();
        assert_eq!(text(&tree), "empty");
        assert!(tree.spatial().slots.is_empty());
    }

    // Mirrors "SplitTree: single node".
    #[test]
    fn single_node() {
        let tree = tree("A");
        assert_eq!(text(&tree), "leaf: A\n");
        let slots = tree.spatial();
        assert_eq!(
            slots.slots[0],
            Slot {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0
            }
        );
    }

    // Mirrors "SplitTree: split horizontal" structure and traversal.
    #[test]
    fn split_horizontal() {
        let t1 = tree("A");
        let t2 = tree("B");
        let t3 = t1.split(Handle::ROOT, Direction::Right, 0.5, &t2);

        assert_eq!(
            text(&t3),
            "split (layout: horizontal, ratio: 0.50)\n  leaf: A\n  leaf: B\n"
        );

        let slots = t3.spatial();
        let a = slots.slot(handle_of(&t3, "A")).unwrap();
        let b = slots.slot(handle_of(&t3, "B")).unwrap();
        assert_close(a.x, 0.0);
        assert_close(a.width, 0.5);
        assert_close(b.x, 0.5);
        assert_close(b.width, 0.5);

        // In-order traversal: A is previous of B, B is next of A.
        let a_handle = handle_of(&t3, "A");
        let b_handle = handle_of(&t3, "B");
        assert_eq!(t3.next(a_handle), Some(b_handle));
        assert_eq!(t3.previous(b_handle), Some(a_handle));
        assert_eq!(t3.previous(a_handle), None);
        assert_eq!(t3.next(b_handle), None);

        let t4 = t3.split(handle_of(&t3, "B"), Direction::Right, 0.5, &tree("C"));
        assert_eq!(
            text(&t4),
            "split (layout: horizontal, ratio: 0.50)\n  leaf: A\n  split (layout: horizontal, ratio: 0.50)\n    leaf: B\n    leaf: C\n"
        );

        let t5 = t4.split(handle_of(&t4, "C"), Direction::Right, 0.5, &tree("D"));
        assert_eq!(t5.iter().count(), 4);

        let mut current = handle_of(&t5, "D");
        for expected in ["C", "B", "A"] {
            current = t5.previous(current).unwrap();
            assert_eq!(t5.view(current).unwrap().label, expected);
        }
        assert_eq!(t5.previous(current), None);

        let mut current = handle_of(&t5, "A");
        for expected in ["B", "C", "D"] {
            current = t5.next(current).unwrap();
            assert_eq!(t5.view(current).unwrap().label, expected);
        }
        assert_eq!(t5.next(current), None);
    }

    // Mirrors "SplitTree: split vertical".
    #[test]
    fn split_vertical() {
        let t1 = tree("A");
        let t3 = t1.split(Handle::ROOT, Direction::Down, 0.5, &tree("B"));
        let slots = t3.spatial();
        let a = slots.slot(handle_of(&t3, "A")).unwrap();
        let b = slots.slot(handle_of(&t3, "B")).unwrap();
        assert_close(a.y, 0.0);
        assert_close(a.height, 0.5);
        assert_close(b.y, 0.5);
        assert_close(b.height, 0.5);
        assert_eq!(
            text(&t3),
            "split (layout: vertical, ratio: 0.50)\n  leaf: A\n  leaf: B\n"
        );
    }

    // Mirrors "SplitTree: split horizontal with zero ratio".
    #[test]
    fn split_horizontal_zero_ratio() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.0, &tree("B"));
        let slots = split.spatial();
        let a = slots.slot(handle_of(&split, "A")).unwrap();
        let b = slots.slot(handle_of(&split, "B")).unwrap();
        assert_close(a.width, 0.0);
        assert_close(b.x, 0.0);
        assert_close(b.width, 1.0);
    }

    // Mirrors "SplitTree: split vertical with zero ratio".
    #[test]
    fn split_vertical_zero_ratio() {
        let split = tree("A").split(Handle::ROOT, Direction::Down, 0.0, &tree("B"));
        let slots = split.spatial();
        let a = slots.slot(handle_of(&split, "A")).unwrap();
        let b = slots.slot(handle_of(&split, "B")).unwrap();
        assert_close(a.height, 0.0);
        assert_close(b.y, 0.0);
        assert_close(b.height, 1.0);
    }

    // Mirrors "SplitTree: split horizontal with full width".
    #[test]
    fn split_horizontal_full_ratio() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 1.0, &tree("B"));
        let slots = split.spatial();
        let a = slots.slot(handle_of(&split, "A")).unwrap();
        let b = slots.slot(handle_of(&split, "B")).unwrap();
        assert_close(a.width, 1.0);
        assert_close(b.width, 0.0);
    }

    // Mirrors "SplitTree: split vertical with full width".
    #[test]
    fn split_vertical_full_ratio() {
        let split = tree("A").split(Handle::ROOT, Direction::Down, 1.0, &tree("B"));
        let slots = split.spatial();
        let a = slots.slot(handle_of(&split, "A")).unwrap();
        let b = slots.slot(handle_of(&split, "B")).unwrap();
        assert_close(a.height, 1.0);
        assert_close(b.height, 0.0);
    }

    // Mirrors "SplitTree: remove leaf".
    #[test]
    fn remove_leaf() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let remaining = split.remove(handle_of(&split, "A"));
        assert_eq!(text(&remaining), "leaf: B\n");
        assert!(!remaining.is_split());
    }

    // Mirrors "SplitTree: split twice, remove intermediary".
    #[test]
    fn remove_intermediary() {
        let split1 = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let split2 = split1.split(Handle::ROOT, Direction::Down, 0.5, &tree("C"));
        let split3 = split2.remove(handle_of(&split2, "B"));
        let labels: Vec<&str> = split3.iter().map(|(_, view)| view.label).collect();
        assert_eq!(labels, ["A", "C"]);
        assert!(split3.is_split());
    }

    // Mirrors "SplitTree: remove every node never crashes".
    #[test]
    fn remove_every_node_never_crashes() {
        let split1 = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let split2 = split1.split(Handle::ROOT, Direction::Down, 0.5, &tree("C"));
        for index in 0..split2.len() {
            let _ = split2.remove(Handle::from_idx(index));
        }
    }

    // Mirrors "SplitTree: spatial goto" including equalize.
    #[test]
    fn spatial_goto() {
        let split_ab = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let a = handle_of(&split_ab, "A");
        let split_ac = split_ab.split(a, Direction::Down, 0.8, &tree("C"));
        let b = handle_of(&split_ac, "B");
        let split = split_ac.split(b, Direction::Down, 0.3, &tree("D"));

        let c = handle_of(&split, "C");
        let d = handle_of(&split, "D");
        let a = handle_of(&split, "A");
        let b = handle_of(&split, "B");

        assert_eq!(
            split.view(split.goto(c, Goto::Spatial(Direction::Right)).unwrap()),
            Some(&TestView { label: "D" })
        );
        assert_eq!(
            split.view(split.goto(d, Goto::Spatial(Direction::Left)).unwrap()),
            Some(&TestView { label: "A" })
        );
        assert_eq!(
            split.view(split.goto(a, Goto::Spatial(Direction::Left)).unwrap()),
            Some(&TestView { label: "B" })
        );
        assert_eq!(
            split.view(split.goto(b, Goto::Spatial(Direction::Right)).unwrap()),
            Some(&TestView { label: "A" })
        );
        assert_eq!(
            split.view(split.goto(c, Goto::Spatial(Direction::Down)).unwrap()),
            Some(&TestView { label: "A" })
        );

        let equal = split.equalize();
        let slots = equal.spatial();
        for (_, view) in equal.iter() {
            let slot = slots.slot(handle_of(&equal, view.label)).unwrap();
            assert_close(slot.width, 0.5);
            assert_close(slot.height, 0.5);
        }
    }

    #[test]
    fn swap_preserves_topology_ratios_and_zoom() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let a = handle_of(&split, "A");
        let split = split.split(a, Direction::Down, 0.8, &tree("C"));

        let a = handle_of(&split, "A");
        let b = handle_of(&split, "B");
        let mut zoomed = split.clone();
        zoomed.zoom(Some(b));

        let swapped = zoomed.swap(a, b);

        // Values moved; the original tree is untouched.
        assert_eq!(swapped.len(), split.len());
        assert_eq!(swapped.view(a).unwrap().label, "B");
        assert_eq!(swapped.view(b).unwrap().label, "A");
        assert_eq!(swapped.view(handle_of(&swapped, "C")).unwrap().label, "C");
        assert_eq!(split.view(a).unwrap().label, "A");
        assert_eq!(split.view(b).unwrap().label, "B");

        // Topology and ratios are unchanged, and zoom still targets the same
        // node.
        assert_eq!(swapped.spatial(), split.spatial());
        assert_eq!(swapped.zoomed(), Some(b));
        for index in 0..split.len() {
            let handle = Handle::from_idx(index);
            if let (Some(Node::Split(old)), Some(Node::Split(new))) =
                (split.node(handle), swapped.node(handle))
            {
                assert_eq!(old, new);
            }
        }
    }

    #[test]
    #[should_panic(expected = "itself")]
    fn swap_rejects_same_handle() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let a = handle_of(&split, "A");
        let _ = split.swap(a, a);
    }

    #[test]
    #[should_panic(expected = "leaf handles")]
    fn swap_rejects_non_leaf_handle() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let _ = split.swap(Handle::ROOT, handle_of(&split, "A"));
    }

    #[test]
    #[should_panic(expected = "invalid split tree handle")]
    fn swap_rejects_invalid_handle() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let _ = split.swap(Handle::from_idx(split.len()), handle_of(&split, "A"));
    }

    #[test]
    fn spatial_neighbor_does_not_wrap() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let a = handle_of(&split, "A");
        let b = handle_of(&split, "B");

        assert_eq!(split.spatial_neighbor(a, Direction::Right), Some(b));
        assert_eq!(split.spatial_neighbor(b, Direction::Left), Some(a));
        assert_eq!(split.spatial_neighbor(a, Direction::Left), None);
        assert_eq!(split.spatial_neighbor(b, Direction::Right), None);

        // goto wraps the same edge request; spatial_neighbor deliberately does
        // not.
        assert_eq!(split.goto(a, Goto::Spatial(Direction::Left)), Some(b));
        assert_eq!(split.goto(b, Goto::Spatial(Direction::Right)), Some(a));
    }

    #[test]
    #[should_panic(expected = "invalid split tree handle")]
    fn spatial_neighbor_rejects_invalid_handle() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let _ = split.spatial_neighbor(Handle::from_idx(split.len()), Direction::Left);
    }

    // Mirrors "SplitTree: resize".
    #[test]
    fn resize() {
        let split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let b = handle_of(&split, "B");

        let wider = split.resize(b, Layout::Horizontal, 0.25);
        let slots = wider.spatial();
        assert_close(slots.slot(handle_of(&wider, "A")).unwrap().width, 0.75);
        assert_close(slots.slot(handle_of(&wider, "B")).unwrap().width, 0.25);

        let narrower = split.resize(b, Layout::Horizontal, -0.25);
        let slots = narrower.spatial();
        assert_close(slots.slot(handle_of(&narrower, "A")).unwrap().width, 0.25);
        assert_close(slots.slot(handle_of(&narrower, "B")).unwrap().width, 0.75);
    }

    // Mirrors "SplitTree: resize nested split".
    #[test]
    fn resize_nested() {
        let split_ab = tree("A").split(Handle::ROOT, Direction::Down, 0.5, &tree("B"));
        let b = handle_of(&split_ab, "B");
        let split = split_ab.split(b, Direction::Down, 0.5, &tree("C"));
        let b = handle_of(&split, "B");
        let parent = match split.find_parent_split(Layout::Vertical, b, Handle::ROOT) {
            Backtrack::Found(handle) => handle,
            _ => panic!("expected a parent split"),
        };

        let resized = split.resize(b, Layout::Vertical, 0.125);
        let split_node = match resized.node(parent).unwrap() {
            Node::Split(split) => *split,
            Node::Leaf(_) => unreachable!(),
        };
        assert_close(split_node.ratio, 0.75);

        let resized = split.resize(b, Layout::Vertical, -0.0833);
        let split_node = match resized.node(parent).unwrap() {
            Node::Split(split) => *split,
            Node::Leaf(_) => unreachable!(),
        };
        assert_close(split_node.ratio, 1.0 / 3.0);
    }

    // Mirrors "SplitTree: clone empty tree".
    #[test]
    fn clone_empty_tree() {
        let tree: SplitTree<TestView> = SplitTree::default();
        let clone = tree.clone();
        assert_eq!(text(&clone), "empty");
        assert_eq!(text(&tree), "empty");
    }

    // Mirrors "SplitTree: zoom".
    #[test]
    fn zoom() {
        let mut split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let b = handle_of(&split, "B");
        split.zoom(Some(b));
        assert_eq!(
            text(&split),
            "split (layout: horizontal, ratio: 0.50)\n  leaf: A\n  (zoomed) leaf: B\n"
        );
        assert_eq!(split.clone().zoomed(), Some(b));
    }

    // Mirrors "SplitTree: split resets zoom".
    #[test]
    fn split_resets_zoom() {
        let mut single = tree("A");
        let a = handle_of(&single, "A");
        single.zoom(Some(a));
        let split = single.split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        assert_eq!(split.zoomed(), None);
    }

    // Mirrors "SplitTree: remove and zoom".
    #[test]
    fn remove_and_zoom() {
        let mut split = tree("A").split(Handle::ROOT, Direction::Right, 0.5, &tree("B"));
        let b = handle_of(&split, "B");
        split.zoom(Some(b));
        let remaining = split.remove(handle_of(&split, "A"));
        let zoomed = remaining.zoomed().expect("surviving pane stays zoomed");
        assert_eq!(remaining.view(zoomed).unwrap().label, "B");
    }
}
