//! Client-owned window layout (|ui-ext-windows|).
//!
//! Not wired to the renderer yet: the next step feeds this tree from the event stream
//! and replaces the payload of `win_pos` with [`Layout::rects`], which is also when the
//! rectangles start being reported back to Neovim. Until then the tree is only exercised
//! by its own tests, hence the allow.
#![allow(dead_code)]
//!
//! When Neovim hands the layout to the UI, the positions in `win_pos` are computed
//! from a frame tree that no longer describes what the user sees, so this module keeps
//! the tree itself: which windows exist, how they are nested, and how big they are.
//!
//! The tree is built from the layout requests Neovim sends (`win_split`,
//! `win_layout_reset`, `win_hide`, …) plus the window set in `win_pos`. Sizes reported
//! by `win_pos` are weights and initial guesses only; once the tree tiles a canvas the
//! resulting rectangle is the truth, and it is what gets reported back to Neovim.
//!
//! Splitting a canvas is integer arithmetic on whole cells: the remainder always goes
//! to the last child so the children exactly cover the parent, never one cell short.

use std::collections::HashMap;

use crate::units::GridRect;

/// Where a window was asked to go, relative to the window it was split from.
///
/// The codes are the `flags` of the `win_split` and `win_move` events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edge {
    Below = 0,
    Above = 1,
    Right = 2,
    Left = 3,
}

impl Edge {
    pub fn from_flags(flags: u64) -> Option<Edge> {
        match flags {
            0 => Some(Edge::Below),
            1 => Some(Edge::Above),
            2 => Some(Edge::Right),
            3 => Some(Edge::Left),
            _ => None,
        }
    }

    /// Whether the new window goes before the one it was split from.
    fn is_before(self) -> bool { matches!(self, Edge::Above | Edge::Left) }

    fn axis(self) -> Axis {
        match self {
            Edge::Below | Edge::Above => Axis::Rows,
            Edge::Right | Edge::Left => Axis::Columns,
        }
    }
}

/// The axis a split divides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Axis {
    Rows,
    Columns,
}

/// A size in whole cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Size {
    pub width: u64,
    pub height: u64,
}

impl Size {
    pub fn new(width: u64, height: u64) -> Self { Size { width, height } }

    fn along(self, axis: Axis) -> u64 {
        match axis {
            Axis::Rows => self.height,
            Axis::Columns => self.width,
        }
    }

    /// Weight of a window when sharing a canvas along `axis`. Never zero: a window
    /// of unknown size still deserves a cell.
    fn weight(self, axis: Axis) -> u64 { self.along(axis).max(1) }
}

/// A window: the thing Neovim has a grid for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leaf {
    pub window: u64,
    pub grid: u64,
    /// Last known size, used as this window's share of the canvas.
    pub size: Size,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Leaf(Leaf),
    Split(Split),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Split {
    pub axis: Axis,
    pub children: Vec<Node>,
}

/// The visible window set of the current tabpage.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Layout {
    root: Option<Node>,
}

impl Layout {
    pub fn new() -> Self { Self::default() }

    pub fn is_empty(&self) -> bool { self.root.is_none() }

    /// Adds a window, or updates its size if it is already in the tree.
    pub fn upsert(&mut self, leaf: Leaf) {
        match self.root.as_mut() {
            None => self.root = Some(Node::Leaf(leaf)),
            Some(root) => upsert_in(root, leaf),
        }
    }

    /// Divides `from`'s area, putting `leaf` on `edge` of it.
    ///
    /// When `from` already sits in a split on the same axis, `leaf` is inserted as a
    /// sibling instead of nesting another split, which is what Neovim's own frame code
    /// does — otherwise every split would deepen the tree by one level.
    pub fn split(&mut self, from: u64, leaf: Leaf, edge: Edge) {
        match self.root.as_mut() {
            None => self.root = Some(Node::Leaf(leaf)),
            Some(root) => {
                split_in(root, from, leaf, edge);
            }
        }
    }

    /// Removes a window, collapsing splits that are left with a single child.
    pub fn remove(&mut self, grid: u64) {
        let Some(root) = self.root.as_mut() else {
            return;
        };
        remove_in(root, grid);

        // A root split with one child left is not a split any more; nested ones are
        // harmless (they lay out identically) and collapse when they are reached.
        loop {
            let only = match root {
                Node::Split(split) if split.children.len() == 1 => split.children.pop(),
                _ => None,
            };
            match only {
                Some(only) => *root = only,
                None => break,
            }
        }
    }

    /// Forgets the whole set: the tabpage changed and the windows are not ours to keep.
    pub fn clear(&mut self) { self.root = None; }

    pub fn leaves(&self) -> Vec<Leaf> {
        let mut leaves = Vec::new();
        if let Some(root) = self.root.as_ref() {
            collect_leaves(root, &mut leaves);
        }
        leaves
    }

    /// Tiles `canvas` with the windows in the tree, in tree order.
    ///
    /// The returned rectangles exactly cover the canvas and never overlap.
    pub fn rects(&self, canvas: Size) -> HashMap<u64, GridRect<u64>> {
        let mut rects = HashMap::new();
        if let Some(root) = self.root.as_ref() {
            assign_rects(root, (0, 0), canvas, &mut rects);
        }
        rects
    }
}

fn upsert_in(node: &mut Node, leaf: Leaf) {
    match node {
        Node::Leaf(existing) if existing.window == leaf.window => {
            existing.grid = leaf.grid;
            existing.size = leaf.size;
        }
        Node::Leaf(_) => {}
        Node::Split(split) => {
            for child in split.children.iter_mut() {
                upsert_in(child, leaf);
            }
        }
    }
}

fn split_in(node: &mut Node, from: u64, leaf: Leaf, edge: Edge) -> bool {
    let axis = edge.axis();
    match node {
        Node::Leaf(existing) if existing.window == from => {
            let mut new = leaf;
            divide(existing, &mut new, axis);
            let original = Node::Leaf(*existing);
            let children = if edge.is_before() {
                vec![Node::Leaf(new), original]
            } else {
                vec![original, Node::Leaf(new)]
            };
            *node = Node::Split(Split { axis, children });
            true
        }
        Node::Leaf(_) => false,
        Node::Split(split) => {
            // Insert next to the target when it already shares this axis.
            if split.axis == axis {
                if let Some(position) = split
                    .children
                    .iter()
                    .position(|child| matches!(child, Node::Leaf(l) if l.window == from))
                {
                    let mut new = leaf;
                    if let Node::Leaf(target) = &mut split.children[position] {
                        divide(target, &mut new, axis);
                    }
                    let at = if edge.is_before() { position } else { position + 1 };
                    split.children.insert(at, Node::Leaf(new));
                    return true;
                }
            }
            split.children.iter_mut().any(|child| split_in(child, from, leaf, edge))
        }
    }
}

/// Halves `target`'s extent along `axis`, giving the other half to `new`.
///
/// A window created by a split has no size of its own yet, and the target's size is a
/// stale guess. Splitting it is what Neovim's frame code does, so both windows end up
/// even and the sizes reported back agree with what is on screen.
fn divide(target: &mut Leaf, new: &mut Leaf, axis: Axis) {
    let total = target.size.along(axis).max(2);
    let kept = total / 2;
    let given = total - kept;
    set_along(&mut target.size, axis, kept);
    set_along(&mut new.size, axis, given);
}

fn set_along(size: &mut Size, axis: Axis, value: u64) {
    match axis {
        Axis::Rows => size.height = value,
        Axis::Columns => size.width = value,
    }
}

fn remove_in(node: &mut Node, grid: u64) {
    if let Node::Split(split) = node {
        split.children.retain(|child| !matches!(child, Node::Leaf(leaf) if leaf.grid == grid));
        for child in split.children.iter_mut() {
            remove_in(child, grid);
        }
        // Splits that lost every window are not part of the layout any more.
        split
            .children
            .retain(|child| !matches!(child, Node::Split(nested) if nested.children.is_empty()));
    }
}

fn collect_leaves(node: &Node, leaves: &mut Vec<Leaf>) {
    match node {
        Node::Leaf(leaf) => leaves.push(*leaf),
        Node::Split(split) => {
            for child in &split.children {
                collect_leaves(child, leaves);
            }
        }
    }
}

/// Assigns `origin`/`area` of the canvas to `node`, recursively.
fn assign_rects(
    node: &Node,
    origin: (u64, u64),
    area: Size,
    rects: &mut HashMap<u64, GridRect<u64>>,
) {
    match node {
        Node::Leaf(leaf) => {
            rects.insert(
                leaf.grid,
                GridRect::from_origin_and_size(origin.into(), (area.width, area.height).into()),
            );
        }
        Node::Split(split) => {
            let axis = split.axis;
            let weights: Vec<u64> = split.children.iter().map(|c| weight_of(c, axis)).collect();
            let total: u64 = weights.iter().sum::<u64>().max(1);
            let extent = area.along(axis);
            let mut offset = 0;
            for (index, child) in split.children.iter().enumerate() {
                let share = if index + 1 == split.children.len() {
                    extent.saturating_sub(offset) // the remainder goes to the last child
                } else {
                    extent.saturating_mul(weights[index]) / total
                };
                let child_area = match axis {
                    Axis::Rows => Size::new(area.width, share),
                    Axis::Columns => Size::new(share, area.height),
                };
                let child_origin = match axis {
                    Axis::Rows => (origin.0, origin.1 + offset),
                    Axis::Columns => (origin.0 + offset, origin.1),
                };
                assign_rects(child, child_origin, child_area, rects);
                offset += share;
            }
        }
    }
}

/// Weight of a subtree along `axis`: the sum of its leaves, so a nested split keeps
/// the share of the area it occupies.
fn weight_of(node: &Node, axis: Axis) -> u64 {
    match node {
        Node::Leaf(leaf) => leaf.size.weight(axis),
        Node::Split(split) => {
            if split.axis == axis {
                split.children.iter().map(|c| weight_of(c, axis)).sum::<u64>().max(1)
            } else {
                split.children.iter().map(|c| weight_of(c, axis)).max().unwrap_or(1).max(1)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(window: u64, grid: u64, width: u64, height: u64) -> Leaf {
        Leaf { window, grid, size: Size::new(width, height) }
    }

    fn rect(layout: &Layout, canvas: Size, grid: u64) -> (u64, u64, u64, u64) {
        let rect = layout.rects(canvas)[&grid];
        (rect.min.x, rect.min.y, rect.max.x - rect.min.x, rect.max.y - rect.min.y)
    }

    const CANVAS: Size = Size { width: 80, height: 24 };

    #[test]
    fn a_single_window_fills_the_canvas() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));

        assert_eq!((0, 0, 80, 24), rect(&layout, CANVAS, 2));
    }

    #[test]
    fn a_vertical_split_divides_columns() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.split(1, leaf(2, 4, 40, 24), Edge::Left);

        // The new window asked to go left, so it is the first column.
        assert_eq!((0, 0, 40, 24), rect(&layout, CANVAS, 4));
        assert_eq!((40, 0, 40, 24), rect(&layout, CANVAS, 2));
    }

    #[test]
    fn a_horizontal_split_divides_rows() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.split(1, leaf(2, 4, 80, 12), Edge::Below);

        assert_eq!((0, 0, 80, 12), rect(&layout, CANVAS, 2));
        assert_eq!((0, 12, 80, 12), rect(&layout, CANVAS, 4));
    }

    #[test]
    fn a_split_on_the_same_axis_becomes_a_sibling() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.split(1, leaf(2, 4, 0, 0), Edge::Right);
        layout.split(2, leaf(3, 6, 0, 0), Edge::Right);

        // Three columns, not a vertical split nested inside another one.
        let Some(Node::Split(split)) = layout.root else {
            panic!("expected a split, got {:?}", layout.root);
        };
        assert_eq!(Axis::Columns, split.axis);
        let windows: Vec<u64> = split
            .children
            .iter()
            .map(|child| match child {
                Node::Leaf(leaf) => leaf.window,
                Node::Split(_) => 0,
            })
            .collect();
        assert_eq!(vec![1, 2, 3], windows);
    }

    #[test]
    fn reported_sizes_become_the_share() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.split(1, leaf(2, 4, 0, 0), Edge::Right);
        // A split is even until something says otherwise.
        assert_eq!((0, 0, 40, 24), rect(&layout, CANVAS, 2));

        // win_pos re-reports a smaller window for the second one, and the share follows.
        layout.upsert(leaf(1, 2, 60, 24));
        layout.upsert(leaf(2, 4, 20, 24));
        assert_eq!((0, 0, 60, 24), rect(&layout, CANVAS, 2));
        assert_eq!((60, 0, 20, 24), rect(&layout, CANVAS, 4));
    }

    #[test]
    fn nested_splits_keep_their_area() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        // Window 1 gets a row below it, then a column to its right. The column split
        // applies to window 1 only, the way Neovim splits the window that has the
        // cursor, not the whole row.
        layout.split(1, leaf(2, 4, 0, 0), Edge::Below);
        layout.split(1, leaf(3, 6, 0, 0), Edge::Right);

        let (left_x, left_y, left_w, left_h) = rect(&layout, CANVAS, 2);
        let (right_x, right_y, right_w, right_h) = rect(&layout, CANVAS, 6);
        let (below_x, below_y, below_w, below_h) = rect(&layout, CANVAS, 4);

        // The two halves of the top row sit next to each other and reach the right edge.
        assert_eq!((left_x, left_y, left_h), (0, 0, right_h));
        assert_eq!(left_x + left_w, right_x);
        assert_eq!((right_y, right_x + right_w), (0, CANVAS.width));

        // The row below started where the top row ended, and spans the canvas.
        assert_eq!((below_x, below_w), (0, CANVAS.width));
        assert_eq!(below_y, left_h);
        assert_eq!(below_y + below_h, CANVAS.height);
    }

    #[test]
    fn removing_a_window_gives_its_area_back() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.split(1, leaf(2, 4, 40, 24), Edge::Right);
        layout.remove(4);

        assert_eq!((0, 0, 80, 24), rect(&layout, CANVAS, 2));
        assert_eq!(1, layout.leaves().len());
    }

    #[test]
    fn removing_a_leaf_collapses_its_split() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.split(1, leaf(2, 4, 40, 24), Edge::Below);
        layout.split(1, leaf(3, 6, 40, 24), Edge::Right);
        layout.remove(4);

        assert!(matches!(layout.root, Some(Node::Split(Split { axis: Axis::Columns, .. }))));
    }

    #[test]
    fn rects_cover_the_canvas_without_overlapping() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.split(1, leaf(2, 4, 30, 24), Edge::Right);
        layout.split(2, leaf(3, 6, 30, 10), Edge::Below);

        let rects = layout.rects(CANVAS);
        let area: u64 = rects.values().map(|r| (r.max.x - r.min.x) * (r.max.y - r.min.y)).sum();
        assert_eq!(CANVAS.width * CANVAS.height, area, "rects must tile the canvas");
    }

    #[test]
    fn unknown_edges_are_rejected() {
        assert_eq!(Some(Edge::Left), Edge::from_flags(3));
        assert_eq!(None, Edge::from_flags(9));
    }

    #[test]
    fn clearing_forgets_the_set() {
        let mut layout = Layout::new();
        layout.upsert(leaf(1, 2, 80, 24));
        layout.clear();

        assert!(layout.is_empty());
        assert!(layout.rects(CANVAS).is_empty());
    }
}
