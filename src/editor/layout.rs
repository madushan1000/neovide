//! Client-owned window layout (|ui-ext-windows|).
//!
//! When Neovim hands the layout to the UI, the positions and sizes in `win_pos` are
//! computed from a frame tree that no longer describes what the user sees, so this
//! module keeps the tree itself: which windows exist, how they are nested, and how big
//! they are.
//!
//! The tree is built from the layout requests Neovim sends (`win_split`,
//! `win_layout_reset`, `win_hide`, …), and `win_pos` only says which windows exist. A
//! size reported by the server is never taken as geometry: under a client-owned layout
//! those sizes are what the frame tree produced, and adopting them makes the tree
//! inherit the server's idea of the split ratios. [`Layout::settle`] is the other
//! direction — it tiles the canvas and writes the resulting cell counts back, so every
//! split starts from sizes that add up to what is on screen.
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

/// Space the client keeps for itself between and below windows.
///
/// Neovim only reports text areas once the layout is client-owned, so the room for a
/// statusline, the separators between panes and the command line is the client's to
/// carve out. These are whole cells, which is the only unit a grid layout has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Chrome {
    /// Rows above each window, for that window's tab strip.
    pub tabline: u64,
    /// Rows below each window, for that window's statusline.
    pub statusline: u64,
    /// Cells between side-by-side siblings, for the vertical separator line.
    ///
    /// Stacked windows need none: the upper window's statusline sits on the row between
    /// them, the way it does in Neovim itself.
    pub separator: u64,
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

/// A separator between two children of one split, and the boundary it draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gutter {
    /// The cells the separator occupies.
    pub rect: GridRect<u64>,
    /// Path to the split whose children this gutter sits between.
    pub path: Vec<usize>,
    /// Index of the child *before* the gutter: the one a drag grows.
    pub index: usize,
    /// The axis the children are divided along.
    pub axis: Axis,
    /// Cells that child has along `axis` right now, which a drag moves from.
    pub size: u64,
    /// The window the gutter's appearance is taken from: the first window of the child
    /// before it, which is the one Neovim would have drawn a separator column to the right
    /// of. `'fillchars'` and `'winhighlight'` are per window, so a column carries the
    /// character and the colours of a window rather than of the session.
    pub owner: Option<u64>,
}

/// The visible window set of the current tabpage.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Layout {
    root: Option<Node>,
    chrome: Chrome,
    /// The window Neovim last put the cursor in on this canvas.
    current: Option<u64>,
}

impl Layout {
    pub fn new() -> Self { Self::default() }

    /// Sets how much of every window and of every split is kept for chrome.
    pub fn set_chrome(&mut self, chrome: Chrome) { self.chrome = chrome; }

    /// The part of a window's area that its grid covers: the area minus its chrome.
    ///
    /// The tab strip takes rows off the top and the statusline rows off the bottom.
    /// Neovim is told this size, so the text has to fit in it exactly. A window with no
    /// room to spare keeps one row of text rather than chrome and no text at all, and the
    /// statusline is kept before the tab strip, because it is the older of the two.
    pub fn text_rect(&self, rect: GridRect<u64>) -> GridRect<u64> {
        let height = rect.max.y - rect.min.y;
        let statusline = self.chrome.statusline.min(height.saturating_sub(1));
        let tabline = self.chrome.tabline.min(height.saturating_sub(1 + statusline));
        let origin = (rect.min.x, rect.min.y + tabline);
        GridRect::from_origin_and_size(
            origin.into(),
            (rect.max.x - rect.min.x, height - statusline - tabline).into(),
        )
    }

    /// Records that a window exists.
    ///
    /// The size the server reports for it is deliberately dropped: this tree decides
    /// geometry, and [`Layout::settle`] gives a new window its cell count. A window
    /// already in the tree only has its grid refreshed — Neovim may hand out a new grid
    /// for a window it moved.
    /// @return whether the window is now in the tree
    pub fn upsert(&mut self, window: u64, grid: u64) -> bool {
        match self.root.as_mut() {
            None => {
                self.root = Some(Node::Leaf(Leaf { window, grid, size: Size::default() }));
                true
            }
            Some(root) => upsert_in(root, window, grid),
        }
    }

    /// Adds a window that arrives from another canvas.
    ///
    /// [`Layout::upsert`] only refreshes a window the tree already holds, because a window
    /// Neovim announces before its `win_split` must not be placed twice. A canvas that
    /// takes back the windows of another one has no `win_split` to rely on, so the window
    /// is given a share of the last one instead of being dropped.
    /// @return whether the window is now in the tree
    pub fn adopt(&mut self, window: u64, grid: u64) -> bool {
        let leaf = Leaf { window, grid, size: Size::default() };
        match self.root.as_mut() {
            None => {
                self.root = Some(Node::Leaf(leaf));
                true
            }
            Some(root) => {
                if upsert_in(root, window, grid) {
                    return true;
                }
                let Some(from) = last_window(root) else {
                    return false;
                };
                let separator = self.chrome.separator;
                split_in(root, from, leaf, Edge::Right, separator)
            }
        }
    }

    /// Divides `from`'s area, putting a new window on `edge` of it.
    ///
    /// When `from` already sits in a split on the same axis, the new window is inserted
    /// as a sibling instead of nesting another split, which is what Neovim's own frame
    /// code does — otherwise every split would deepen the tree by one level.
    /// @return whether `from` was found; a false means the tree gained no window
    pub fn split(&mut self, from: u64, window: u64, grid: u64, edge: Edge) -> bool {
        let leaf = Leaf { window, grid, size: Size::default() };
        match self.root.as_mut() {
            None => {
                self.root = Some(Node::Leaf(leaf));
                true
            }
            Some(root) => split_in(root, from, leaf, edge, self.chrome.separator),
        }
    }

    /// Removes a window, collapsing splits that are left with a single child.
    /// @return whether the window was part of the layout
    pub fn remove(&mut self, grid: u64) -> bool {
        let had_window = self.has_grid(grid);
        if !had_window {
            return false;
        }
        // A layout of one window has nothing to collapse into: the window is the root.
        if matches!(&self.root, Some(Node::Leaf(leaf)) if leaf.grid == grid) {
            self.root = None;
            return true;
        }
        let Some(root) = self.root.as_mut() else {
            return false;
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
        had_window
    }

    /// The window a grid belongs to, or None when the grid is not a laid-out window.
    ///
    /// Not every grid is a window: the message area gets one too, and a cursor reported
    /// there must not be mistaken for the focused window.
    pub fn window(&self, grid: u64) -> Option<u64> {
        self.leaves().iter().find(|leaf| leaf.grid == grid).map(|leaf| leaf.window)
    }

    /// Whether a window is part of the layout.
    pub fn holds(&self, window: u64) -> bool {
        self.leaves().iter().any(|leaf| leaf.window == window)
    }

    fn has_grid(&self, grid: u64) -> bool { self.window(grid).is_some() }

    /// Records that Neovim put the cursor in `window`, which is where its `CTRL-W` and
    /// `nvim_set_current_win()` would look first.
    pub fn mark_current(&mut self, window: u64) { self.current = Some(window); }

    /// The window to make current when this canvas gets the focus.
    ///
    /// The one Neovim last had the cursor in, because moving the focus between two OS
    /// windows should not move it between two windows that share a canvas. A window that
    /// has left since cannot be focused, so the first one stands in for it.
    pub fn focus_target(&self) -> Option<u64> {
        self.current
            .filter(|window| self.holds(*window))
            .or_else(|| self.leaves().first().map(|leaf| leaf.window))
    }

    /// Forgets the whole set: the tabpage changed and the windows are not ours to keep.
    pub fn clear(&mut self) {
        self.root = None;
        self.current = None;
    }

    /// Takes the tree out of the layout, for a caller that means to put it back.
    ///
    /// `win_layout_reset` replaces the visible set as a unit, and the windows a tabpage is
    /// come back to are the ones a canvas held before: keeping the tree is what lets a
    /// return land in the shape and proportions it was left in, instead of being rebuilt
    /// from arrivals that only say which canvas a window belongs on.
    pub fn take_tree(&mut self) -> Option<Node> { self.root.take() }

    /// Puts a tree taken by [`Layout::take_tree`] back.
    ///
    /// The caller decides whether the windows it is about to place belong in it; a tree
    /// that is put back with windows the server no longer tiles is pruned by the frame
    /// check, which compares every leaf with what Neovim says it shows.
    pub fn place_tree(&mut self, root: Node) { self.root = Some(root); }

    /// Whether a tree holds `window`, for a caller deciding whether to place it back.
    pub fn tree_holds(root: &Node, window: u64) -> bool {
        match root {
            Node::Leaf(leaf) => leaf.window == window,
            Node::Split(split) => {
                split.children.iter().any(|child| Self::tree_holds(child, window))
            }
        }
    }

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
            assign_rects(root, (0, 0), canvas, self.chrome.separator, &mut rects);
        }
        rects
    }

    /// Finds the window `count` steps from `from_grid` towards `edge`.
    ///
    /// The direction is a `win_move_cursor` request: Neovim hands the movement to the UI
    /// because only the UI knows where the windows are, so the neighbour is decided here
    /// from the rectangles the tree would draw. `cursor` is the cursor cell on the canvas
    /// and settles the common case of several windows sharing the edge being entered:
    /// the one under the cursor wins, as in `win_neighbor()`.
    /// @return the window to focus, or None when the edge is already the outermost one
    pub fn neighbor(
        &self,
        canvas: Size,
        from_grid: u64,
        edge: Edge,
        count: u64,
        cursor: (u64, u64),
    ) -> Option<u64> {
        let rects = self.rects(canvas);
        let mut current = from_grid;
        let mut window = None;
        for _ in 0..count.max(1) {
            current = step_neighbor(&rects, current, edge, cursor)?;
            window = self.window(current);
        }
        window
    }

    /// The cells a client draws its separators in, with what each one separates.
    ///
    /// A gutter sits between two children of one split, so it is the boundary between
    /// them: dragging it grows the child before it and shrinks the rest. Side-by-side
    /// siblings are divided by a separator column, stacked ones by the statusline row of
    /// the window above, so both are gutters and either can be dragged.
    pub fn gutters(&self, canvas: Size) -> Vec<Gutter> {
        let mut gutters = Vec::new();
        if let Some(root) = self.root.as_ref() {
            gutters_in(root, &mut Vec::new(), (0, 0), canvas, self.chrome, &mut gutters);
        }
        gutters
    }
    /// Gives every window the same share of its parent, like `:wincmd =`.
    ///
    /// Neovim asks for this from `'equalalways'` and `:wincmd =`. Equal weights at every
    /// level is what "the same size" means in a tree of splits, and it is what the next
    /// `settle` turns into real cells.
    pub fn equalize(&mut self) {
        if let Some(root) = self.root.as_mut() {
            equalize_in(root);
        }
    }

    /// Gives a window the size the server proposed for it.
    ///
    /// `win_resize` is a hint: Neovim reports what it would have used for `:resize` and
    /// leaves the size to the client. The window takes exactly the cells it asked for and
    /// the rest of its split goes to its siblings in the proportions they already had —
    /// which is the same operation a dragged separator will need.
    ///
    /// An axis is applied only where it is decided. With one row of windows nothing
    /// shares the row axis, so `:resize` there is ignored: Neovim's frame may be shorter
    /// than the screen, while this canvas is filled by design, and honouring the hint
    /// would leave dead cells below the row.
    /// @return whether any axis of the window was placed
    pub fn resize(&mut self, grid: u64, size: Size) -> bool {
        let mut resized = false;
        // A window's width is decided by its nearest ancestor split on the column axis,
        // its height by the nearest one on the row axis, so each dimension is applied
        // where it is actually decided.
        for axis in [Axis::Columns, Axis::Rows] {
            let requested = size.along(axis);
            if self.resize_axis(grid, axis, requested) {
                resized = true;
            }
        }
        resized
    }

    /// Gives the child at `index` of the split at `path` the cells it should have, handing
    /// the difference to its siblings in the proportions they already had.
    ///
    /// This is the operation behind both a resize request and a dragged separator: one names
    /// a window, the other names the child a gutter sits after. A request comes with
    /// Neovim's own floors behind it and asks for `1`; a drag arrives as fast as the pointer
    /// moves and asks for a floor of its own, since otherwise one flick hands a pane the
    /// whole window and leaves the other too narrow to read.
    /// @return whether the split was found
    pub fn resize_child(
        &mut self,
        path: &[usize],
        index: usize,
        requested: u64,
        floor: u64,
    ) -> bool {
        let Some(axis) =
            self.root.as_ref().and_then(|root| split_at_ref(root, path)).map(|s| s.axis)
        else {
            return false;
        };
        self.resize_child_along(path, index, axis, requested, floor.max(1))
    }

    fn resize_axis(&mut self, grid: u64, axis: Axis, requested: u64) -> bool {
        let Some((path, index)) = self.axis_split_for(grid, axis) else {
            return false;
        };
        self.resize_child_along(&path, index, axis, requested, 1)
    }

    fn resize_child_along(
        &mut self,
        path: &[usize],
        index: usize,
        axis: Axis,
        requested: u64,
        floor: u64,
    ) -> bool {
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        let Some(split) = split_at(root, path) else {
            return false;
        };
        if index >= split.children.len() {
            return false;
        }

        let gaps = split.children.len().saturating_sub(1) as u64;
        let weights: Vec<u64> = split.children.iter().map(|child| weight_of(child, axis)).collect();
        // The weights already are the cells the children share: the separators are not
        // part of them.
        let available: u64 = weights.iter().sum::<u64>().max(1);
        let current = weights[index].max(1);
        let others: u64 = weights
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(_, weight)| *weight)
            .sum::<u64>()
            .max(1);

        let count = split.children.len() as u64;
        // `floor` cells are left for every child, which is one each when the split cannot
        // afford the floor it was asked for.
        let floor = floor.min(available / count.max(1)).max(1);
        let ceiling = available.saturating_sub(floor.saturating_mul(count - 1));
        let requested =
            requested.clamp(floor, ceiling.min(available.saturating_sub(gaps).max(1)).max(floor));
        let room = available.saturating_sub(requested);
        // The window's own share, and each sibling scaled by one common factor so they
        // keep the proportions they had.
        scale_subtree(&mut split.children[index], axis, requested, current);
        if floor == 1 {
            for other in 0..split.children.len() {
                if other == index {
                    continue;
                }
                scale_subtree(&mut split.children[other], axis, room, others);
            }
            return true;
        }
        // Each sibling keeps its floor and shares out what is left over in the proportion it
        // had, so a lopsided split cannot starve the small child of the floor.
        let spare = room.saturating_sub(floor.saturating_mul(count - 1));
        for other in 0..split.children.len() {
            if other == index {
                continue;
            }
            let share = spare.saturating_mul(weights[other]) / others;
            let target = share.saturating_add(floor);
            scale_subtree(&mut split.children[other], axis, target, weights[other].max(1));
        }
        true
    }

    /// The deepest split that decides a window's extent along `axis`, and where the
    /// window sits inside it.
    fn axis_split_for(&self, grid: u64, axis: Axis) -> Option<(Vec<usize>, usize)> {
        let mut found = None;
        if let Some(root) = self.root.as_ref() {
            find_axis_split(root, &mut Vec::new(), grid, axis, &mut found);
        }
        found
    }

    /// Moves a window to an edge of the whole layout, as `CTRL-W H/J/K/L` asks.
    ///
    /// The window leaves its split — which collapses if it is left with one child — and
    /// becomes the outermost one on that side, keeping its size.
    /// @return whether the window is part of the layout
    pub fn move_to_edge(&mut self, grid: u64, edge: Edge) -> bool {
        let Some(leaf) = self.leaves().into_iter().find(|leaf| leaf.grid == grid) else {
            return false;
        };
        if !self.remove(grid) {
            return false;
        }
        self.pin(leaf, edge);
        true
    }

    /// Swaps a window with the next one beside it, like `CTRL-W x`.
    ///
    /// Siblings in a split are the windows that sit side by side, which is the order
    /// `CTRL-W w` walks, so swapping them keeps both in step.
    /// @return whether the window is part of the layout
    pub fn exchange(&mut self, grid: u64, count: u64) -> bool {
        let Some((path, index)) = self.locate(grid) else {
            return false;
        };
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        let Some(parent) = split_at(root, &path) else {
            return false;
        };
        let siblings = parent.children.len();
        if siblings < 2 {
            return false;
        }

        let mut at = index;
        for _ in 0..count.max(1) {
            let next = (at + 1) % siblings;
            parent.children.swap(at, next);
            at = next;
        }
        true
    }

    /// Rotates the windows of a split, like `CTRL-W r` and `CTRL-W R`.
    ///
    /// The server's comment is the contract: upwards (1) makes the second window the
    /// first, downwards (0) makes the first window the second.
    /// @return whether the window is part of the layout
    pub fn rotate(&mut self, grid: u64, direction: u64, count: u64) -> bool {
        let Some((path, _)) = self.locate(grid) else {
            return false;
        };
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        let Some(parent) = split_at(root, &path) else {
            return false;
        };
        let siblings = parent.children.len();
        if siblings < 2 {
            return false;
        }

        let steps = (count.max(1) as usize) % siblings;
        if direction == 0 {
            parent.children.rotate_right(steps);
        } else {
            parent.children.rotate_left(steps);
        }
        true
    }

    /// Puts a window at an edge of the whole canvas.
    ///
    /// A root split on the same axis just gains the window at that end; otherwise the
    /// whole layout becomes one side of a new split, which is what "make this the
    /// leftmost window" means.
    fn pin(&mut self, leaf: Leaf, edge: Edge) {
        let axis = edge.axis();
        match self.root.as_mut() {
            None => self.root = Some(Node::Leaf(leaf)),
            Some(root) => {
                if let Node::Split(split) = root
                    && split.axis == axis
                {
                    let at = if edge.is_before() { 0 } else { split.children.len() };
                    split.children.insert(at, Node::Leaf(leaf));
                    return;
                }

                let existing = std::mem::replace(root, Node::Leaf(leaf));
                let children = if edge.is_before() {
                    vec![Node::Leaf(leaf), existing]
                } else {
                    vec![existing, Node::Leaf(leaf)]
                };
                *root = Node::Split(Split { axis, children });
            }
        }
    }

    /// The split a window sits in, and the window's index in it.
    fn locate(&self, grid: u64) -> Option<(Vec<usize>, usize)> {
        fn walk(node: &Node, grid: u64, path: &mut Vec<usize>) -> Option<(Vec<usize>, usize)> {
            let Node::Split(split) = node else {
                return None;
            };
            for (index, child) in split.children.iter().enumerate() {
                match child {
                    Node::Leaf(leaf) if leaf.grid == grid => return Some((path.clone(), index)),
                    Node::Leaf(_) => {}
                    Node::Split(_) => {
                        path.push(index);
                        if let Some(found) = walk(child, grid, path) {
                            return Some(found);
                        }
                        path.pop();
                    }
                }
            }
            None
        }

        walk(self.root.as_ref()?, grid, &mut Vec::new())
    }

    /// Tiles `canvas`, then adopts the result as the sizes in the tree.
    ///
    /// This is the step that keeps the tree consistent: after it, each axis of every
    /// split adds up to the canvas, so the next split divides real cells instead of
    /// compounding a guess. Call it whenever the tree is about to be drawn.
    pub fn settle(&mut self, canvas: Size) -> HashMap<u64, GridRect<u64>> {
        let rects = self.rects(canvas);
        if let Some(root) = self.root.as_mut() {
            settle_in(root, &rects);
        }
        rects
    }
}

/// The grid adjacent to `grid` towards `edge`, preferring the neighbour that shares the
/// most of the edge it is being entered through.
fn step_neighbor(
    rects: &HashMap<u64, GridRect<u64>>,
    grid: u64,
    edge: Edge,
    cursor: (u64, u64),
) -> Option<u64> {
    let here = *rects.get(&grid)?;
    let mut best: Option<(u64, bool, u64)> = None;
    for (candidate, rect) in rects {
        if *candidate == grid {
            continue;
        }
        let (beyond, shared) = match edge {
            Edge::Right => {
                (rect.min.x >= here.max.x, overlap(here.min.y, here.max.y, rect.min.y, rect.max.y))
            }
            Edge::Left => {
                (rect.max.x <= here.min.x, overlap(here.min.y, here.max.y, rect.min.y, rect.max.y))
            }
            Edge::Below => {
                (rect.min.y >= here.max.y, overlap(here.min.x, here.max.x, rect.min.x, rect.max.x))
            }
            Edge::Above => {
                (rect.max.y <= here.min.y, overlap(here.min.x, here.max.x, rect.min.x, rect.max.x))
            }
        };
        if !beyond || shared == 0 {
            continue;
        }
        // The window the cursor is level with is the one being entered; failing that the
        // longer shared edge wins, and the lower grid id settles the rest so the choice
        // does not depend on hash iteration order.
        let level = match edge {
            Edge::Right | Edge::Left => cursor.1 >= rect.min.y && cursor.1 < rect.max.y,
            Edge::Below | Edge::Above => cursor.0 >= rect.min.x && cursor.0 < rect.max.x,
        };
        let better = match best {
            None => true,
            Some((best_id, best_level, best_shared)) => match (level, best_level) {
                (true, false) => true,
                (false, true) => false,
                _ => shared > best_shared || (shared == best_shared && *candidate < best_id),
            },
        };
        if better {
            best = Some((*candidate, level, shared));
        }
    }
    best.map(|(candidate, ..)| candidate)
}

/// Length of the shared span of two ranges.
fn overlap(min1: u64, max1: u64, min2: u64, max2: u64) -> u64 {
    max1.min(max2).saturating_sub(min1.max(min2))
}

/// Writes the rectangles back into the tree, so sizes and pixels agree.
fn settle_in(node: &mut Node, rects: &HashMap<u64, GridRect<u64>>) {
    match node {
        Node::Leaf(leaf) => {
            if let Some(rect) = rects.get(&leaf.grid) {
                leaf.size = Size::new(rect.max.x - rect.min.x, rect.max.y - rect.min.y);
            }
        }
        Node::Split(split) => {
            for child in split.children.iter_mut() {
                settle_in(child, rects);
            }
        }
    }
}

fn upsert_in(node: &mut Node, window: u64, grid: u64) -> bool {
    match node {
        Node::Leaf(existing) if existing.window == window => {
            existing.grid = grid;
            true
        }
        Node::Leaf(_) => false,
        Node::Split(split) => split.children.iter_mut().any(|child| upsert_in(child, window, grid)),
    }
}

/// The rightmost window of a subtree: the one an arriving window joins.
fn last_window(node: &Node) -> Option<u64> {
    match node {
        Node::Leaf(leaf) => Some(leaf.window),
        Node::Split(split) => split.children.last().and_then(last_window),
    }
}

fn split_in(node: &mut Node, from: u64, leaf: Leaf, edge: Edge, separator: u64) -> bool {
    let axis = edge.axis();
    match node {
        Node::Leaf(existing) if existing.window == from => {
            let mut new = leaf;
            divide(existing, &mut new, axis, separator);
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
            let sibling = split.axis == axis;
            let position = split
                .children
                .iter()
                .position(|child| matches!(child, Node::Leaf(l) if l.window == from));
            if let (true, Some(position)) = (sibling, position) {
                let mut new = leaf;
                if let Node::Leaf(target) = &mut split.children[position] {
                    divide(target, &mut new, axis, separator);
                }
                let at = if edge.is_before() { position } else { position + 1 };
                split.children.insert(at, Node::Leaf(new));
                return true;
            }
            split.children.iter_mut().any(|child| split_in(child, from, leaf, edge, separator))
        }
    }
}

/// Halves `target`'s extent along `axis`, giving the other half to `new`.
///
/// A window created by a split starts with an even share, the way `'equalalways'` lays
/// out a new split, and the odd cell stays with the window that was split. The separator
/// that will be drawn between the two is not part of either share.
fn divide(target: &mut Leaf, new: &mut Leaf, axis: Axis, separator: u64) {
    let gap = match axis {
        Axis::Columns => separator,
        Axis::Rows => 0,
    };
    let total = target.size.along(axis).saturating_sub(gap).max(2);
    let kept = total.div_ceil(2);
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

/// Walks to the deepest split on `axis` that holds `grid`, remembering the path and the
/// index of the child the window is in.
fn find_axis_split(
    node: &Node,
    path: &mut Vec<usize>,
    grid: u64,
    axis: Axis,
    found: &mut Option<(Vec<usize>, usize)>,
) {
    let Node::Split(split) = node else {
        return;
    };
    for (index, child) in split.children.iter().enumerate() {
        if !holds(child, grid) {
            continue;
        }
        if split.axis == axis {
            *found = Some((path.clone(), index));
        }
        path.push(index);
        find_axis_split(child, path, grid, axis, found);
        path.pop();
    }
}

fn holds(node: &Node, grid: u64) -> bool {
    match node {
        Node::Leaf(leaf) => leaf.grid == grid,
        Node::Split(split) => split.children.iter().any(|child| holds(child, grid)),
    }
}

/// Scales every window of a subtree along `axis` by `numerator / denominator`.
///
/// The weight of a subtree is derived from its windows, so scaling all of them scales the
/// share the subtree takes, which is how the siblings of a resized window make room.
fn scale_subtree(node: &mut Node, axis: Axis, numerator: u64, denominator: u64) {
    match node {
        Node::Leaf(leaf) => {
            let current = leaf.size.along(axis);
            let scaled = current.saturating_mul(numerator) / denominator.max(1);
            set_along(&mut leaf.size, axis, scaled.max(1));
        }
        Node::Split(split) => {
            for child in split.children.iter_mut() {
                scale_subtree(child, axis, numerator, denominator);
            }
        }
    }
}

fn equalize_in(node: &mut Node) {
    match node {
        Node::Leaf(leaf) => leaf.size = Size::new(1, 1),
        Node::Split(split) => {
            for child in split.children.iter_mut() {
                equalize_in(child);
            }
        }
    }
}

/// Walks to a split by the indices `Layout::locate` reports.
fn split_at<'a>(root: &'a mut Node, path: &[usize]) -> Option<&'a mut Split> {
    let mut node = root;
    for index in path {
        let Node::Split(split) = node else {
            return None;
        };
        node = split.children.get_mut(*index)?;
    }
    match node {
        Node::Split(split) => Some(split),
        Node::Leaf(_) => None,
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

/// The first window of `node` in tree order, which is the topmost and leftmost of them.
fn first_window(node: &Node) -> Option<u64> {
    match node {
        Node::Leaf(leaf) => Some(leaf.window),
        Node::Split(split) => split.children.iter().find_map(first_window),
    }
}

/// Collects the gutter cells of every column split, mirroring [`assign_rects`].
fn gutters_in(
    node: &Node,
    path: &mut Vec<usize>,
    origin: (u64, u64),
    area: Size,
    chrome: Chrome,
    gutters: &mut Vec<Gutter>,
) {
    let Node::Split(split) = node else {
        return;
    };

    let axis = split.axis;
    let gap = match axis {
        Axis::Columns => chrome.separator,
        Axis::Rows => 0,
    };
    let gaps = split.children.len().saturating_sub(1) as u64;
    let weights: Vec<u64> = split.children.iter().map(|c| weight_of(c, axis)).collect();
    let total: u64 = weights.iter().sum::<u64>().max(1);
    let extent = area.along(axis);
    let available = extent.saturating_sub(gaps.saturating_mul(gap));

    let mut given = 0;
    let mut offset = 0;
    for (index, child) in split.children.iter().enumerate() {
        let share = if index + 1 == split.children.len() {
            available.saturating_sub(given)
        } else {
            available.saturating_mul(weights[index]) / total
        };
        let child_area = match axis {
            Axis::Rows => Size::new(area.width, share),
            Axis::Columns => Size::new(share, area.height),
        };
        let child_origin = match axis {
            Axis::Rows => (origin.0, origin.1 + offset),
            Axis::Columns => (origin.0 + offset, origin.1),
        };
        path.push(index);
        gutters_in(child, path, child_origin, child_area, chrome, gutters);
        path.pop();

        given += share;
        offset += share;
        if index + 1 != split.children.len() {
            // The boundary between two children is the child's own last cells: a column
            // between side-by-side siblings, the statusline row of a stacked one.
            let rect = match axis {
                Axis::Columns if gap > 0 => Some(GridRect::from_origin_and_size(
                    (origin.0 + offset, origin.1).into(),
                    (gap, area.height).into(),
                )),
                Axis::Rows if chrome.statusline > 0 => Some(GridRect::from_origin_and_size(
                    (origin.0, origin.1 + offset.saturating_sub(chrome.statusline)).into(),
                    (area.width, chrome.statusline.min(share)).into(),
                )),
                _ => None,
            };
            if let Some(rect) = rect {
                gutters.push(Gutter {
                    rect,
                    path: path.clone(),
                    index,
                    axis,
                    size: share,
                    owner: first_window(child),
                });
            }
            offset += gap;
        }
    }
}

/// The split at `path`, if there is one.
fn split_at_ref<'a>(node: &'a Node, path: &[usize]) -> Option<&'a Split> {
    let mut node = node;
    for index in path {
        let Node::Split(split) = node else {
            return None;
        };
        node = split.children.get(*index)?;
    }
    match node {
        Node::Split(split) => Some(split),
        Node::Leaf(_) => None,
    }
}

/// Assigns `origin`/`area` of the canvas to `node`, recursively.
///
/// `separator` cells are kept between siblings, so a split of `k` children gives away
/// `k - 1` cells to the client. The last child still takes the remainder, which is what
/// keeps the children of a split covering their parent exactly.
fn assign_rects(
    node: &Node,
    origin: (u64, u64),
    area: Size,
    separator: u64,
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
            // Only side-by-side children need a separator: stacked ones are already
            // divided by the statusline of the window above.
            let gap = match axis {
                Axis::Columns => separator,
                Axis::Rows => 0,
            };
            let gaps = split.children.len().saturating_sub(1) as u64;
            let extent = area.along(axis);
            let available = extent.saturating_sub(gaps.saturating_mul(gap));
            // `given` counts cells handed to children, `offset` counts the whole extent
            // consumed, separators included: the two differ by the gaps so far.
            let mut given = 0;
            let mut offset = 0;
            for (index, child) in split.children.iter().enumerate() {
                let share = if index + 1 == split.children.len() {
                    available.saturating_sub(given) // the remainder goes to the last child
                } else {
                    available.saturating_mul(weights[index]) / total
                };
                let child_area = match axis {
                    Axis::Rows => Size::new(area.width, share),
                    Axis::Columns => Size::new(share, area.height),
                };
                let child_origin = match axis {
                    Axis::Rows => (origin.0, origin.1 + offset),
                    Axis::Columns => (origin.0 + offset, origin.1),
                };
                assign_rects(child, child_origin, child_area, separator, rects);
                given += share;
                offset += share + if index + 1 == split.children.len() { 0 } else { gap };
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

    fn rect(layout: &Layout, canvas: Size, grid: u64) -> (u64, u64, u64, u64) {
        let rect = layout.rects(canvas)[&grid];
        (rect.min.x, rect.min.y, rect.max.x - rect.min.x, rect.max.y - rect.min.y)
    }

    const CANVAS: Size = Size { width: 80, height: 24 };

    #[test]
    fn a_single_window_fills_the_canvas() {
        let mut layout = Layout::new();
        assert!(layout.upsert(1, 2));

        assert_eq!((0, 0, 80, 24), rect(&layout, CANVAS, 2));
    }

    #[test]
    fn a_tree_that_is_taken_and_placed_again_lays_out_the_same() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.split(2, 3, 6, Edge::Right);
        let before = layout.rects(CANVAS);
        let leaves = layout.leaves();

        let tree = layout.take_tree().unwrap();
        layout.place_tree(tree);

        assert_eq!(before, layout.rects(CANVAS));
        assert_eq!(leaves, layout.leaves());
    }

    #[test]
    fn a_tree_says_which_windows_it_holds() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);

        let tree = layout.take_tree().unwrap();

        assert!(Layout::tree_holds(&tree, 1));
        assert!(Layout::tree_holds(&tree, 2));
        assert!(!Layout::tree_holds(&tree, 3));
    }

    #[test]
    fn the_focus_target_is_the_window_the_cursor_was_last_in() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);

        layout.mark_current(2);

        assert_eq!(layout.focus_target(), Some(2));
    }

    #[test]
    fn the_focus_target_falls_back_when_the_current_window_left() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.mark_current(2);

        layout.remove(4);

        assert_eq!(layout.focus_target(), Some(1));
    }

    #[test]
    fn an_empty_layout_has_no_focus_target() {
        assert_eq!(Layout::new().focus_target(), None);
    }

    #[test]
    fn adopting_a_second_window_gives_it_a_share_of_the_last_one() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);

        assert!(layout.adopt(2, 4));

        // Two windows that were each alone on their canvas now share this one.
        assert_eq!((0, 0, 40, 24), rect(&layout, CANVAS, 2));
        assert_eq!((40, 0, 40, 24), rect(&layout, CANVAS, 4));
    }

    #[test]
    fn adopting_a_window_the_tree_holds_only_refreshes_its_grid() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);

        assert!(layout.adopt(1, 6));

        assert_eq!(layout.leaves().len(), 1);
        assert_eq!(layout.leaves()[0].grid, 6);
    }

    #[test]
    fn a_vertical_split_divides_columns() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        assert!(layout.split(1, 2, 4, Edge::Left));

        // The new window asked to go left, so it is the first column.
        assert_eq!((0, 0, 40, 24), rect(&layout, CANVAS, 4));
        assert_eq!((40, 0, 40, 24), rect(&layout, CANVAS, 2));
    }

    fn with_separators() -> Layout {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 1, separator: 1 });
        layout
    }

    #[test]
    fn a_side_by_side_pair_has_one_gutter_between_it() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);

        let gutters = layout.gutters(CANVAS);
        assert_eq!(1, gutters.len());
        let gutter = &gutters[0];
        // The separators are one cell each, so the panes are 39 and 40 wide and the cell
        // between them is the gutter.
        assert_eq!(
            (39, 0, 1, 24),
            (
                gutter.rect.min.x,
                gutter.rect.min.y,
                gutter.rect.max.x - gutter.rect.min.x,
                gutter.rect.max.y - gutter.rect.min.y
            )
        );
        assert!(gutter.path.is_empty());
        assert_eq!(0, gutter.index);
        assert_eq!(Axis::Columns, gutter.axis);
        assert_eq!(39, gutter.size);
    }

    #[test]
    fn a_stacked_pair_has_a_gutter_on_the_statusline_row() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);

        // The boundary is the statusline row of the window above, which is the last row of
        // its rectangle, so it reaches from 11 to 12.
        let gutters = layout.gutters(CANVAS);
        assert_eq!(1, gutters.len());
        assert_eq!(
            (0, 11, 80, 1),
            (
                gutters[0].rect.min.x,
                gutters[0].rect.min.y,
                gutters[0].rect.max.x,
                gutters[0].rect.max.y - gutters[0].rect.min.y
            )
        );
        assert_eq!(Axis::Rows, gutters[0].axis);
        assert_eq!(12, gutters[0].size);
        // It is not drawn as a separator: the statusline strip already covers it.
        assert!(layout.gutters(CANVAS).iter().all(|gutter| gutter.axis != Axis::Columns));
    }

    #[test]
    fn a_statusline_drag_resizes_the_window_above() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.settle(CANVAS);

        // Three rows taller for the upper window, taken from the one below.
        assert!(layout.resize_child(&[], 0, 15, 1));
        assert_eq!((0, 0, 80, 15), rect(&layout, CANVAS, 2));
        assert_eq!((0, 15, 80, 9), rect(&layout, CANVAS, 4));
        // The gutter followed the boundary down.
        assert_eq!(14, layout.gutters(CANVAS)[0].rect.min.y);
    }

    #[test]
    fn a_stacked_gutter_keeps_a_row_for_the_window_below() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.settle(CANVAS);

        assert!(layout.resize_child(&[], 0, 400, 1));
        assert_eq!(23, rect(&layout, CANVAS, 2).3);
        assert_eq!(1, rect(&layout, CANVAS, 4).3);
    }

    #[test]
    fn a_gutter_knows_the_split_it_belongs_to() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(4, 5, 6, Edge::Below);

        let gutters = layout.gutters(CANVAS);
        assert_eq!(1, gutters.len());
        // The new split nests inside the second column, so the outer gutter points at the
        // outer split and the child before it.
        assert!(gutters[0].path.is_empty());
        assert_eq!(0, gutters[0].index);
    }

    #[test]
    fn a_gutter_drag_grows_the_child_before_it() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.settle(CANVAS);

        // Three cells wider, and the sibling gives them up.
        assert!(layout.resize_child(&[], 0, 42, 1));
        let first = rect(&layout, CANVAS, 2);
        let second = rect(&layout, CANVAS, 4);
        assert_eq!(42, first.2);
        assert_eq!(37, second.2);
        // The gutter moved with the boundary rather than staying put.
        assert_eq!(42, layout.gutters(CANVAS)[0].rect.min.x);
    }

    #[test]
    fn a_gutter_drag_keeps_a_cell_for_every_other_child() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);
        layout.settle(CANVAS);

        // Well past the right edge: the other two keep a cell each rather than vanishing.
        assert!(layout.resize_child(&[], 0, 500, 1));
        let widths: Vec<u64> =
            [2, 4, 6].iter().map(|grid| rect(&layout, CANVAS, *grid).2).collect();
        assert_eq!(76, widths[0]);
        assert!(widths[1] >= 1 && widths[2] >= 1);
    }

    #[test]
    fn a_dragged_gutter_leaves_every_child_its_floor() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.settle(CANVAS);

        // Past the left edge: the child the gutter sits after stops at its floor and the
        // sibling keeps everything it had, where a request would have taken it to one cell.
        assert!(layout.resize_child(&[], 0, 1, 8));
        let widths: Vec<u64> = [2, 4].iter().map(|grid| rect(&layout, CANVAS, *grid).2).collect();
        assert_eq!(vec![8, 71], widths);

        // And past the right edge, the sibling that gives cells away keeps its floor.
        assert!(layout.resize_child(&[], 0, 500, 8));
        let widths: Vec<u64> = [2, 4].iter().map(|grid| rect(&layout, CANVAS, *grid).2).collect();
        assert_eq!(vec![71, 8], widths);
    }

    #[test]
    fn a_dragged_gutter_leaves_a_lopsided_split_the_same_floor() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(1, 4, 6, Edge::Right);
        layout.settle(CANVAS);
        // One wide child and two narrow ones: scaling what is left by proportion alone would
        // leave the narrow ones with a cell each.
        assert!(layout.resize_child(&[], 0, 70, 1));

        assert!(layout.resize_child(&[], 0, 1, 8));
        let widths: Vec<u64> =
            [2, 4, 6].iter().map(|grid| rect(&layout, CANVAS, *grid).2).collect();
        assert_eq!(8, widths[0]);
        assert!(widths[1] >= 8 && widths[2] >= 8, "{widths:?}");
        // Two separator columns taken out of the eighty, as before the drag.
        assert_eq!(78, widths.iter().sum::<u64>());
    }

    #[test]
    fn a_dragged_gutter_takes_the_largest_floor_the_split_can_afford() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        let narrow = Size { width: 12, height: 24 };
        layout.settle(narrow);

        // Twelve columns cannot hold two eight-cell floors, so the floor is what they can
        // hold between them rather than one cell for the dragged child.
        assert!(layout.resize_child(&[], 0, 1, 8));
        let widths: Vec<u64> = [2, 4].iter().map(|grid| rect(&layout, narrow, *grid).2).collect();
        assert_eq!(vec![5, 6], widths);
    }

    #[test]
    fn a_gutter_drag_needs_a_split_that_exists() {
        let mut layout = with_separators();
        layout.upsert(1, 2);
        layout.settle(CANVAS);

        assert!(!layout.resize_child(&[], 0, 10, 1));
        // A window is not a split: there is nothing there to divide.
        assert!(!layout.resize_child(&[0], 0, 10, 1));
    }

    #[test]
    fn a_horizontal_split_divides_rows() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);

        assert_eq!((0, 0, 80, 12), rect(&layout, CANVAS, 2));
        assert_eq!((0, 12, 80, 12), rect(&layout, CANVAS, 4));
    }

    #[test]
    fn a_split_on_the_same_axis_becomes_a_sibling() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);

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
    fn a_window_is_announced_once_and_keeps_its_share() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        // A split is even.
        assert_eq!((0, 0, 40, 24), rect(&layout, CANVAS, 2));

        // win_pos announces the same windows again, and may hand out a new grid for one.
        assert!(layout.upsert(1, 2));
        assert!(layout.upsert(2, 4));
        assert_eq!((0, 0, 40, 24), rect(&layout, CANVAS, 2));
        assert_eq!((40, 0, 40, 24), rect(&layout, CANVAS, 4));

        assert!(layout.upsert(2, 9));
        assert_eq!((40, 0, 40, 24), rect(&layout, CANVAS, 9));
    }

    #[test]
    fn an_unknown_window_is_not_added() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);

        // Without a split request the tree has nowhere to put it; the caller reports
        // this rather than growing the layout from a guess.
        assert!(!layout.upsert(2, 4));
        assert_eq!(1, layout.leaves().len());
    }

    #[test]
    fn settle_makes_the_sizes_add_up_to_the_canvas() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        // Tiling a taller canvas leaves the tree with sizes that fill it.
        layout.settle(Size::new(80, 40));

        let heights: u64 = layout.leaves().iter().map(|leaf| leaf.size.height).sum();
        assert_eq!(40, heights);

        // Splitting again divides those real cells, not the guess they replaced.
        assert!(layout.split(2, 3, 6, Edge::Below));
        let heights: Vec<u64> = layout.leaves().iter().map(|leaf| leaf.size.height).collect();
        assert_eq!(vec![20, 10, 10], heights);
    }

    #[test]
    fn a_failed_split_leaves_the_tree_alone() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);

        assert!(!layout.split(99, 2, 4, Edge::Below));
        assert_eq!(1, layout.leaves().len());
    }

    #[test]
    fn nested_splits_keep_their_area() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        // Window 1 gets a row below it, then a column to its right. The column split
        // applies to window 1 only, the way Neovim splits the window that has the
        // cursor, not the whole row.
        layout.split(1, 2, 4, Edge::Below);
        layout.split(1, 1, 6, Edge::Right);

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
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.remove(4);

        assert_eq!((0, 0, 80, 24), rect(&layout, CANVAS, 2));
        assert_eq!(1, layout.leaves().len());
    }

    #[test]
    fn removing_the_only_window_empties_the_layout() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        assert!(layout.remove(2));

        assert!(layout.leaves().is_empty());
        assert!(!layout.remove(2));
    }

    #[test]
    fn removing_a_leaf_collapses_its_split() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.split(1, 1, 6, Edge::Right);
        layout.remove(4);

        assert!(matches!(layout.root, Some(Node::Split(Split { axis: Axis::Columns, .. }))));
    }

    #[test]
    fn rects_cover_the_canvas_without_overlapping() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Below);

        let rects = layout.rects(CANVAS);
        let area: u64 = rects.values().map(|r| (r.max.x - r.min.x) * (r.max.y - r.min.y)).sum();
        assert_eq!(CANVAS.width * CANVAS.height, area, "rects must tile the canvas");
    }

    #[test]
    fn a_neighbor_is_the_window_that_shares_the_edge() {
        let mut layout = Layout::new();
        // Window 1 keeps the left column whole; the right column holds two rows.
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Below);

        assert_eq!(Some(2), layout.neighbor(CANVAS, 2, Edge::Right, 1, (0, 0)));
        // The left column is full height, so it has no neighbour below.
        assert_eq!(None, layout.neighbor(CANVAS, 2, Edge::Below, 1, (0, 0)));
        assert_eq!(Some(1), layout.neighbor(CANVAS, 4, Edge::Left, 1, (0, 0)));
        assert_eq!(Some(3), layout.neighbor(CANVAS, 4, Edge::Below, 1, (0, 0)));
        // Nothing is right of the rightmost column.
        assert_eq!(None, layout.neighbor(CANVAS, 4, Edge::Right, 1, (0, 0)));
    }

    #[test]
    fn the_cursor_decides_between_windows_on_the_same_edge() {
        let mut layout = Layout::new();
        // Two rows on the left, one full-height column on the right.
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(1, 3, 6, Edge::Below);

        // The left column is the first window; it splits into two rows.
        let top = layout.rects(CANVAS)[&2];
        // Moving left from the right column picks the row the cursor is on.
        let right = layout.rects(CANVAS)[&4];
        let upper = (right.min.x, top.min.y + 1);
        let lower = (right.min.x, top.max.y + 1);
        assert_eq!(Some(1), layout.neighbor(CANVAS, 4, Edge::Left, 1, upper));
        assert_eq!(Some(3), layout.neighbor(CANVAS, 4, Edge::Left, 1, lower));
    }

    #[test]
    fn a_neighbor_counts_steps() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);

        // Three columns, so two steps right from the first column is the third window.
        assert_eq!(Some(2), layout.neighbor(CANVAS, 2, Edge::Right, 1, (0, 0)));
        assert_eq!(Some(3), layout.neighbor(CANVAS, 2, Edge::Right, 2, (0, 0)));
        // More steps than there are columns finds nothing, rather than wrapping around.
        assert_eq!(None, layout.neighbor(CANVAS, 2, Edge::Right, 3, (0, 0)));
    }

    #[test]
    fn a_separator_is_kept_between_siblings() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 0, separator: 1 });
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);

        let left = layout.rects(CANVAS)[&2];
        let right = layout.rects(CANVAS)[&4];
        // One cell of the canvas goes to the separator that will be drawn between them.
        assert_eq!((0, 0, 39, 24), (left.min.x, left.min.y, left.max.x, left.max.y));
        assert_eq!((40, 0, 80, 24), (right.min.x, right.min.y, right.max.x, right.max.y));
    }

    #[test]
    fn a_separator_between_every_pair_of_siblings() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 0, separator: 1 });
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);

        let rects = layout.rects(CANVAS);
        // Three columns give away two cells, so the panes cover 78 of the 80 columns.
        let covered: u64 = rects.values().map(|r| r.max.x - r.min.x).sum();
        assert_eq!(78, covered);
        let area: u64 = rects.values().map(|r| (r.max.x - r.min.x) * (r.max.y - r.min.y)).sum();
        assert_eq!(78 * 24, area, "panes must not overlap");
    }

    #[test]
    fn stacked_windows_need_no_separator() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 1, separator: 1 });
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.settle(CANVAS);

        let upper = layout.rects(CANVAS)[&2];
        let lower = layout.rects(CANVAS)[&4];
        // The upper window's statusline is the row between the two, so the windows meet
        // with no spare row and no overlapping cell.
        assert_eq!(upper.max.y, lower.min.y);
        assert_eq!(12, upper.max.y - upper.min.y);
        assert_eq!(24, lower.max.y);
    }

    #[test]
    fn a_gutter_names_the_window_it_belongs_to() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 0, separator: 1 });
        layout.upsert(1, 2);
        // Window 1 keeps its grid and window 3 is the new one on its right.
        layout.split(1, 3, 4, Edge::Right);

        let gutters = layout.gutters(CANVAS);

        // A column belongs to the window on its left, which is the one whose `'fillchars'`
        // and `WinSeparator` Neovim would have drawn it with.
        assert_eq!(Some(1), gutters[0].owner);
    }

    #[test]
    fn separators_are_the_cells_no_window_gets() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 0, separator: 1 });
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);

        let separators: Vec<GridRect<u64>> = layout
            .gutters(CANVAS)
            .into_iter()
            .filter(|gutter| gutter.axis == Axis::Columns)
            .map(|gutter| gutter.rect)
            .collect();
        assert_eq!(2, separators.len());

        // Each gutter sits exactly between two panes and spans the whole height.
        let rects = layout.rects(CANVAS);
        let mut edges: Vec<(u64, u64)> = rects.values().map(|r| (r.min.x, r.max.x)).collect();
        edges.sort();
        assert_eq!((0, 26), edges[0]);
        assert_eq!((separators[0].min.x, separators[0].max.x), (26, 27));
        assert_eq!((27, 53), edges[1]);
        assert_eq!((separators[1].min.x, separators[1].max.x), (53, 54));
        assert_eq!((54, 80), edges[2]);
        assert_eq!(24, separators[1].max.y - separators[1].min.y);
    }

    #[test]
    fn a_statusline_is_kept_below_every_window() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 1, separator: 0 });
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.settle(CANVAS);

        for grid in [2, 4] {
            let text = layout.text_rect(layout.rects(CANVAS)[&grid]);
            // The window covers 12 rows; its grid gets 11 of them and keeps the last for
            // the statusline.
            assert_eq!(11, text.max.y - text.min.y);
        }
        // The second window's statusline is the last row of the canvas, not below it.
        let below = layout.rects(CANVAS)[&4];
        assert_eq!(text_rect_bottom(&layout, 4), below.max.y - 1);
    }

    #[test]
    fn a_tab_strip_is_kept_above_every_window() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 1, statusline: 1, separator: 0 });
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.settle(CANVAS);

        for grid in [2, 4] {
            let area = layout.rects(CANVAS)[&grid];
            let text = layout.text_rect(area);
            // The row above the text is the strip, the row below it the statusline.
            assert_eq!(area.min.y + 1, text.min.y);
            assert_eq!(area.max.y - 1, text.max.y);
            assert_eq!(10, text.max.y - text.min.y);
        }
    }

    #[test]
    fn a_window_with_room_for_one_row_keeps_its_statusline_first() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 1, statusline: 1, separator: 0 });
        layout.upsert(1, 2);

        // Two rows: the statusline is older than the tab strip, so it is the one kept, and
        // the text still gets a row of its own.
        let text = layout.text_rect(layout.rects(Size::new(80, 2))[&2]);
        assert_eq!(0, text.min.y);
        assert_eq!(1, text.max.y);

        // One row cannot hold chrome and text: the text stays.
        let text = layout.text_rect(layout.rects(Size::new(80, 1))[&2]);
        assert_eq!(0, text.min.y);
        assert_eq!(1, text.max.y);
    }

    #[test]
    fn a_window_too_short_to_have_a_statusline_keeps_its_text() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 1, separator: 0 });
        layout.upsert(1, 2);

        // One row: a statusline here would leave nothing to show.
        let one_row = layout.text_rect(layout.rects(Size::new(80, 1))[&2]);
        assert_eq!(1, one_row.max.y - one_row.min.y);
    }

    fn text_rect_bottom(layout: &Layout, grid: u64) -> u64 {
        let rect = layout.text_rect(layout.rects(CANVAS)[&grid]);
        rect.max.y
    }

    #[test]
    fn equalize_gives_every_window_the_same_share() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);
        layout.set_chrome(Chrome { tabline: 0, statusline: 0, separator: 1 });
        // A pane out of proportion, then a request for the sizes back.
        layout.resize(4, Size::new(60, 24));
        layout.settle(CANVAS);

        layout.equalize();
        let rects = layout.rects(CANVAS);
        let mut widths: Vec<u64> = rects.values().map(|rect| rect.max.x - rect.min.x).collect();
        widths.sort();
        assert_eq!(vec![26, 26, 26], widths);
    }

    #[test]
    fn resize_gives_a_window_the_cells_it_asked_for() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Below);
        layout.settle(CANVAS);

        // `:resize 8` on the upper window: it takes 8 rows, the other keeps the rest.
        assert!(layout.resize(2, Size::new(80, 8)));
        layout.settle(CANVAS);
        let upper = layout.rects(CANVAS)[&2];
        assert_eq!(8, upper.max.y - upper.min.y);
        assert_eq!(CANVAS.height, layout.rects(CANVAS)[&4].max.y);
    }

    #[test]
    fn resizing_a_nested_window_moves_its_whole_column() {
        let mut layout = Layout::new();
        layout.set_chrome(Chrome { tabline: 0, statusline: 0, separator: 1 });
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        // The right column holds two stacked windows; the left column one.
        layout.split(2, 3, 6, Edge::Below);
        layout.settle(CANVAS);

        // A width belongs to the column split, even for a window nested inside it, so
        // both rows of the right column move together.
        assert!(layout.resize(6, Size::new(20, 12)));
        let rects = layout.rects(CANVAS);
        assert_eq!(20, rects[&6].max.x - rects[&6].min.x);
        assert_eq!(20, rects[&4].max.x - rects[&4].min.x, "both rows of the column");
        assert_eq!(CANVAS.width - 1 - 20, rects[&2].max.x, "the other column gives way");
    }

    #[test]
    fn resize_of_an_unknown_window_is_ignored() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);

        assert!(!layout.resize(99, Size::new(10, 10)));
    }

    #[test]
    fn a_window_moves_to_the_edge_it_asked_for() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);
        layout.set_chrome(Chrome { tabline: 0, statusline: 0, separator: 1 });
        layout.settle(CANVAS);

        // The middle window goes to the far left.
        assert!(layout.move_to_edge(4, Edge::Left));
        let rects = layout.rects(CANVAS);
        let left = rects[&4];
        assert_eq!(0, left.min.x);
        let middle = rects[&2];
        assert_eq!(left.max.x + 1, middle.min.x, "the separator stays between them");
        assert_eq!(3, layout.leaves().len(), "no window is lost on the way");
    }

    #[test]
    fn moving_the_only_window_nowhere_is_harmless() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);

        assert!(!layout.move_to_edge(1, Edge::Left));
        assert_eq!(1, layout.leaves().len());
    }

    #[test]
    fn exchange_swaps_a_window_with_the_next_one() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);
        layout.settle(CANVAS);

        let before: Vec<u64> = {
            let mut ordered: Vec<(u64, u64)> =
                layout.rects(CANVAS).into_iter().map(|(grid, rect)| (rect.min.x, grid)).collect();
            ordered.sort();
            ordered.into_iter().map(|(_, grid)| grid).collect()
        };
        assert_eq!(vec![2, 4, 6], before);

        assert!(layout.exchange(2, 1));
        let after: Vec<u64> = {
            let mut ordered: Vec<(u64, u64)> =
                layout.rects(CANVAS).into_iter().map(|(grid, rect)| (rect.min.x, grid)).collect();
            ordered.sort();
            ordered.into_iter().map(|(_, grid)| grid).collect()
        };
        assert_eq!(vec![4, 2, 6], after, "the first two swapped places");
    }

    #[test]
    fn rotate_downward_moves_the_first_window_to_the_second_place() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.split(1, 2, 4, Edge::Right);
        layout.split(2, 3, 6, Edge::Right);

        // Direction 0 is `CTRL-W r`, which the server describes as "the first window
        // becomes the second one" — the same way its own frame turns.
        assert!(layout.rotate(2, 0, 1));
        let Some(Node::Split(ref split)) = layout.root else {
            panic!("expected a split");
        };
        let order: Vec<u64> = split
            .children
            .iter()
            .map(|child| match child {
                Node::Leaf(leaf) => leaf.grid,
                Node::Split(_) => 0,
            })
            .collect();
        assert_eq!(vec![6, 2, 4], order);

        // The other way puts it back.
        assert!(layout.rotate(2, 1, 1));
        let Some(Node::Split(ref split)) = layout.root else {
            panic!("expected a split");
        };
        let order: Vec<u64> = split
            .children
            .iter()
            .map(|child| match child {
                Node::Leaf(leaf) => leaf.grid,
                Node::Split(_) => 0,
            })
            .collect();
        assert_eq!(vec![2, 4, 6], order);
    }

    #[test]
    fn reshaping_a_lone_window_does_nothing() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);

        assert!(!layout.exchange(2, 1));
        assert!(!layout.rotate(2, 0, 1));
    }

    #[test]
    fn unknown_edges_are_rejected() {
        assert_eq!(Some(Edge::Left), Edge::from_flags(3));
        assert_eq!(None, Edge::from_flags(9));
    }

    #[test]
    fn clearing_forgets_the_set() {
        let mut layout = Layout::new();
        layout.upsert(1, 2);
        layout.clear();

        assert!(layout.rects(CANVAS).is_empty());
    }
}
