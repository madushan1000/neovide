mod cmdline;
mod cursor;
mod draw_command_batcher;
mod grid;
mod intro;
mod layout;
mod messages;
#[cfg(target_os = "macos")]
mod scrollbar;
mod style;
mod window;

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::thread;

use cmdline::Cmdline;
pub use cursor::Cursor;
pub use cursor::CursorMode;
pub use cursor::CursorShape;
pub use draw_command_batcher::DrawCommandBatcher;
use intro::IntroMessageExtender;
use intro::IntroProcessing;
use layout::Axis;
use layout::Chrome;
use layout::Edge;
use layout::Layout;
use layout::Leaf;
use layout::Node;
pub use layout::Size;
use log::debug;
use log::error;
use log::trace;
use log::warn;
use messages::Messages;
#[cfg(target_os = "macos")]
pub use scrollbar::ScrollbarGrid;
#[cfg(target_os = "macos")]
pub use scrollbar::ScrollbarSnapshot;
#[cfg(target_os = "macos")]
use scrollbar::retain_tiled_focus;
#[cfg(target_os = "macos")]
use scrollbar::update_window_metadata;
use skia_safe::Color4f;
pub use style::Colors;
pub use style::Style;
pub use style::UnderlineStyle;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::mpsc::unbounded_channel;
use unicode_width::UnicodeWidthChar;
pub use window::*;
use winit::event_loop::EventLoopProxy;
use winit::window::Theme;

use crate::bridge::EditorMode;
use crate::bridge::GridLineCell;
use crate::bridge::GuiOption;
use crate::bridge::GutterDrag;
use crate::bridge::MessageKind;
use crate::bridge::NeovimHandler;
use crate::bridge::ParallelCommand;
use crate::bridge::RedrawEvent;
#[cfg(target_os = "macos")]
use crate::bridge::ScrollbarWindowMetadata;
use crate::bridge::StartupMessage;
use crate::bridge::StatuslineRun;
use crate::bridge::StatuslineStyle;
use crate::bridge::StyledContent;
use crate::bridge::TabCommand;
use crate::bridge::TabDrag;
use crate::bridge::TabLabel;
use crate::bridge::WindowAnchor;
use crate::bridge::WindowLayoutRequest;
use crate::bridge::get_active_handler;
use crate::bridge::send_ui;
use crate::bridge::unpack_color;
use crate::clipboard::ClipboardHandle;
use crate::cmd_line::CmdLineSettings;
use crate::profiling::tracy_named_frame;
use crate::profiling::tracy_zone;
use crate::renderer::DrawCommand;
use crate::renderer::WindowDrawCommand;
use crate::renderer::rendered_window::BASE_GRID_ID;
use crate::running_tracker::RunningTracker;
use crate::settings::Settings;
use crate::units::GridPos;
use crate::units::GridRect;
use crate::units::GridSize;
use crate::window::CanvasUse;
use crate::window::EventPayload;
use crate::window::SessionId;
use crate::window::UserEvent;
use crate::window::WindowCommand;
use crate::window::WindowSettings;
pub const MSG_ZINDEX: u64 = 200; // See the documenation for nvim_open_win

fn styled_content_to_plain_text(content: StyledContent) -> String {
    content.into_iter().map(|(_, text)| text).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupMessageCapture {
    BeforeFirstGrid,
    UntilFirstFlush(StartupFlushReason),
    RestoringMessageUi,
    MessageUiRestored,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartupFlushReason {
    Prompt,
    FirstGrid,
}

impl StartupMessageCapture {
    fn is_active(self) -> bool { self != Self::Finished }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortOrder {
    pub z_index: u64,
    composition_order: u64,
}

impl Ord for SortOrder {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // The windows are sorted primarily by z_index, and inside the z_index by
        // composition_order. The composition_order is the window creation order with the special
        // case that every time a floating window is activated it gets the highest priority for
        // its z_index.
        let a = (self.z_index, (self.composition_order as i64));
        let b = (other.z_index, (other.composition_order as i64));
        a.cmp(&b)
    }
}

impl PartialOrd for SortOrder {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AnchorInfo {
    pub anchor_grid_id: u64,
    pub anchor_type: WindowAnchor,
    pub anchor_left: f64,
    pub anchor_top: f64,
    /// The offsets are from the canvas's own top left, not from the anchor window's corner.
    ///
    /// True for a float a plugin configured with `relative = 'editor'` under a client-owned
    /// layout: the anchor grid names the canvas the float belongs on, and the offsets are the
    /// plugin's own, so adding the anchor's position would place a float that centres itself
    /// for the whole editor wherever the anchor window happens to be.
    pub editor_relative: bool,
    pub sort_order: SortOrder,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug)]
struct MatchParenCandidate {
    row: u64,
    column: u64,
    text: Option<String>,
    is_cursor: bool,
}

/// What a drag on a separator is moving.
///
/// The press decides it: which split the gutter belongs to, and which of its children the
/// drag grows. The size is the child's extent when the drag started, so the pointer's
/// travel is measured from there rather than accumulating rounding on every move.
#[derive(Clone, Debug, PartialEq, Eq)]
struct GutterDragState {
    path: Vec<usize>,
    index: usize,
    /// The axis the boundary is crossed along: a column gutter moves sideways, the
    /// statusline row of a stacked window moves up and down.
    axis: Axis,
    start_size: u64,
}

/// The pill a dragged tab is drawn in: its title, carried under the pointer.
///
/// The cells are the strip's own, copied when the tab is picked, so the pill reads as the
/// tab does — same title, same close glyph, same colours. Only its position changes while it
/// is carried, which is one `Position` command: the cells are drawn once.
#[derive(Clone, Debug, PartialEq)]
struct TabPill {
    canvas: u64,
    /// How far into the pill the pointer holds it, in cells, so it does not jump on pick.
    grab: u64,
    /// Where the pointer was last seen, in canvas cells. Outside the canvas is fine.
    at: (f64, f64),
    width: u64,
    /// The tab's own text, which the pill is drawn of. The image the compositor carries
    /// past the edge of the canvas is drawn of it too.
    title: String,
    /// The buffer the tab shows: the tab itself, for a drop to name it by.
    buffer: u64,
    /// Whether the window layer was asked to carry the tab already: the compositor draws it
    /// from then on, wherever the pointer goes.
    offered: bool,
    /// Whether the tab may be torn off into an OS window opened for it.
    ///
    /// A tear-off takes the window itself when the tab is its group's last one, so the canvas
    /// it came from would have nothing left to draw on it — and the OS window that shows it
    /// would sit there empty. Two things leave something behind: a second tab in the group,
    /// which becomes what the window shows, and a second window on the canvas, which keeps the
    /// canvas drawn. A last tab on a canvas of one window may not be torn off. Dropping it on a
    /// window that already exists is not a tear-off, and stays allowed.
    may_tear_off: bool,
}

impl TabPill {
    /// One cell of the pill, in the tab's own colours so it reads as the tab does.
    fn cell(text: impl Into<String>, style: u64) -> GridLineCell {
        GridLineCell { text: text.into(), highlight_id: Some(style), repeat: None }
    }
}

#[cfg(target_os = "macos")]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum MatchParenKind {
    Paren,
    Bracket,
    Brace,
    Angle,
}

impl WindowAnchor {
    fn modified_top_left(
        &self,
        grid_left: f64,
        grid_top: f64,
        width: u64,
        height: u64,
    ) -> (f64, f64) {
        match self {
            WindowAnchor::NorthWest => (grid_left, grid_top),
            WindowAnchor::NorthEast => (grid_left - width as f64, grid_top),
            WindowAnchor::SouthWest => (grid_left, grid_top - height as f64),
            WindowAnchor::SouthEast => (grid_left - width as f64, grid_top - height as f64),
            WindowAnchor::Absolute => (grid_left, grid_top),
        }
    }
}

/// Rows the command line takes at the bottom of the canvas, kept out of the layout.
///
/// `'cmdheight'` is what Neovim would use, but the client draws its own chrome: until the
/// cmdline is drawn from `ext_cmdline` this mirrors the single row Neovim still shows.
const CMDLINE_ROWS: u64 = 1;

/// Grid ids for the strips this client draws itself.
///
/// Neovim's grid handles are not the small numbers they look like: a window grid can be
/// `1001000`, which is exactly what a strip of window `1000` would be called if the two
/// namespaces were close. They start at `1 << 40` here, high enough that no handle Neovim
/// hands out can reach them, and each kind gets a range of its own so the predicates below
/// stay range checks.
pub(crate) const CHROME_GRID_BASE: u64 = 1 << 40;

/// Style ids for the colours this client resolves itself.
///
/// Neovim's attribute ids come from `hl_attr_define`; the statusline is drawn from colours
/// the client looks up, so those styles are registered under ids of their own.
const CHROME_STYLE_BASE: u64 = 1 << 50;

/// Grid ids for separator strips: they belong to no window, so they get their own range.
pub(crate) const SEPARATOR_GRID_BASE: u64 = 1 << 41;

/// How many ids one canvas's separators take, so two canvases cannot collide.
///
/// A canvas has at most one separator per pane, so a stride of a million is far past what a
/// layout can hold; the point of the number is that `separator_grid` can assert the id stays
/// inside the separator range instead of overlapping the next canvas's.
const SEPARATOR_STRIDE: u64 = 1 << 20;

/// Fewest columns a pane keeps when a separator is dragged past it.
///
/// A drag is the pointer's to make, so nothing else limits it: without a floor one flick
/// leaves a pane too narrow to read. Eight cells is room for a gutter column, a couple of
/// digits of line number and a word — the smallest pane that still says what it is.
const MIN_DRAG_COLUMNS: u64 = 8;

/// Fewest rows a pane keeps when a statusline is dragged past it.
///
/// Rows are counted the way the tree counts a child, which is the pane's own chrome as well
/// as its text: the row its tab strip is drawn in, two rows of text, and the row its
/// statusline is drawn in. Two rows of text is what still shows a line and the one after it,
/// which is the least that reads as a pane rather than a strip.
const MIN_DRAG_ROWS: u64 = 4;

/// Grid ids for the row the command line is drawn in: one strip per canvas.
const CMDLINE_GRID_BASE: u64 = 1 << 42;

/// The footer strip of the default canvas.
pub(crate) const CMDLINE_GRID_ID: u64 = CMDLINE_GRID_BASE;

/// Grid ids for the band messages are drawn in: one band per canvas, and messages stack
/// within it.
const MESSAGE_GRID_BASE: u64 = 1 << 43;

/// Grid ids for the tab strip above a window: one strip per window, like its statusline.
pub(crate) const TABLINE_GRID_BASE: u64 = 1 << 44;

/// The grid a dragged tab is drawn in, under the pointer.
///
/// One pill at a time, so one id. It sits above every other strip because it is drawn over
/// them: the windows of a canvas are drawn in grid-id order, and the pill's subject is the
/// strip it was lifted from.
pub(crate) const DRAG_PILL_GRID_ID: u64 = 1 << 45;

/// Grid ids for the outline a tab drag draws around the pane it would land in.
///
/// Four edges per canvas, so two canvases cannot collide. It sits above every strip that is
/// drawn, like the pill: it is feedback for a gesture, and covers the pane's own chrome.
const TAB_DROP_GRID_BASE: u64 = 1 << 46;

/// How many edges the outline around a pane has: one strip each.
const TAB_DROP_EDGES: u64 = 4;

/// The outline strip of `canvas` at `edge`, counted from the top and clockwise.
fn tab_drop_grid(canvas: u64, edge: u64) -> u64 {
    TAB_DROP_GRID_BASE + canvas * TAB_DROP_EDGES + edge
}

/// The statusline strip of the window with handle `window`.
///
/// A window belongs to exactly one canvas, so its handle already tells the strips apart — as
/// long as the handle fits the range, which the assertion says rather than assumes.
fn statusline_grid(window: u64) -> u64 {
    debug_assert!(
        window < SEPARATOR_GRID_BASE - CHROME_GRID_BASE,
        "window handle {window} does not fit the statusline range"
    );
    CHROME_GRID_BASE + window
}

/// The footer strip of `canvas`.
fn cmdline_grid(canvas: u64) -> u64 { CMDLINE_GRID_BASE + canvas }

/// The message band of `canvas`.
fn message_grid(canvas: u64) -> u64 { MESSAGE_GRID_BASE + canvas }

/// The tab strip of the window with handle `window`.
fn tabline_grid(window: u64) -> u64 {
    debug_assert!(
        window < DRAG_PILL_GRID_ID - TABLINE_GRID_BASE,
        "window handle {window} does not fit the tab strip range"
    );
    TABLINE_GRID_BASE + window
}

/// The separator strip at `index` on `canvas`.
///
/// Both numbers are bounded rather than trusted: the offset has to stay inside this canvas's
/// stride, and the whole id inside the separator range, or it would be read as another kind
/// of strip and one canvas's separator would draw over another's.
fn separator_grid(canvas: u64, index: usize) -> u64 {
    debug_assert!(
        (index as u64) < SEPARATOR_STRIDE,
        "canvas {canvas} has more separators than its id range holds"
    );
    let offset = canvas * SEPARATOR_STRIDE + index as u64;
    debug_assert!(
        offset < CMDLINE_GRID_ID - SEPARATOR_GRID_BASE,
        "separator {index} of canvas {canvas} does not fit the separator range"
    );
    SEPARATOR_GRID_BASE + offset
}

/// Whether `grid` is a strip this client draws itself: a statusline, a separator, the
/// command line or the message band.
///
/// None of them belongs to a Neovim window, so mouse events over one are the client's to
/// handle: they may not be forwarded, because Neovim has no grid by that name. Every
/// client-owned grid id is above every handle Neovim hands out, which start at 1.
pub fn is_chrome_grid(grid: u64) -> bool { grid >= CHROME_GRID_BASE }

/// Whether `grid` is one of the separator columns this client draws.
pub fn is_separator_grid(grid: u64) -> bool {
    (SEPARATOR_GRID_BASE..CMDLINE_GRID_ID).contains(&grid)
}

/// Whether `grid` is one of the statusline strips this client draws.
pub fn is_statusline_grid(grid: u64) -> bool {
    (CHROME_GRID_BASE..SEPARATOR_GRID_BASE).contains(&grid)
}

/// Whether `grid` is one of the tab strips this client draws.
pub fn is_tabline_grid(grid: u64) -> bool { (TABLINE_GRID_BASE..DRAG_PILL_GRID_ID).contains(&grid) }

/// Whether `grid` is the pill a dragged tab is carried in.
///
/// It is drawn over whatever the pointer is over, so it is not part of the layout: nothing
/// is ever clicked on it, and a drop has to see the strip the pill covers.
pub fn is_drag_pill_grid(grid: u64) -> bool { grid == DRAG_PILL_GRID_ID }

/// Whether `grid` is one of the outline strips a tab drag draws around a pane.
///
/// Feedback, drawn above every strip it covers — including the pane's own tab strip — so it
/// is not part of the layout either: a drop has to see the strip underneath, and a strip
/// that is answered for by the outline is a strip nothing can be dropped on.
pub fn is_tab_drop_grid(grid: u64) -> bool { grid >= TAB_DROP_GRID_BASE }

/// How many rows messages may take over the layout.
///
/// Neovim keeps its message area a couple of rows tall and lets older messages scroll
/// off; a client-owned layout has no such area, so the cap is what keeps a wall of
/// messages from hiding the buffer.
const MESSAGE_ROWS: u64 = 8;

/// One tab as it was drawn: the buffer it switches to, and the cells it covers.
///
/// The strip is drawn here, so a click on it has to be mapped back through what was drawn
/// rather than through a highlight id the server would know.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TabRun {
    buffer: u64,
    start: u64,
    end: u64,
    /// The cells the close glyph covers.
    ///
    /// Every tab has one, and it ends at the tab's edge, so the whole tail of the tab is a
    /// target rather than a single cell.
    close: Option<(u64, u64)>,
}

/// The text drawn on a tab: the name, a mark when the buffer has unsaved changes, and the
/// close glyph.
///
/// Every tab carries the glyph, not only the one its window shows: closing a tab that is not
/// on screen is a thing users do, and switching to it first to close it is a step nobody
/// wants. A group's last tab closes the group rather than being refused, so the glyph means
/// something on every tab there is.
fn tab_text(label: Option<&TabLabel>) -> String {
    // A buffer whose label has not arrived yet is still a tab: the strip says so, and the
    // name it has not been given is the one it has not got.
    let Some(label) = label else {
        return " [No Name] \u{d7} ".to_string();
    };
    let mark = if label.modified { " +" } else { "" };
    format!(" {}{mark} \u{d7} ", label.name)
}

/// Where the close glyph of [`tab_text`] starts, counted from the tab's first cell.
fn tab_close_start(label: Option<&TabLabel>) -> u64 {
    // The leading space, the name, the space in front of the glyph, and the modified mark
    // when there is one.
    let Some(label) = label else {
        return 2 + "[No Name]".len() as u64;
    };
    let mut column = 2 + label.name.chars().count() as u64;
    if label.modified {
        column += 2;
    }
    column
}

/// Where a tab dropped at `column` lands in `list`, once `moving` is taken out of it.
///
/// The side of the tab under the pointer decides, as it does everywhere else tabs are
/// dropped: past that tab's middle is after it, before it is before. A drop in the empty
/// part of the strip, past the last tab, goes to the end.
fn drop_index(list: &[u64], runs: &[TabRun], column: u64, moving: u64) -> usize {
    let without: Vec<u64> = list.iter().copied().filter(|held| *held != moving).collect();
    let Some(run) = runs.iter().find(|run| run.start <= column && column < run.end) else {
        return without.len();
    };
    let Some(position) = without.iter().position(|held| *held == run.buffer) else {
        return without.len();
    };
    if column < (run.start + run.end) / 2 { position } else { position + 1 }
}

/// Whether the release that ends a press on `run` closes its tab, or is a drag.
///
/// A press on the close glyph closes the tab only when the button comes up on the tab it was
/// pressed on. Letting go over another tab, another strip or a pane is the end of a drag, and
/// closing there would hide a buffer the pointer was carrying away to somewhere else.
fn closes_on_release(run: TabRun, from: u64, window: u64, to: Option<(u64, u64)>) -> bool {
    let on_close = run.close.is_some_and(|(start, end)| start <= from && from < end);
    let on_its_own_tab = matches!(to, Some((strip, column)) if strip == window && run.start <= column && column < run.end);
    on_close && on_its_own_tab
}

/// The longest a tab strip may go without its tabs being asked about.
///
/// What a separator column is drawn with.
///
/// Both halves come from Neovim's `win_separator`, per window: the character is
/// `'fillchars'` `vert` and the attribute is the window's `WinSeparator`, so neither is
/// resolved here.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Separator {
    attribute: u64,
    fill: String,
}

/// The separator columns of a window Neovim has not described yet.
///
/// A window is described at its first redraw, which can come after the client has already
/// placed it and drawn a boundary beside it. The fallbacks are what a session draws with
/// before any description arrives: `'fillchars'`'s default `vert` and Neovim's default
/// attribute, which is a cell with no style of its own.
impl Default for Separator {
    fn default() -> Self { Separator { attribute: 0, fill: "│".to_string() } }
}

/// Turns the colours Neovim reported into the style the renderer draws with.
fn style_from(statusline: StatuslineStyle) -> Style {
    let color = |packed: Option<u32>| packed.map(|packed| unpack_color(packed as u64));
    let mut style = Style::new(Colors::new(
        color(statusline.fg),
        color(statusline.bg),
        color(statusline.special),
    ));
    style.bold = statusline.bold;
    style.italic = statusline.italic;
    style.strikethrough = statusline.strikethrough;
    if statusline.underline {
        style.underline = Some(UnderlineStyle::Underline);
    }
    style
}

/// The canvas a session starts with: the one OS window showing the layout.
pub(crate) const DEFAULT_CANVAS: u64 = 0;

/// The tabpage a session starts on. Neovim's handles start at one.
const FIRST_TABPAGE: u64 = 1;

/// A tiling area the client owns.
///
/// The tree of windows tiled over it, and the extent of the grid space it fills. Neovim
/// has one layout for the whole UI, so a canvas is the client's way of saying where part
/// of that layout is shown — one per OS window once several of them share a connection.
struct Canvas {
    layout: Layout,
    /// Extent of the default grid of the OS window showing this canvas.
    size: Size,
}

/// The pane a drag over a canvas would land in, and the outline drawn around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TabDropTarget {
    canvas: u64,
    /// The window of the pane, as the layout holds it.
    window: u64,
}

/// A request from the window layer, which is where OS windows live.
///
/// The editor owns the layout, but only the window layer knows how many OS windows show it
/// and how big they are. These are the operations that need both.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EditorCommand {
    /// A canvas exists in some window, with this much grid space to tile.
    SetCanvasSize { canvas: u64, size: Size },
    /// Put the window the cursor is in on `canvas`, out of whichever one it is on now.
    MoveCurrentWindowToCanvas(u64),
    /// Put `window` on `canvas`, out of whichever one it is on now.
    ///
    /// `at` is where the window was let go, in cells of `canvas`: a window dropped on a pane
    /// takes the side of it nearest the pointer, which is the part of the canvas it was
    /// dragged into. Without a point the row it joins ends it, which is where a window moves
    /// to with nothing to say about a place.
    MoveWindowToCanvas { window: u64, canvas: u64, at: Option<(f32, f32)> },
    /// Moves the tab picked at `column` of `window`'s strip into the group on `canvas`.
    ///
    /// The tab leaves the group it came from and joins the other one, which shows it: a tab
    /// is a buffer a group remembers, so nothing about the buffer changes and no window is
    /// made or moved. A group with one tab is not moved this way, because it would be left
    /// with nothing to show; dragging its statusline moves the whole window instead.
    ///
    /// `at` is where the tab was let go, in cells of `canvas`. A canvas can hold several
    /// panes, so the point is what picks the one that takes the tab; without it the group
    /// Neovim's cursor is in is the one.
    MoveTabToCanvas { window: u64, buffer: u64, canvas: u64, at: Option<(f32, f32)> },
    /// Puts `buffer` back on the strip of `window`, from a drag the compositor carried.
    ///
    /// The pill left its own OS window — over the title bar, say — so the compositor took the
    /// drag and the release is a drop rather than a release a strip can read. It landed back
    /// on the window it came from, at `at` in cells of `canvas`, and nothing about that is a
    /// move to another window: another pane of the same window takes the tab whole, and its
    /// own pane takes it at the cell it was let go of, which is where it would have gone had
    /// the pointer never left.
    TabDropOnWindow { window: u64, buffer: u64, canvas: u64, at: (f32, f32) },
    /// A tab a drag carries is over `canvas`, at `at` in cells.
    ///
    /// The pane it is over is the pane it would land in, and a drag over another OS window
    /// gives no other sign of where it is: the pointer is the compositor's for the whole of
    /// it. The pane is outlined until the drop or until the drag leaves.
    ShowTabDrop { canvas: u64, at: (f32, f32) },
    /// The drag that was over `canvas` left it, or was let go of: take the outline down.
    HideTabDrop,
    /// A statusline press left its OS window and is moving `window` to another one.
    ///
    /// The window layer cannot ask for the pill's text itself: the buffer a window shows is
    /// the editor's. It answers with [`UserEvent::StartPaneDrag`].
    RequestPaneDrag { window: u64 },
    /// Asks for a canvas to open an OS window on, for `use_for`.
    ///
    /// The window layer does not mint canvas ids: a canvas keeps its memory after its OS window
    /// is closed, so an id handed out twice would give a new canvas another one's shape. The
    /// answer is [`UserEvent::CanvasGranted`].
    RequestCanvas(CanvasUse),
    /// Opens an OS window of its own for the tab showing `buffer` in `window`'s strip.
    ///
    /// A canvas gains windows by taking them from another one, and a tab's buffer needs a
    /// window of its own, so this is a split: the server makes the window, and the client
    /// puts it straight onto the new canvas instead of beside its source.
    TearOffTab { window: u64, buffer: u64, canvas: u64 },
    /// The tabs of every window on `from` join the first window on `into`, and `from` stops
    /// existing.
    ///
    /// A canvas is one OS window, so its panes are what the user just closed: taking their tabs
    /// means the buffers are still open in the group that is left, on one strip, rather than
    /// arriving as a row of splits that nobody arranged. The panes themselves go, which is what
    /// closing their OS window asked for.
    MergeTabsIntoCanvas { from: u64, into: u64 },
    /// The OS window showing `canvas` got the focus, so a window on it should be current.
    FocusCanvas { canvas: u64 },
    /// The user is done reading: take the history down if that is what is showing.
    ///
    /// `:messages` has no hit-enter prompt under `ext_messages`, so a key press is what says
    /// the reading is over. Every key press asks; only a pager listens.
    DismissMessages,
}

/// What the editor thread reads: Neovim's redraw stream, and commands from the client.
#[derive(Clone, Debug)]
pub enum EditorEvent {
    Redraw(RedrawEvent),
    Command(EditorCommand),
}

/// The way to command a running editor, from the thread that owns OS windows.
#[derive(Clone)]
pub struct EditorCommands(UnboundedSender<EditorEvent>);

impl EditorCommands {
    pub fn send(&self, command: EditorCommand) {
        let _ = self.0.send(EditorEvent::Command(command));
    }
}

impl AsRef<str> for EditorEvent {
    fn as_ref(&self) -> &str {
        match self {
            EditorEvent::Redraw(_) => "redraw",
            EditorEvent::Command(_) => "command",
        }
    }
}

/// A running editor: the way to talk to Neovim through it, and to command it.
#[derive(Clone)]
pub struct EditorHandle {
    pub handler: NeovimHandler,
    pub commands: EditorCommands,
}

pub struct Editor {
    pub windows: HashMap<u64, Window>,
    /// The tiling areas this client owns, by canvas id.
    ///
    /// A client-owned layout describes one canvas: the tree of windows tiled over it and
    /// the extent of the grid space it fills. Showing the layout in several OS windows
    /// means several canvases over the one connection, which is why this is a set rather
    /// than a pair of fields. Everything drawn today belongs to [`DEFAULT_CANVAS`].
    canvases: BTreeMap<u64, Canvas>,
    /// The canvas each tiled grid is laid out on.
    canvas_of_grid: HashMap<u64, u64>,
    /// The chrome every canvas keeps: a statusline row under each window and a separator
    /// column between side-by-side panes, both drawn by this client.
    chrome: Chrome,
    /// The canvas each strip this client draws was last drawn on.
    ///
    /// A strip can change canvas — the statusline of a window follows the window — and the
    /// pixels it left behind belong to the canvas it left, which is where they are cleared.
    chrome_canvas: HashMap<u64, u64>,
    /// The title Neovim gave the session, which names the buffer the cursor is in.
    window_title: String,
    /// What each canvas's OS window was last told to call itself.
    ///
    /// A title is only sent when it changes: the window the cursor is in moves on every
    /// cursor move, and a title per move is an event per move.
    canvas_titles: HashMap<u64, String>,
    ext_windows: bool,
    /// Sizes already reported to Neovim, so an unchanged rectangle is not re-sent.
    reported_sizes: HashMap<u64, Size>,
    /// What a separator column is drawn with, per window.
    ///
    /// Both halves are the window's — `'fillchars'` and `'winhighlight'` — and a column
    /// belongs to the window on its left, so the boundary a canvas draws takes the
    /// appearance of the window the layout puts there.
    separators: HashMap<u64, Separator>,
    /// How many separator strips are currently drawn, per canvas.
    separator_strips: HashMap<u64, usize>,
    /// Strips whose cells were painted blank in the last batch, with the canvas each was
    /// drawn on: the window itself can be closed a batch later without losing the clear.
    chrome_closing: Vec<(u64, u64)>,
    /// Windows Neovim closed, with the canvas their last cells were drawn on.
    ///
    /// A closed window's grid is unmapped as it goes, and the mapping is how a draw command
    /// finds its canvas: removed too early, the `Close` that takes the window's pixels away
    /// was routed to the base canvas and the canvas that showed it kept drawing the dead
    /// pane. The mapping stays until that batch has been sent.
    windows_closing: Vec<(u64, u64)>,
    /// A drag in progress on a separator, and the size it started from.
    gutter_drag: Option<GutterDragState>,
    /// The pill a tab dragged off its strip is carried in.
    tab_pill: Option<TabPill>,
    /// The next id this client mints for a style of its own.
    ///
    /// Neovim's attribute ids come from `hl_attr_define`; a style this client composes — a
    /// message band, a caret — is registered under an id that cannot collide with one.
    next_chrome_style: u64,
    /// Statusline runs per window, as Neovim last sent them.
    statuslines: HashMap<u64, Vec<StatuslineRun>>,
    /// Windows whose statusline strip is currently drawn.
    statusline_strips: HashSet<u64>,
    /// The buffers each window has shown, oldest first: the tab order of that group.
    ///
    /// Neovim has no per-window buffer list — a window holds one buffer — so which buffers
    /// a group has open, and in what order, is the client's to remember. What a tab is
    /// called, and whether it may be one, is Neovim's, and arrives as a [`TabLabel`].
    tabs: HashMap<u64, Vec<u64>>,
    /// What each buffer's tab is drawn from, as Neovim last sent it.
    tab_labels: HashMap<u64, TabLabel>,
    /// The buffer each window last reported, so a buffer that becomes current can be told
    /// from one that has not stopped being current.
    tab_current: HashMap<u64, u64>,
    /// The cells each drawn tab covers, so a click can be mapped back to its buffer.
    tab_runs: HashMap<u64, Vec<TabRun>>,
    /// Windows whose tab strip is currently drawn.
    tab_strips: HashSet<u64>,
    /// The attribute a tab that is not the one its window shows is drawn in, from
    /// `tabline`: `TabLine` over `TabLineFill`, combined by Neovim.
    tab_style: u64,
    /// The attribute the tab its window shows is drawn in, from `tabline`.
    tab_selected_style: u64,
    /// The attribute the strip past the last tab is drawn in, from `tabline`.
    tab_fill_style: u64,
    /// Rectangles as of each canvas's last `apply_canvas`, so a redraw that changes none
    /// of them stays quiet in the trace log. `win_pos` arrives for every window on every
    /// redraw and each one re-applies the tree.
    ///
    /// Per canvas: one map shared by all of them compared canvas B's rects against canvas
    /// A's last ones, and the `apply_layout` trace the notes here read would then miss a
    /// real change.
    applied_rects: HashMap<u64, HashMap<u64, GridRect<u64>>>,
    /// The windows each canvas drew, in tree order, as of the last `apply_canvas`.
    ///
    /// The rects alone are not enough to see an order change: `:wincmd x` swaps two
    /// windows and every rectangle stays where it was, so a layout that is drawn in the
    /// wrong order is invisible to the rect comparison. This is what the trace says
    /// changed, so a wrong order can be read out of the log against `nvim_list_wins()`.
    applied_order: HashMap<u64, Vec<u64>>,
    /// The pane a drag over a canvas would land in, with the outline drawn around it.
    tab_drop_target: Option<TabDropTarget>,
    /// The trees each canvas held in a tabpage this client has left, by tabpage handle.
    ///
    /// A tabpage is come back to with the same window handles, so the tree a canvas was
    /// holding is exactly the layout to put back — shape, order and proportions included.
    /// A tree is only put back when the window asking for that canvas is in it; one that
    /// holds another tabpage's windows is dropped rather than shown for a frame.
    saved_trees: HashMap<u64, HashMap<u64, Node>>,
    /// The tabpage whose windows are on screen: the handle the last reset named.
    showing_tabpage: u64,
    /// Windows that belong on a canvas whose OS window has been closed, by canvas.
    ///
    /// A canvas outlives the window that showed it: a tabpage with fewer windows than there
    /// are OS windows leaves one with nothing of its own to draw, and the window is closed
    /// rather than left blank. The tabpage that needs that canvas again gets the window back,
    /// and what arrives for it in the meantime waits here — a window in a tree is a window the
    /// layout pass draws, and there is nothing to draw it into until the window is back.
    parked: HashMap<u64, Vec<(u64, u64)>>,
    /// Canvases an OS window has been asked for, so a second arrival asks once.
    reopening: HashSet<u64>,
    /// Whether the windows of the set named by the last `win_layout_reset` are arriving.
    ///
    /// Everything the old set had is dropped when the reset arrives, so until the new set has
    /// announced itself no canvas has anything to draw. What is left over when it has is a
    /// canvas with nothing of the *current* tabpage on it, which is closed rather than left
    /// showing an empty window.
    awaiting_set: bool,
    /// The windows Neovim says it is tiling, and the grid each one draws into.
    ///
    /// The tree is built from layout requests, so a request the client cannot map leaves
    /// it disagreeing with the server in silence: a window the server shows but no canvas
    /// holds disappears, and a leaf the server has closed keeps a dead grid on screen.
    /// `win_pos` is the server's own list of what it tiles — `win_float_pos` and the
    /// chrome grids are not in it — and `win_hide`/`win_close` retire an entry.
    server_tiled: HashMap<u64, u64>,
    /// The command line, when Neovim is showing one (`ext_cmdline`).
    cmdline: Option<Cmdline>,
    /// The canvas of the OS window that has the focus: the one a command line is typed in.
    focused_canvas: u64,
    /// The canvases whose footer strip is currently drawn.
    cmdline_drawn: HashSet<u64>,
    /// Style ids for the cursor cell of the command line, per attribute it sits on.
    caret_styles: HashMap<Option<u64>, u64>,
    /// Messages Neovim has shown (`ext_messages`), newest last.
    messages: Messages,
    /// `'showcmd'` text, which Neovim sends instead of drawing it.
    showcmd: Option<StyledContent>,
    /// The colours Neovim calls default, so a strip can paint an opaque base under text
    /// whose own attribute only sets the foreground.
    default_colors: Colors,
    /// Style ids for message cells, per attribute they are drawn with.
    message_styles: HashMap<u64, u64>,
    /// Grid the cursor is in, which is where a focus move starts from.
    current_grid: Option<u64>,
    /// The float the cursor is in, when it is in one.
    ///
    /// `current_grid` stays on the last tiled window: a float is in no canvas's tree, so
    /// nothing lays it out and nothing would follow a move into it. Whether the cursor is
    /// in a float still matters, because Neovim's title names the buffer of the window the
    /// cursor is in, and a float's buffer is a name no window on screen shows.
    focused_float: Option<u64>,
    /// Cursor cell within that grid, used to pick between windows on the same edge.
    current_cell: (u64, u64),
    pub cursor: Cursor,
    pub defined_styles: HashMap<u64, Arc<Style>>,
    pub mode_list: Vec<CursorMode>,
    pub draw_command_batcher: DrawCommandBatcher,
    pub current_mode_index: Option<u64>,
    current_mode: EditorMode,
    pub ui_ready: bool,
    startup_message_capture: StartupMessageCapture,
    event_loop_proxy: EventLoopProxy<EventPayload>,
    session_id: SessionId,
    #[allow(dead_code)]
    settings: Arc<Settings>,
    composition_order: u64,
    intro_message_extender: IntroMessageExtender,
    #[cfg(target_os = "macos")]
    match_paren_highlight_ids: HashSet<u64>,
    #[cfg(target_os = "macos")]
    last_match_paren_flash: Option<(u64, u64, u64, std::time::Instant)>,
    #[cfg(target_os = "macos")]
    match_paren_cache: HashMap<u64, HashMap<(u64, u64), Option<String>>>,
    #[cfg(target_os = "macos")]
    match_paren_dirty: bool,
    #[cfg(target_os = "macos")]
    match_paren_cache_cleared_in_batch: bool,
    #[cfg(target_os = "macos")]
    active_editor_grid: Option<u64>,
    #[cfg(target_os = "macos")]
    scrollbar_windows: HashMap<u64, ScrollbarWindowMetadata>,
}

impl Editor {
    pub fn new(
        session_id: SessionId,
        event_loop_proxy: EventLoopProxy<EventPayload>,
        settings: Arc<Settings>,
    ) -> Self {
        let ext_windows = settings.get::<CmdLineSettings>().ext_windows;
        // A tab strip over every window, a statusline under it and a separator between
        // panes, all drawn by this client: Neovim sends no chrome under a client-owned
        // layout. Every canvas keeps the same room, which is why it is remembered rather
        // than passed around.
        let chrome = if ext_windows {
            Chrome { tabline: 1, statusline: 1, separator: 1 }
        } else {
            Chrome::default()
        };
        let mut layout = Layout::new();
        layout.set_chrome(chrome);
        let canvas = Canvas { layout, size: Size::default() };
        Editor {
            windows: HashMap::new(),
            canvases: BTreeMap::from([(DEFAULT_CANVAS, canvas)]),
            canvas_of_grid: HashMap::new(),
            chrome,
            chrome_canvas: HashMap::new(),
            window_title: "Neovide".to_string(),
            canvas_titles: HashMap::new(),
            ext_windows,
            reported_sizes: HashMap::new(),
            separators: HashMap::new(),
            separator_strips: HashMap::new(),
            chrome_closing: Vec::new(),
            windows_closing: Vec::new(),
            gutter_drag: None,
            tab_pill: None,
            next_chrome_style: 0,
            statuslines: HashMap::new(),
            statusline_strips: HashSet::new(),
            tabs: HashMap::new(),
            tab_labels: HashMap::new(),
            tab_current: HashMap::new(),
            tab_runs: HashMap::new(),
            tab_strips: HashSet::new(),
            tab_style: 0,
            tab_selected_style: 0,
            tab_fill_style: 0,
            applied_rects: HashMap::new(),
            applied_order: HashMap::new(),
            tab_drop_target: None,
            saved_trees: HashMap::new(),
            showing_tabpage: FIRST_TABPAGE,
            parked: HashMap::new(),
            reopening: HashSet::new(),
            awaiting_set: false,
            server_tiled: HashMap::new(),
            cmdline: None,
            focused_canvas: DEFAULT_CANVAS,
            cmdline_drawn: HashSet::new(),
            caret_styles: HashMap::new(),
            messages: Messages::default(),
            showcmd: None,
            default_colors: Colors::new(None, None, None),
            message_styles: HashMap::new(),
            current_grid: None,
            focused_float: None,
            current_cell: (0, 0),
            cursor: Cursor::new(),
            defined_styles: HashMap::new(),
            #[cfg(target_os = "macos")]
            match_paren_highlight_ids: HashSet::new(),
            #[cfg(target_os = "macos")]
            last_match_paren_flash: None,
            #[cfg(target_os = "macos")]
            match_paren_cache: HashMap::new(),
            #[cfg(target_os = "macos")]
            match_paren_dirty: false,
            #[cfg(target_os = "macos")]
            match_paren_cache_cleared_in_batch: false,
            #[cfg(target_os = "macos")]
            active_editor_grid: None,
            #[cfg(target_os = "macos")]
            scrollbar_windows: HashMap::new(),
            mode_list: Vec::new(),
            draw_command_batcher: DrawCommandBatcher::new(),
            current_mode_index: None,
            current_mode: EditorMode::Normal,
            ui_ready: false,
            startup_message_capture: StartupMessageCapture::Finished,
            settings,
            event_loop_proxy,
            session_id,
            composition_order: 0,
            intro_message_extender: IntroMessageExtender::new(),
        }
    }

    fn send_window_command(&self, command: WindowCommand) {
        let payload = EventPayload::for_route(UserEvent::WindowCommand(command), self.session_id);
        let _ = self.event_loop_proxy.send_event(payload);
    }

    /// Sends a command to the OS window that shows `canvas`.
    ///
    /// A canvas belongs to exactly one view, so a command that is about which window to act
    /// on — closing the one a group was alone in, say — names the canvas rather than the
    /// session, which would reach whichever view happens to have the focus.
    fn send_canvas_command(&self, canvas: u64, command: WindowCommand) {
        let payload = EventPayload::for_canvas(UserEvent::WindowCommand(command), canvas);
        let _ = self.event_loop_proxy.send_event(payload);
    }

    fn send_draw_batch(&self, batch: Vec<DrawCommand>) {
        for (canvas, commands) in self.split_by_canvas(batch) {
            self.send_canvas_batch(canvas, commands);
        }
    }

    /// Sends a batch to one canvas, whatever grid mapping says.
    ///
    /// Needed when a grid and the pixels it left point at different canvases, such as
    /// the batch that clears a window off the canvas it was moved away from.
    fn send_canvas_batch(&self, canvas: u64, commands: Vec<DrawCommand>) {
        if commands.is_empty() {
            return;
        }
        let _ = self.event_loop_proxy.send_event(EventPayload::for_canvas(commands.into(), canvas));
    }

    /// Splits a batch into one batch per canvas.
    ///
    /// A grid command goes to the canvas that grid is laid out on. Everything else is the
    /// route's own state — the cursor, styles, fonts, the mode, `UIReady` — which every
    /// canvas draws, so it is copied into each batch. Order within a canvas is the order
    /// Neovim produced: a command is appended where it appeared.
    fn split_by_canvas(&self, batch: Vec<DrawCommand>) -> Vec<(u64, Vec<DrawCommand>)> {
        route_commands(
            batch,
            self.canvases.keys().copied().collect(),
            &|grid| self.canvas_id_of(grid),
            &|grid| self.canvas_of_grid.contains_key(&grid),
        )
    }

    fn update_window_viewport(&mut self, grid: u64, viewport: WindowViewport) {
        if let Some(window_state) = self.windows.get_mut(&grid) {
            window_state.set_viewport(viewport);
        }
    }

    fn update_window_viewport_margins(&mut self, grid: u64, top: u64, bottom: u64) {
        let Some(window_state) = self.windows.get_mut(&grid) else {
            return;
        };
        window_state.set_viewport_margins(top, bottom);
    }

    pub fn handle_redraw_event(&mut self, event: RedrawEvent) {
        match event {
            RedrawEvent::SetTitle { mut title } => {
                tracy_zone!("EditorSetTitle");
                if title.is_empty() {
                    title = "Neovide".to_string()
                }
                self.window_title = title;
                self.update_titles();
            }
            RedrawEvent::ModeInfoSet { cursor_modes } => {
                tracy_zone!("EditorModeInfoSet");
                self.mode_list = cursor_modes;
                if let Some(current_mode_i) = self.current_mode_index
                    && let Some(current_mode) = self.mode_list.get(current_mode_i as usize)
                {
                    self.cursor.change_mode(current_mode, &self.defined_styles)
                }
            }
            RedrawEvent::OptionSet { gui_option } => {
                tracy_zone!("EditorOptionSet");
                self.set_option(gui_option);
            }
            RedrawEvent::ModeChange { mode, mode_index } => {
                tracy_zone!("ModeChange");
                if let Some(cursor_mode) = self.mode_list.get(mode_index as usize) {
                    self.cursor.change_mode(cursor_mode, &self.defined_styles);
                    self.current_mode_index = Some(mode_index)
                } else {
                    self.current_mode_index = None
                }
                self.current_mode = mode.clone();
                self.draw_command_batcher.queue(DrawCommand::ModeChanged(mode));
            }
            RedrawEvent::MouseOn => {
                tracy_zone!("EditorMouseOn");
                self.send_window_command(WindowCommand::SetMouseEnabled(true));
            }
            RedrawEvent::MouseOff => {
                tracy_zone!("EditorMouseOff");
                self.send_window_command(WindowCommand::SetMouseEnabled(false));
            }
            RedrawEvent::BusyStart => {
                tracy_zone!("EditorBusyStart");
                trace!("Cursor off");
                self.cursor.enabled = false;
            }
            RedrawEvent::BusyStop => {
                tracy_zone!("EditorBusyStop");
                trace!("Cursor on");
                self.cursor.enabled = true;
            }
            RedrawEvent::Flush => {
                tracy_zone!("EditorFlush");
                trace!("Image flushed");
                tracy_named_frame!("neovim draw command flush");
                self.send_cursor_info();
                self.advance_startup_capture_on_flush();
                // A frame is the first moment the tree and the server can be expected to
                // agree: `win_pos` and the layout request that places the window travel in
                // the same batch, in whichever order Neovim picks.
                if self.ext_windows {
                    self.check_server_windows();
                    if self.awaiting_set {
                        self.awaiting_set = false;
                        self.close_leftover_canvases();
                    }
                }
                #[cfg(target_os = "macos")]
                {
                    self.active_editor_grid = retain_tiled_focus(
                        &self.windows,
                        self.cursor.parent_window_id,
                        self.active_editor_grid,
                    );
                    self.draw_command_batcher.queue(DrawCommand::ScrollbarSnapshot(
                        ScrollbarSnapshot::capture(
                            &self.windows,
                            self.active_editor_grid,
                            &self.scrollbar_windows,
                        ),
                    ));
                }

                self.flush_draw_batch();

                #[cfg(target_os = "macos")]
                self.maybe_flash_match_paren_from_cache();

                #[cfg(target_os = "macos")]
                {
                    self.match_paren_cache_cleared_in_batch = false;
                }
            }
            RedrawEvent::DefaultColorsSet { colors } => {
                tracy_zone!("EditorDefaultColorsSet");
                self.default_colors = colors.clone();
                self.message_styles.clear();
                self.send_window_command(WindowCommand::ThemeChanged(window_theme_for_background(
                    colors.background,
                )));
                self.draw_command_batcher
                    .queue(DrawCommand::DefaultStyleChanged(Style::new(colors)));
                self.redraw_screen();
            }
            RedrawEvent::HighlightAttributesDefine { id, style, name } => {
                tracy_zone!("EditorHighlightAttributesDefine");
                self.defined_styles.insert(id, Arc::new(style));

                #[cfg(target_os = "macos")]
                self.update_match_paren_highlight(id, name.as_deref());

                #[cfg(not(target_os = "macos"))]
                let _ = name;
            }
            RedrawEvent::HighlightGroupSet { name, id } => {
                tracy_zone!("EditorHighlightGroupSet");
                self.handle_highlight_group_set(name.as_str(), id);
            }
            RedrawEvent::CursorGoto { grid, column: left, row: top } => {
                tracy_zone!("EditorCursorGoto");
                self.set_cursor_position(grid, left, top);
            }
            RedrawEvent::Resize { grid, width, height } => {
                tracy_zone!("EditorResize");
                self.resize_window(grid, width, height);
                if grid == BASE_GRID_ID && self.ext_windows {
                    // Only a canvas the window layer is drawing: the base canvas is dropped
                    // with its window once every window leaves it, and `canvas_mut` would
                    // make the record again for a Neovim resize nothing shows.
                    if let Some(canvas) = self.canvases.get_mut(&DEFAULT_CANVAS) {
                        canvas.size = Size::new(width, height);
                    }
                    self.apply_layout();
                }
            }
            RedrawEvent::GridLine { grid, row, column_start, cells } => {
                tracy_zone!("EditorGridLine");
                self.set_ui_ready();
                self.draw_grid_line(grid, row, column_start, &cells);
                self.handle_intro_banner_for_line(grid, row, &cells);
            }
            RedrawEvent::GridHighlight { grid, row, column_start, column_end, highlight_id } => {
                tracy_zone!("EditorGridHighlight");
                #[cfg(target_os = "macos")]
                self.handle_match_paren_grid_highlight(
                    grid,
                    row,
                    column_start,
                    column_end,
                    highlight_id,
                );

                #[cfg(not(target_os = "macos"))]
                let _ = (grid, row, column_start, column_end, highlight_id);
            }
            RedrawEvent::Clear { grid } => {
                tracy_zone!("EditorClear");
                let window = self.windows.get_mut(&grid);
                if let Some(window) = window {
                    window.clear(&mut self.draw_command_batcher);
                }
                #[cfg(target_os = "macos")]
                {
                    self.match_paren_cache.remove(&grid);
                    self.match_paren_dirty = false;
                    self.match_paren_cache_cleared_in_batch = false;
                }
                self.intro_message_extender.reset(grid);
            }
            RedrawEvent::Destroy { grid } => {
                tracy_zone!("EditorDestroy");
                self.intro_message_extender.reset(grid);
                #[cfg(target_os = "macos")]
                {
                    self.match_paren_cache.remove(&grid);
                    self.match_paren_dirty = false;
                    self.match_paren_cache_cleared_in_batch = false;
                }
                self.close_window(grid)
            }
            RedrawEvent::Scroll { grid, top, bottom, left, right, rows, columns } => {
                tracy_zone!("EditorScroll");
                #[cfg(target_os = "macos")]
                {
                    self.match_paren_cache.remove(&grid);
                    self.match_paren_dirty = false;
                    self.match_paren_cache_cleared_in_batch = false;
                }
                let window = self.windows.get_mut(&grid);
                if let Some(window) = window {
                    window.scroll_region(
                        &mut self.draw_command_batcher,
                        GridRect::from_min_max((left, top), (right, bottom)),
                        GridSize::new(columns, rows),
                    );
                }
            }
            RedrawEvent::WindowPosition {
                grid,
                window,
                start_row,
                start_column,
                width,
                height,
            } => {
                tracy_zone!("EditorWindowPosition");
                if self.ext_windows {
                    // The position and size are computed from Neovim's frame tree, which
                    // does not describe this layout: the event only says the window
                    // exists, and the tree places it.
                    //
                    // The canvas is looked up by the window, not by its grid: Neovim hands
                    // out a new grid for a window it resized, and reading the canvas off
                    // the grid would pull a window the client moved back to the default
                    // one.
                    self.server_tiled.insert(window, grid);
                    // A window of a replaced set has no canvas holding it yet: which one it
                    // belongs on is the tabpage's own answer (the canvas its tree was left
                    // on), and for a tabpage that was never shown one, a canvas that has
                    // nothing of this set on it yet. A window a tear-off asked for is not here
                    // at all: its `win_split` names the canvas, and that is where it goes.
                    let held = self.canvas_holding(window);
                    let home = held
                        .or_else(|| self.saved_canvas_of(window))
                        .or_else(|| self.awaiting_set.then(|| self.unused_canvas()).flatten());
                    let canvas = home.unwrap_or_else(|| self.canvas_id_of(grid));
                    if !self.canvases.contains_key(&canvas) {
                        // Its OS window was closed, and the canvas is asked for again rather
                        // than replaced: the window waits for one to draw it in.
                        self.park_window(canvas, window, grid);
                        return;
                    }
                    self.place_window(canvas, window, grid, held.is_none());
                } else {
                    self.set_window_position(
                        grid,
                        TiledWindowLayout {
                            window,
                            rect: GridRect::from_origin_and_size(
                                (start_column, start_row).into(),
                                (width, height).into(),
                            ),
                        },
                    );
                }
            }
            RedrawEvent::WindowFloatPosition {
                grid,
                anchor,
                anchor_grid,
                anchor_column: anchor_left,
                anchor_row: anchor_top,
                z_index,
                comp_index,
                screen_row,
                screen_col,
                editor_relative,
                ..
            } => {
                tracy_zone!("EditorWindowFloatPosition");
                // A composed float arrives with screen coordinates, which are cells of
                // Neovim's own frame. Under a client-owned layout that frame is not the
                // screen: this client moves windows itself, so Neovim's idea of where the
                // anchor is goes stale the moment a separator is dragged, and a float placed
                // there is left behind. The anchor and the offset it names are the parts that
                // still describe the client's layout, so they win whenever the anchor is a
                // window this client tiles.
                let anchored_here = anchor_grid != BASE_GRID_ID;
                let anchor_type = if comp_index.is_some() && !anchored_here {
                    WindowAnchor::Absolute
                } else {
                    self.composition_order += 1;
                    anchor
                };
                let sort_order = SortOrder {
                    z_index,
                    composition_order: comp_index.unwrap_or(self.composition_order),
                };
                let anchor = AnchorInfo {
                    anchor_grid_id: anchor_grid,
                    anchor_type,
                    anchor_left,
                    anchor_top,
                    editor_relative,
                    sort_order,
                };
                self.set_window_float_position(grid, anchor, screen_col, screen_row)
            }
            RedrawEvent::WindowHide { grid } => {
                tracy_zone!("EditorWindowHide");
                if self.ext_windows {
                    self.retire_tiled(grid);
                    if self.remove_from_canvas(grid) {
                        self.apply_layout();
                    }
                }
                let window = self.windows.get_mut(&grid);
                if let Some(window) = window {
                    window.anchor_info = None;
                    window.hide(&mut self.draw_command_batcher);
                }
            }
            RedrawEvent::WindowClose { grid } => {
                tracy_zone!("EditorWindowClose");
                self.close_window(grid)
            }
            RedrawEvent::MessageSetPosition {
                grid, row, scrolled, z_index, comp_index, ..
            } => {
                tracy_zone!("EditorMessageSetPosition");
                self.set_message_position(grid, row, scrolled, z_index, comp_index)
            }
            RedrawEvent::MessageShow { kind, content, replace_last, append, id } => {
                tracy_zone!("EditorMessageShow");
                if self.ext_windows {
                    trace!(
                        "msg_show kind={kind:?} replace_last={replace_last} append={append} id={id:?}"
                    );
                    self.messages.show(kind, content, replace_last, append, id);
                    self.draw_messages();
                } else {
                    self.handle_startup_message(kind, content, replace_last, append);
                }
            }
            RedrawEvent::MessageShowCommand { content } => {
                tracy_zone!("EditorMessageShowCommand");
                if self.ext_windows {
                    // Neovim sends an empty content to clear it.
                    self.showcmd = if content.is_empty() { None } else { Some(content) };
                    self.draw_footer();
                }
            }
            RedrawEvent::MessageShowMode { .. } | RedrawEvent::MessageRuler { .. } => {
                tracy_zone!("EditorMessageShowMode");
                // The statusline strips already show the mode and the position, so drawing
                // these would put the same information on screen twice.
            }
            RedrawEvent::MessageHistoryShow { entries } => {
                tracy_zone!("EditorMessageHistory");
                if self.ext_windows {
                    trace!("msg_history_show entries {}", entries.len());
                    self.messages.history(entries);
                    self.draw_messages();
                }
            }
            RedrawEvent::CommandLineShow {
                content,
                position,
                first_character,
                prompt,
                indent,
                level,
                prompt_attribute,
                ..
            } => {
                tracy_zone!("EditorCommandLineShow");
                // Starting a command is the boundary Neovim leaves to the client: the
                // messages on screen belong to the last one. A prompt is the exception:
                // the question is the message on screen, and the line under it only holds
                // the buttons.
                if !first_character.is_empty() {
                    self.dismiss_messages();
                }
                self.finish_startup_capture_on_prompt();
                trace!(
                    "cmdline show: firstc={first_character:?} prompt={prompt:?} indent={indent} \
                     pos={position} level={level} content={content:?}"
                );
                self.cmdline = Some(Cmdline::show(
                    &content,
                    position,
                    &first_character,
                    &prompt,
                    prompt_attribute,
                    indent,
                ));
                // Neovim does not place the cursor on a command line it does not draw, so
                // the buffer's block would sit in the text while the user types.
                self.cursor.enabled = false;
                self.draw_footer();
            }
            RedrawEvent::CommandLinePosition { position, .. } => {
                tracy_zone!("EditorCommandLinePosition");
                if let Some(cmdline) = self.cmdline.as_mut() {
                    cmdline.set_cursor(position);
                    self.draw_footer();
                }
            }
            RedrawEvent::CommandLineSpecialCharacter { character, .. } => {
                tracy_zone!("EditorCommandLineSpecialCharacter");
                if let Some(cmdline) = self.cmdline.as_mut() {
                    cmdline.set_special(character.chars().next());
                    self.draw_footer();
                }
            }
            RedrawEvent::CommandLineHide => {
                tracy_zone!("EditorCommandLineHide");
                self.cmdline = None;
                self.cursor.enabled = true;
                self.draw_footer();
            }
            RedrawEvent::CommandLineBlockShow { .. } => {
                tracy_zone!("EditorCommandLineShow");
                self.finish_startup_capture_on_prompt();
            }
            RedrawEvent::MessageClear => {
                tracy_zone!("EditorMessageClear");
                if self.ext_windows {
                    trace!("msg_clear");
                    self.messages.clear();
                    self.draw_messages();
                } else {
                    self.clear_startup_messages();
                }
            }
            RedrawEvent::NeovimSessionStarted => {
                tracy_zone!("EditorNeovimSessionStarted");
                self.reset_startup_message_capture();
            }
            RedrawEvent::StartupMessageUiRestored => {
                tracy_zone!("EditorStartupMessageUiRestored");
                self.replay_startup_messages();
                if self.startup_message_capture == StartupMessageCapture::RestoringMessageUi {
                    self.startup_message_capture = StartupMessageCapture::MessageUiRestored;
                }
            }
            RedrawEvent::WindowViewport {
                grid,
                window,
                top_line,
                bottom_line,
                current_line,
                line_count,
                scroll_delta,
                ..
            } => {
                tracy_zone!("EditorWindowViewport");
                self.set_ui_ready();
                if let Some(scroll_delta) = scroll_delta {
                    self.draw_command_batcher.queue(DrawCommand::Window {
                        grid_id: grid,
                        command: WindowDrawCommand::Viewport { scroll_delta },
                    });
                }

                self.update_window_viewport(
                    grid,
                    WindowViewport { window, top_line, bottom_line, current_line, line_count },
                );
            }
            RedrawEvent::WindowViewportMargins { grid, top, bottom, left, right } => {
                tracy_zone!("EditorWindowViewportMargins");
                self.update_window_viewport_margins(grid, top, bottom);
                self.draw_command_batcher.queue(DrawCommand::Window {
                    grid_id: grid,
                    command: WindowDrawCommand::ViewportMargins { top, bottom, left, right },
                });
            }
            // Interpreting suspend as a window minimize request
            RedrawEvent::Suspend => {
                self.send_window_command(WindowCommand::Minimize);
            }
            RedrawEvent::Tabline { tab, selected, fill } => {
                if (self.tab_style, self.tab_selected_style, self.tab_fill_style)
                    == (tab, selected, fill)
                {
                    return;
                }
                self.tab_style = tab;
                self.tab_selected_style = selected;
                self.tab_fill_style = fill;
                self.draw_tabs_now();
            }
            RedrawEvent::BufTab { buffer, label } => {
                let gone = label.gone();
                let previous = if gone {
                    self.tab_labels.remove(&buffer)
                } else {
                    self.tab_labels.insert(buffer, label)
                };
                if previous.as_ref() == self.tab_labels.get(&buffer) && !gone {
                    // Nothing about this tab changed, so nothing on a strip did either.
                    return;
                }
                if gone {
                    // A wiped buffer cannot be a tab of any group, and it is not in the
                    // buffer list any more, so no later event would take it off a strip.
                    for tabs in self.tabs.values_mut() {
                        tabs.retain(|held| *held != buffer);
                    }
                } else {
                    self.prune_strips();
                }
                self.draw_tabs_now();
            }
            RedrawEvent::TabRelease { window, from, to, at } => {
                self.handle_tab_release(window, from, to, at);
            }
            RedrawEvent::WinBuffer { window, buffer } => {
                self.record_window_buffer(window, buffer);
            }
            RedrawEvent::WinTab { window, command } => {
                self.handle_tab_command(window, command);
            }
            RedrawEvent::WinStatusline { window, runs } => {
                self.statuslines.insert(window, runs);
                // Only the strip that was sent is redrawn: a statusline arrives on every
                // cursor move and on every mode change, and the rest did not change.
                self.draw_window_statusline(window);
            }
            RedrawEvent::WinSeparator { window, attribute, fill } => {
                let previous =
                    self.separators.insert(window, Separator { attribute, fill: fill.clone() });
                // A column is drawn from the appearance of its left window, so a change can
                // leave every column where it is and still change what they look like.
                if previous != Some(Separator { attribute, fill }) {
                    self.draw_separators();
                }
            }
            RedrawEvent::NeovideSetRedraw(enable) => {
                for batch in self.draw_command_batcher.set_enabled(enable) {
                    self.send_draw_batch(batch);
                }
            }
            #[cfg(target_os = "macos")]
            RedrawEvent::ScrollbarWindow { window, metadata } => {
                update_window_metadata(
                    &mut self.windows,
                    &mut self.scrollbar_windows,
                    window,
                    metadata,
                );
            }
            RedrawEvent::WindowLayout(request) => {
                trace!("layout request: {request:?}");
                self.handle_layout_request(request);
            }
            RedrawEvent::GutterDrag(drag) => {
                self.handle_gutter_drag(drag);
            }
            RedrawEvent::TabDrag(drag) => {
                self.handle_tab_drag(drag);
            }
            RedrawEvent::NeovideIntroBannerAllowed(allowed) => {
                self.intro_message_extender.set_sponsor_allowed(
                    allowed,
                    &mut self.windows,
                    &mut self.draw_command_batcher,
                );
            }
            _ => {}
        };
    }

    fn close_window(&mut self, grid: u64) {
        if self.ext_windows {
            // The canvas the window was on has to be named before the leaf goes: a window
            // Neovim closes can be the last one on a canvas, and a canvas with nothing
            // tiled on it has no OS window to show it and nothing to repaint it. `:bd` on
            // the only buffer of a torn-off window is exactly that.
            let canvas = self.canvas_id_of(grid);
            // A closed window's strip goes with it. Its tabs are not dropped from the
            // buffer list — closing a tab is the client's, closing the window is not — but
            // the group is gone, and a handle Neovim has closed never comes back.
            let window = self.canvases.get(&canvas).and_then(|canvas| canvas.layout.window(grid));
            if let Some(window) = window {
                self.tabs.remove(&window);
                self.tab_current.remove(&window);
            }
            self.retire_tiled(grid);
            if self.remove_from_canvas(grid) {
                self.apply_layout();
                // The last window of the last canvas is not dropped with it: Neovim is
                // closing windows and opening one for the buffer it brings back, and a
                // session with no canvas would have nowhere to put it.
                let empty = self
                    .canvases
                    .get(&canvas)
                    .is_some_and(|state| state.layout.leaves().is_empty());
                let another = self
                    .canvases
                    .iter()
                    .any(|(id, state)| *id != canvas && !state.layout.leaves().is_empty());
                if empty && another {
                    self.drop_canvas(canvas);
                }
            }
            // `remove_from_canvas` drops the mapping the `Close` queued below is routed by,
            // and a grid the client does not hold falls back to the base canvas: the close
            // then lands on a canvas that never drew the window, and the pixels stay on the
            // one that did, drawn over whatever is under them until that window is redrawn.
            // Only the canvas that has the pixels can clear them, so the mapping goes back
            // for the one batch the close needs (see `windows_closing`). A canvas that was
            // dropped has none, and the base canvas is not the answer for its grids.
            if self.canvases.contains_key(&canvas) {
                self.canvas_of_grid.insert(grid, canvas);
            }
        }
        #[cfg(target_os = "macos")]
        {
            if self.active_editor_grid == Some(grid) {
                self.active_editor_grid = None;
            }
        }
        // A float the cursor was in that Neovim closed takes the title back to the window
        // the canvas is on, and the next cursor move may well be to a cell it is already in,
        // which sends nothing.
        if self.focused_float == Some(grid) {
            self.focused_float = None;
            self.update_titles();
        }
        // A float is not in any tree, so nothing above took its mapping away: left behind it
        // would route a later use of the same grid — Neovim recycles them — to the canvas
        // this one was on. The mapping itself outlives this call by one batch (see
        // `windows_closing`), because the `Close` queued below is routed by it.
        if let Some(canvas) = self.canvas_of_grid.get(&grid).copied() {
            self.windows_closing.push((grid, canvas));
        }
        if let Some(window) = self.windows.remove(&grid) {
            window.close(&mut self.draw_command_batcher);
        }
    }

    fn resize_window(&mut self, grid: u64, width: u64, height: u64) {
        trace!("grid resize grid={grid} {width}x{height}");
        if let Some(window) = self.windows.get_mut(&grid) {
            window.resize(&mut self.draw_command_batcher, (width, height));
            if let Some(anchor_info) = &window.anchor_info {
                let anchor_info = anchor_info.clone();

                self.set_window_float_position(grid, anchor_info, None, None)
            }
        } else {
            let mut window = Window::new(
                grid,
                WindowType::Editor,
                None,
                (0.0, 0.0),
                (width, height),
                &mut self.draw_command_batcher,
            );
            if grid != BASE_GRID_ID {
                // Non-root multigrid windows can be resized before Neovim tells us where
                // they actually belong. Keep those placeholder grids hidden until a later
                // win_pos, win_float_pos, or msg_set_pos explicitly shows them.
                window.hide(&mut self.draw_command_batcher);
            }
            self.windows.insert(grid, window);
        }
    }

    /// Applies a layout request from Neovim.
    ///
    /// Only the requests that change the shape of the tree are handled here. Sizes
    /// proposed by Neovim (`Resize`, `ResizeEqual`) are hints: they arrive from commands
    /// like `:resize`, and honouring them means deciding how they map onto the client's
    /// own proportions, which is a separate step.
    fn handle_layout_request(&mut self, request: WindowLayoutRequest) {
        if !self.ext_windows {
            return;
        }
        match request {
            WindowLayoutRequest::Split { grid2, win2, win1, flags, canvas, .. } => {
                let Some(edge) = Edge::from_flags(flags) else {
                    warn!("unknown split direction {flags}, rebuilding from the window set");
                    return;
                };
                // A window asked for *for* a canvas — a tab torn off a strip — belongs on that
                // canvas, not beside its source: the request named it, so placing it here means
                // it is never drawn where it would only flash. A split Neovim made itself names
                // no canvas and goes wherever the window it split is.
                if canvas != 0 {
                    trace!("split for window {win2} is for canvas {canvas}");
                    let state = self.canvas_mut(canvas);
                    if state.layout.holds(win2) {
                        state.layout.remove(grid2);
                    }
                    state.layout.adopt(win2, grid2);
                    self.canvas_of_grid.insert(grid2, canvas);
                    self.restore_replaced_tree(canvas, win2);
                    self.apply_layout();
                    self.redraw_window(win2);
                    return;
                }
                let canvas = self.canvas_id_of_window(win1);
                // A window placed by its own `win_pos` — which is what a replaced set does,
                // and what a split does when the event order is the other way round — is
                // taken out first: splitting it in again would leave two leaves for one
                // window, and skipping the split would leave it where `adopt` put it.
                if self.canvas_mut(canvas).layout.holds(win2) {
                    trace!("split for window {win2}, which its own win_pos had placed");
                    self.canvas_mut(canvas).layout.remove(grid2);
                }
                if !self.canvas_mut(canvas).layout.split(win1, win2, grid2, edge) {
                    // The window that was split is not in the tree, so there is no place
                    // to put the new one. Keep it visible instead of losing it.
                    warn!("split of window {win1}, which is not in the layout");
                    self.canvas_mut(canvas).layout.upsert(win2, grid2);
                }
                self.canvas_of_grid.insert(grid2, canvas);
                self.apply_layout();
            }
            WindowLayoutRequest::LayoutReset { tabpage } => {
                // The visible set was replaced; the windows that follow are a new tree.
                //
                // Each canvas's tree is kept, under the tabpage that is being left: a
                // tabpage that is come back to has the same window handles, and the tree is
                // the whole shape it was left in. Without it a return would be rebuilt from
                // arrivals that only say which canvas a window belongs on — every one of
                // them on the base canvas, and as a row.
                let mut trees = HashMap::new();
                for (id, canvas) in self.canvases.iter_mut() {
                    if let Some(root) = canvas.layout.take_tree() {
                        trees.insert(*id, root);
                    }
                }
                self.remember_trees(self.showing_tabpage, trees);
                self.showing_tabpage = tabpage;
                for canvas in self.canvases.values_mut() {
                    canvas.layout.clear();
                }
                // The grid mappings stay: the windows of the set that just left are hidden
                // right after this, and a `win_hide` for a grid no mapping claims routes to
                // the base canvas — the canvas that was drawing it never hears that it is
                // gone and keeps the frame. A grid that comes back on another canvas
                // overwrites its mapping with the `win_pos` that re-places it.
                //
                // The window set itself is cleared: the windows of the tabpage that left
                // are not closed, only no longer shown, so the server never retires them.
                // Keeping them would have the next frame adopt them back onto a canvas; the
                // ones that are still tiled announce themselves in the same batch.
                self.server_tiled.clear();
                // The set that replaced it is what says which canvases have something to
                // draw; what none of its windows land on is closed when the batch is done.
                self.awaiting_set = true;
                trace!(
                    "window set replaced: on tabpage {tabpage}, {} canvases, {} tabpages kept",
                    self.canvases.len(),
                    self.saved_trees.len()
                );
            }
            WindowLayoutRequest::TabpageClose { tabpage } => self.forget_tabpage(tabpage),
            WindowLayoutRequest::MoveCursor { direction, count } => {
                if let Some(edge) = Edge::from_flags(direction) {
                    self.move_focus(edge, count);
                }
            }
            // The server keeps its own frame order and applies these as well, so the
            // tree mirrors them: drift there would make `CTRL-W w` and the screen
            // disagree. None of them is a size the client has to invent — `Resize` is
            // the size the server would have used, and the rest are pure reordering.
            WindowLayoutRequest::Resize { grid, window, width, height } => {
                let Some(canvas) = self.canvas_of_layout(window, grid) else {
                    return;
                };
                if self.canvas_mut(canvas).layout.resize(grid, Size::new(width, height)) {
                    self.apply_layout();
                }
            }
            WindowLayoutRequest::ResizeEqual => {
                for canvas in self.canvases.values_mut() {
                    canvas.layout.equalize();
                }
                self.apply_layout();
            }
            WindowLayoutRequest::Move { grid, window, flags } => {
                let Some(canvas) = self.canvas_of_layout(window, grid) else {
                    return;
                };
                if let Some(edge) = Edge::from_flags(flags)
                    && self.canvas_mut(canvas).layout.move_to_edge(grid, edge)
                {
                    self.apply_layout();
                }
            }
            WindowLayoutRequest::Exchange { grid, window, count } => {
                let Some(canvas) = self.canvas_of_layout(window, grid) else {
                    return;
                };
                if self.canvas_mut(canvas).layout.exchange(grid, count) {
                    self.apply_layout();
                }
            }
            WindowLayoutRequest::Rotate { grid, window, direction, count } => {
                let Some(canvas) = self.canvas_of_layout(window, grid) else {
                    return;
                };
                if self.canvas_mut(canvas).layout.rotate(grid, direction, count) {
                    self.apply_layout();
                }
            }
        }
    }

    /// The canvas that holds `window`, for a layout request Neovim addressed to it.
    ///
    /// Addressed by window, not by the grid the window draws into: a resize hands the window
    /// a new grid, so the grid is no key to the canvas it belongs on. A window no canvas
    /// holds is one this client has not placed; the request is dropped and reported rather
    /// than applied to the base canvas, which would move a window that is not there.
    fn canvas_of_layout(&self, window: u64, grid: u64) -> Option<u64> {
        let canvas = self.canvas_holding(window);
        if canvas.is_none() {
            debug!("layout request for window {window} (grid {grid}), which no canvas holds");
        }
        canvas
    }

    /// The grid Neovim draws `window` into, if the client has it in a layout.
    fn grid_of(&self, window: u64) -> Option<u64> {
        self.canvases
            .values()
            .flat_map(|canvas| canvas.layout.leaves())
            .find(|leaf| leaf.window == window)
            .map(|leaf| leaf.grid)
    }

    /// The canvas that shows `window`, if one does.
    ///
    /// A canvas is looked up by window rather than by grid: Neovim hands out a new grid
    /// for a window it resized, and a grid read off the mapping would pull a window the
    /// client moved back to the canvas it came from.
    fn canvas_holding(&self, window: u64) -> Option<u64> {
        self.canvases.iter().find_map(|(id, canvas)| canvas.layout.holds(window).then_some(*id))
    }

    /// Moves the focus one window over, the way `CTRL-W` navigation asks.
    ///
    /// Neovim reports the movement instead of performing it: under a client-owned layout
    /// its own neighbour search works on a frame tree that does not describe the screen.
    /// So the tree picks the window whose rectangle is entered, and Neovim is told about
    /// it with `nvim_set_current_win()`, which keeps autocommands in step.
    fn move_focus(&mut self, edge: Edge, count: u64) {
        let Some(from) = self.current_grid else {
            return;
        };
        // The cursor is what decides between windows on the same edge, so pass it along
        // in canvas cells rather than grid cells.
        let canvas_id = self.canvas_id_of(from);
        let Some(canvas) = self.canvases.get(&canvas_id) else {
            return;
        };
        let area = self.layout_canvas(canvas_id);
        let origin = canvas
            .layout
            .rects(area)
            .get(&from)
            .map(|rect| (rect.min.x, rect.min.y))
            .unwrap_or((0, 0));
        let cursor = (origin.0 + self.current_cell.0, origin.1 + self.current_cell.1);
        let Some(window) = canvas.layout.neighbor(area, from, edge, count, cursor) else {
            return;
        };
        let Some(handler) = get_active_handler() else {
            return;
        };
        send_ui(ParallelCommand::SetCurrentWindow { window }, &handler);
    }

    /// The area windows are laid out in on canvas `id`: the canvas minus the rows kept
    /// for the command line.
    ///
    /// Neovim still draws the command line (into the message grid) at the bottom of the
    /// canvas, so those rows are not the layout's to fill. Once the cmdline is drawn from
    /// `ext_cmdline` this stays the same; only the drawing changes hands.
    fn layout_canvas(&self, id: u64) -> Size {
        let size = self.canvases.get(&id).map_or_else(Size::default, |canvas| canvas.size);
        Size::new(size.width, size.height.saturating_sub(CMDLINE_ROWS))
    }

    /// The canvas `grid` is laid out on.
    ///
    /// A canvas whose OS window was closed is still a canvas: a window waiting for it to come
    /// back has its cells routed there, where nothing draws them, rather than to the window
    /// the user is looking at.
    fn canvas_id_of(&self, grid: u64) -> u64 {
        self.canvas_of_grid
            .get(&grid)
            .copied()
            .filter(|id| self.canvases.contains_key(id) || self.parked.contains_key(id))
            .unwrap_or_else(|| self.some_canvas())
    }

    /// A canvas that exists, for a window the client has no place for.
    ///
    /// The focused canvas is the one to look at, and the lowest id is the same window while
    /// nothing has the focus — a window arriving during a layout reset. Any canvas beats a
    /// canvas id nothing is drawing: `canvas_mut` would make the record, and the window
    /// would be laid out into an OS window that does not exist. Every canvas in the map has
    /// one, because a canvas that empties is dropped with the window that showed it.
    fn some_canvas(&self) -> u64 {
        self.canvases
            .keys()
            .copied()
            .min_by_key(|id| (u8::from(*id != self.focused_canvas), *id))
            .unwrap_or(DEFAULT_CANVAS)
    }

    /// The pane of `canvas` that holds `at`, in cells.
    ///
    /// A canvas tiles at least one pane, and every pane's rectangle is known: the point is
    /// what tells a drop from another, where a group's own strip would be exact and a pane
    /// boundary is not. A point outside every pane names none.
    fn pane_at(&self, canvas: u64, at: (f32, f32)) -> Option<u64> {
        let state = self.canvases.get(&canvas)?;
        let area = self.layout_canvas(canvas);
        let rects = state.layout.rects(area);
        let x = at.0.floor().max(0.0) as u64;
        let y = at.1.floor().max(0.0) as u64;
        state
            .layout
            .leaves()
            .into_iter()
            .find(|leaf| {
                rects.get(&leaf.grid).is_some_and(|rect| {
                    rect.min.x <= x && x < rect.max.x && rect.min.y <= y && y < rect.max.y
                })
            })
            .map(|leaf| leaf.window)
    }

    /// The side of `pane` that `at` is nearest, in cells of `canvas`.
    ///
    /// A tree with no rectangle for the pane is one the pane is not in, and the right of it is
    /// where the row the window would otherwise join ends it.
    fn edge_at(&self, canvas: u64, pane: u64, at: (f32, f32)) -> Edge {
        let Some(state) = self.canvases.get(&canvas) else {
            return Edge::Right;
        };
        let Some(grid) = state
            .layout
            .leaves()
            .into_iter()
            .find(|leaf| leaf.window == pane)
            .map(|leaf| leaf.grid)
        else {
            return Edge::Right;
        };
        let rects = state.layout.rects(self.layout_canvas(canvas));
        rects.get(&grid).copied().map_or(Edge::Right, |rect| nearest_edge(rect, at))
    }

    /// Outlines the pane of `canvas` that holds `at`, as the pane a carried tab would land
    /// in.
    fn show_tab_drop(&mut self, canvas: u64, at: (f32, f32)) {
        let Some(window) = self.pane_at(canvas, at) else {
            self.hide_tab_drop();
            return;
        };
        let target = TabDropTarget { canvas, window };
        if self.tab_drop_target == Some(target) {
            return;
        }
        self.hide_tab_drop();
        self.draw_tab_drop(target);
        self.tab_drop_target = Some(target);
        self.flush_draw_batch();
    }

    /// Takes the outline of a carried tab's target down.
    fn hide_tab_drop(&mut self) {
        let Some(target) = self.tab_drop_target.take() else {
            return;
        };
        for edge in 0..TAB_DROP_EDGES {
            self.close_chrome_strip(tab_drop_grid(target.canvas, edge));
        }
        self.flush_draw_batch();
    }

    /// Draws the outline of `target`: one strip along each side of the pane.
    ///
    /// The sides are drawn as four strips rather than one rectangle over the pane, because a
    /// rectangle would cover the text it is meant to point at. A pane one cell wide or one
    /// row tall has no inside to leave: it gets the sides it can hold.
    fn draw_tab_drop(&mut self, target: TabDropTarget) {
        let Some(state) = self.canvases.get(&target.canvas) else {
            return;
        };
        let area = self.layout_canvas(target.canvas);
        let rects = state.layout.rects(area);
        let Some(&rect) = state
            .layout
            .leaves()
            .iter()
            .find(|leaf| leaf.window == target.window)
            .and_then(|leaf| rects.get(&leaf.grid))
        else {
            return;
        };
        let style = self.tab_selected_style;
        let width = rect.max.x.saturating_sub(rect.min.x);
        let height = rect.max.y.saturating_sub(rect.min.y);
        if width == 0 || height == 0 {
            return;
        }
        let edges = [
            // Top row, then the bottom one: the full width of the pane.
            GridRect::from_origin_and_size((rect.min.x, rect.min.y).into(), (width, 1).into()),
            GridRect::from_origin_and_size((rect.min.x, rect.max.y - 1).into(), (width, 1).into()),
            // Then the sides, between the two rows already drawn.
            GridRect::from_origin_and_size(
                (rect.min.x, rect.min.y + 1).into(),
                (1, height - 2).into(),
            ),
            GridRect::from_origin_and_size(
                (rect.max.x - 1, rect.min.y + 1).into(),
                (1, height - 2).into(),
            ),
        ];
        for (edge, strip) in edges.into_iter().enumerate() {
            let edge = edge as u64;
            if strip.max.x <= strip.min.x || strip.max.y <= strip.min.y {
                continue;
            }
            let grid = tab_drop_grid(target.canvas, edge);
            self.set_chrome_position(target.canvas, grid, strip);
            let strip_width = strip.max.x - strip.min.x;
            let strip_height = strip.max.y - strip.min.y;
            let cell = GridLineCell {
                text: " ".to_string(),
                highlight_id: Some(style),
                repeat: Some(strip_width),
            };
            if let Some(chrome) = self.windows.get_mut(&grid) {
                for row in 0..strip_height {
                    chrome.draw_grid_line(
                        &mut self.draw_command_batcher,
                        row,
                        0,
                        vec![cell.clone()],
                        &self.defined_styles,
                    );
                }
            }
        }
    }

    /// Canvas `id`, created if it did not exist yet.
    fn canvas_mut(&mut self, id: u64) -> &mut Canvas {
        let chrome = self.chrome;
        self.canvases.entry(id).or_insert_with(|| {
            let mut layout = Layout::new();
            layout.set_chrome(chrome);
            Canvas { layout, size: Size::default() }
        })
    }

    /// Keeps the trees a tabpage was laid out with, until it is announced closed.
    fn remember_trees(&mut self, tabpage: u64, trees: HashMap<u64, Node>) {
        if trees.is_empty() {
            self.saved_trees.remove(&tabpage);
            return;
        }
        self.saved_trees.insert(tabpage, trees);
    }

    /// Drops what is kept for a tabpage the server has closed.
    ///
    /// Nothing else says so: a closed tabpage is absent from the next reset rather than
    /// named by it, and the trees it left would otherwise be kept for the life of the
    /// session.
    fn forget_tabpage(&mut self, tabpage: u64) {
        trace!("tabpage {tabpage} closed: {} tabpages kept", self.saved_trees.len());
        self.saved_trees.remove(&tabpage);
    }

    /// Puts `window`, drawing into `grid`, on `canvas`.
    ///
    /// A window of a replaced set has no `win_split` to place it: the set is announced as a
    /// whole, so the client is what decides where each one goes. `upsert` would only refresh a
    /// window a tree already holds and drop the rest, which is how a tabpage with several
    /// windows arrived as one; `adopt` places a window the tree does not hold and refreshes
    /// the grid of one it does, which is both cases.
    ///
    /// `moved` is a window put on a canvas of its own by a gesture: its cells are drawn by a
    /// renderer that holds none of them, so its grid is sent again.
    fn place_window(&mut self, canvas: u64, window: u64, grid: u64, moved: bool) {
        self.restore_replaced_tree(canvas, window);
        if !self.canvas_mut(canvas).layout.adopt(window, grid) {
            debug!("win_pos for window {window} (grid {grid}) found nowhere to go");
        }
        self.canvas_of_grid.insert(grid, canvas);
        self.apply_layout();
        if moved {
            self.redraw_window(window);
        }
    }

    /// Holds `window` until `canvas` has an OS window to draw it in, and asks for one.
    ///
    /// The canvas is one this client closed when a tabpage had nothing for it, so it is asked
    /// for by name: the window layer opens it again where the closed one was, and reports the
    /// canvas, which is when the window is put on it.
    fn park_window(&mut self, canvas: u64, window: u64, grid: u64) {
        let waiting = self.parked.entry(canvas).or_default();
        match waiting.iter_mut().find(|(held, _)| *held == window) {
            // `win_pos` is announced more than once for a window while it is not drawn, and
            // the last grid it names is the one it is drawn into.
            Some(held) => held.1 = grid,
            None => {
                trace!("window {window} waits for canvas {canvas} to have an OS window");
                waiting.push((window, grid));
            }
        }
        // Kept so the canvas it is waiting for is where its cells would go: nothing draws them
        // until the window is back, and drawing them somewhere else puts them on screen there.
        self.canvas_of_grid.insert(grid, canvas);
        if self.reopening.insert(canvas) {
            let payload = EventPayload::for_canvas(UserEvent::ReopenCanvas { canvas }, canvas);
            let _ = self.event_loop_proxy.send_event(payload);
        }
    }

    /// Lays the windows that were waiting for `canvas` on it.
    ///
    /// The window layer reports a canvas with an OS window, which is the moment the windows
    /// held for it have some place to be drawn.
    fn place_parked(&mut self, canvas: u64) {
        self.reopening.remove(&canvas);
        let Some(windows) = self.parked.remove(&canvas) else {
            return;
        };
        for (window, grid) in windows {
            trace!("canvas {canvas} takes waiting window {window} (grid {grid})");
            self.restore_replaced_tree(canvas, window);
            if !self.canvas_mut(canvas).layout.adopt(window, grid) {
                debug!("waiting window {window} found nowhere to go on canvas {canvas}");
            }
            self.canvas_of_grid.insert(grid, canvas);
            self.redraw_window(window);
        }
        self.apply_layout();
    }

    /// The canvas whose remembered tree for the tabpage on screen holds `window`.
    ///
    /// The shape of a tabpage is filed under the canvas it was left on, so that is the canvas
    /// a window of it belongs on — whether or not that canvas still has an OS window.
    fn saved_canvas_of(&self, window: u64) -> Option<u64> {
        self.saved_trees
            .get(&self.showing_tabpage)?
            .iter()
            .find_map(|(canvas, root)| Layout::tree_holds(root, window).then_some(*canvas))
    }

    /// A canvas with nothing of the tabpage that is arriving on it yet.
    ///
    /// Neovim draws one tabpage, so a window of the set that arrives is the only thing a
    /// canvas can put on screen. The first one goes to the focused canvas, because that is
    /// the window the user is looking at; each one after it to a canvas that is still empty,
    /// so a tabpage spreads over the OS windows that are there instead of piling onto one and
    /// leaving the rest blank.
    fn unused_canvas(&self) -> Option<u64> {
        let empty =
            |id: &u64| self.canvases.get(id).is_some_and(|state| state.layout.leaves().is_empty());
        if empty(&self.focused_canvas) {
            return Some(self.focused_canvas);
        }
        self.canvases.keys().copied().filter(empty).min()
    }

    /// Whether `window` is waiting for a canvas to have an OS window.
    fn is_parked(&self, window: u64) -> bool {
        self.parked.values().flatten().any(|(parked, _)| *parked == window)
    }

    /// Closes the OS windows of the canvases the tabpage that just arrived has nothing for.
    ///
    /// A canvas is only a tiling area, and a tabpage is a layout scope: one that none of the
    /// arriving windows landed on has no cells to show, and an OS window drawing nothing is
    /// what a user reads as broken. It goes the same way a canvas that ran out of windows
    /// already does, and keeps the shape it was left in so the tabpage that needs it comes
    /// back to it.
    fn close_leftover_canvases(&mut self) {
        let empty: Vec<u64> = self
            .canvases
            .iter()
            .filter(|(_, state)| state.layout.leaves().is_empty())
            .map(|(id, _)| *id)
            .collect();
        if empty.len() == self.canvases.len() {
            // Nothing arrived, so this is not a set that spread: closing every window would
            // leave the session with none.
            return;
        }
        for canvas in empty {
            self.drop_canvas(canvas);
        }
    }

    /// Puts a canvas's tree from before the reset back, if `window` belongs in it.
    ///
    /// The first window that asks for a canvas decides: if the tabpage it belongs to is
    /// the one that canvas was holding, the whole tree goes back and every later arrival
    /// only refreshes its grid. A tree holding another tabpage's windows would draw them
    /// for a frame before the frame check pruned them, so it is dropped instead.
    fn restore_replaced_tree(&mut self, canvas: u64, window: u64) {
        let Some(trees) = self.saved_trees.get_mut(&self.showing_tabpage) else {
            return;
        };
        let Some(root) = trees.remove(&canvas) else {
            return;
        };
        if !Layout::tree_holds(&root, window) {
            return;
        }
        trace!(
            "canvas {canvas} takes its tree back for window {window} on tabpage {}",
            self.showing_tabpage
        );
        self.canvas_mut(canvas).layout.place_tree(root);
    }

    /// Forgets that the server tiles the window drawn into `grid`.
    ///
    /// Called for the window before its leaf is taken out, because the leaf is the only
    /// place the client maps a grid back to a window.
    fn retire_tiled(&mut self, grid: u64) {
        let canvas = self.canvas_id_of(grid);
        let window = self.canvases.get(&canvas).and_then(|canvas| canvas.layout.window(grid));
        if let Some(window) = window {
            self.server_tiled.remove(&window);
        }
    }

    /// Compares the tree with the windows Neovim says it tiles, and repairs a difference.
    ///
    /// Order cannot be compared — under a client-owned layout the tree's order *is* the
    /// screen's, and the server is told about it rather than the other way round — but the
    /// set can, and it is what a layout request that could not be mapped corrupts. The
    /// repair leans towards leaving a window visible: a leaf the server no longer lists is
    /// dropped, and a window it lists that no canvas holds joins the focused one.
    fn check_server_windows(&mut self) {
        let leaves =
            self.canvases.values().flat_map(|canvas| canvas.layout.leaves()).collect::<Vec<_>>();
        let Drift { stray, missing } = layout_drift(&leaves, &self.server_tiled);
        if stray.is_empty() && missing.is_empty() {
            return;
        }

        warn!(
            "the layout and the windows Neovim tiles disagree: stray {stray:?}, missing \
             {missing:?}; rebuilding from the windows Neovim shows"
        );
        for (_, grid) in stray {
            self.remove_from_canvas(grid);
        }
        // The focused canvas is the one the user is looking at, so it is where a window
        // the tree lost can still be read.
        let canvas = self.focused_canvas;
        for (window, grid) in missing {
            if self.is_parked(window) {
                // Waiting for the canvas it belongs on to have an OS window again, which is
                // a place, not a missing leaf.
                continue;
            }
            warn!("putting window {window} (grid {grid}) back on canvas {canvas}");
            if self.canvas_mut(canvas).layout.adopt(window, grid) {
                self.canvas_of_grid.insert(grid, canvas);
            }
        }
        self.apply_layout();
    }

    /// Takes `grid` out of the tree, wherever it was.
    fn remove_from_canvas(&mut self, grid: u64) -> bool {
        let canvas = self.canvas_id_of(grid);
        let removed =
            self.canvases.get_mut(&canvas).is_some_and(|canvas| canvas.layout.remove(grid));
        if removed {
            self.canvas_of_grid.remove(&grid);
        }
        removed
    }

    /// Puts the tree leaf of `grid` on `canvas`.
    ///
    /// Window handles are Neovim's, not a canvas's, so a window changes canvas without the
    /// server hearing about it: the leaf leaves one tree and joins the other, and the next
    /// layout pass gives it a rectangle there. Which OS window shows that canvas is the
    /// caller's business.
    ///
    /// `at` is where the window was let go of, in cells of `canvas`: the pane it was dropped
    /// on takes it on the side nearest the point, so a window dragged into the left half of a
    /// pane ends up left of it. A canvas the point names no pane of is the row the window
    /// joins the end of.
    fn move_to_canvas(&mut self, grid: u64, canvas: u64, at: Option<(f32, f32)>) -> bool {
        let from = self.canvas_id_of(grid);
        trace!("move grid {grid} from canvas {from} to canvas {canvas} at {at:?}");
        if from == canvas {
            return false;
        }
        let Some(window) = self.canvases.get(&from).and_then(|state| state.layout.window(grid))
        else {
            return false;
        };
        // A window the tree already holds is refreshed rather than split in twice.
        let target =
            at.and_then(|at| self.pane_at(canvas, at).map(|pane| (pane, at))).filter(|_| {
                self.canvases.get(&canvas).is_some_and(|state| state.layout.window(grid).is_none())
            });
        if let Some(source) = self.canvases.get_mut(&from) {
            source.layout.remove(grid);
        }
        // The window is no longer part of `from`: what it drew there is still on screen,
        // so it is closed on the canvas it left rather than redrawn on the one it joined.
        self.send_canvas_batch(
            from,
            vec![DrawCommand::Window { grid_id: grid, command: WindowDrawCommand::Close }],
        );
        let moved = match target {
            Some((pane, at)) => {
                let edge = self.edge_at(canvas, pane, at);
                self.canvas_mut(canvas).layout.split(pane, window, grid, edge)
            }
            None => self.canvas_mut(canvas).layout.adopt(window, grid),
        };
        if !moved {
            return false;
        }
        self.canvas_of_grid.insert(grid, canvas);
        self.apply_layout();
        if self.canvases.get(&from).is_some_and(|state| state.layout.leaves().is_empty()) {
            self.drop_canvas(from);
        }
        true
    }

    /// Removes a canvas no window is left on, and the chrome that was drawn on it.
    ///
    /// A canvas is only a tiling area: with nothing tiled on it no OS window can show it,
    /// so the window layer is told to close the one that did. A canvas whose view is
    /// already gone, as in a merge, makes that a no-op.
    ///
    /// The base canvas goes the same way. It is where Neovim draws its own grid, and the
    /// answer for a window the client has no place for, but an empty one is a window with
    /// nothing to draw. Closing it leaves no canvas without a window to show it, and
    /// `some_canvas` sends the next window that has no place to one that does have a window.
    fn drop_canvas(&mut self, canvas: u64) {
        trace!("dropping canvas {canvas}");
        if self.tab_pill.as_ref().is_some_and(|pill| pill.canvas == canvas) {
            // The pill was drawn there and the OS window goes with the canvas: nothing is
            // left to carry it, and the drag ends with the window it started in.
            self.tab_pill = None;
        }
        self.canvases.remove(&canvas);
        if self.focused_canvas == canvas {
            // The base canvas when it is still there, and the lowest id otherwise: the dot
            // the next window without a place is meant to land on.
            self.focused_canvas = self
                .canvases
                .keys()
                .copied()
                .min_by_key(|id| (u8::from(*id != DEFAULT_CANVAS), *id))
                .unwrap_or(DEFAULT_CANVAS);
        }
        self.canvas_titles.remove(&canvas);
        // Nothing is left to show a grid that was only here, and the id will come back: a
        // mapping kept for it would route a later window's draws to a canvas that is gone.
        self.canvas_of_grid.retain(|_, held| *held != canvas);
        // The memory of where a tabpage's windows were is kept: the OS window is closed, but
        // the canvas comes back to the same shape when a tabpage that needs it does.
        self.parked.remove(&canvas);
        self.reopening.remove(&canvas);
        self.applied_order.remove(&canvas);
        self.applied_rects.remove(&canvas);
        self.cmdline_drawn.remove(&canvas);
        // The strips of this canvas are drawn on it, and every one of them would stay on
        // screen otherwise: no window is left to repaint it.
        if self.tab_drop_target.is_some_and(|target| target.canvas == canvas) {
            // The outline is drawn on the canvas that is going: nothing would take it down.
            self.tab_drop_target = None;
        }
        let separators = self.separator_strips.remove(&canvas).unwrap_or_default();
        self.close_chrome_strip(cmdline_grid(canvas));
        self.close_chrome_strip(message_grid(canvas));
        for index in 0..separators {
            self.close_chrome_strip(separator_grid(canvas, index));
        }
        let payload = EventPayload::for_canvas(UserEvent::CanvasEmptied { canvas }, canvas);
        let _ = self.event_loop_proxy.send_event(payload);
    }

    /// An id no canvas, remembered canvas or waiting window is using.
    ///
    /// A canvas that loses its OS window keeps what it was: its tree stays filed under the
    /// tabpage it was left on, and the windows that arrive for it wait in `parked`. An id
    /// handed out twice would give a new canvas that other one's shape and windows, so all of
    /// it is what the search skips. Canvas 0 is Neovim's own grid and is never granted.
    fn next_canvas(&self) -> u64 {
        (1..)
            .find(|id| {
                !self.canvases.contains_key(id)
                    && !self.parked.contains_key(id)
                    && !self.saved_trees.values().any(|trees| trees.contains_key(id))
            })
            .unwrap_or(DEFAULT_CANVAS)
    }

    /// Applies a request from the window layer.
    fn handle_command(&mut self, command: EditorCommand) {
        match command {
            EditorCommand::SetCanvasSize { canvas, size } => {
                let is_new = !self.canvases.contains_key(&canvas);
                self.canvas_mut(canvas).size = size;
                // A canvas that has just been given a window is the one thing that never
                // heard `default_colors_set`: it arrives once, at startup, and one is handed
                // to the canvases that exist when it is queued. Without this the window comes
                // up in Neovide's own colours instead of the colorscheme's — a torn-off
                // window is dark while every other one is not. A canvas only this size for a
                // new OS window is sent this once; later reports are resizes of the same one.
                if is_new {
                    self.send_canvas_batch(
                        canvas,
                        vec![DrawCommand::DefaultStyleChanged(Style::new(
                            self.default_colors.clone(),
                        ))],
                    );
                    // A canvas opened again for windows that were waiting for it.
                    self.place_parked(canvas);
                }
                self.apply_layout();
            }
            EditorCommand::MoveCurrentWindowToCanvas(canvas) => {
                let Some(grid) = self.current_grid else {
                    return;
                };
                self.move_to_canvas(grid, canvas, None);
            }
            EditorCommand::TabDropOnWindow { window, buffer, canvas, at } => {
                // Another pane of this window takes the tab whole, as any drop on a pane does;
                // its own pane is a place on its strip, and the cell is that place.
                match self.pane_at(canvas, at) {
                    Some(pane) if pane != window => self.move_tab(window, buffer, pane, u64::MAX),
                    _ => self.move_tab(window, buffer, window, at.0.max(0.0) as u64),
                }
            }
            EditorCommand::MoveTabToCanvas { window, buffer, canvas, at } => {
                // The tab is named by the buffer it shows, so nothing here has to map a
                // column back through what the strip was drawn with.
                if !self.tabs.get(&window).is_some_and(|tabs| tabs.contains(&buffer)) {
                    return;
                }
                let list = self.tabs.get(&window).cloned().unwrap_or_default();
                // The group that takes it is the one the tab was let go over. A canvas can
                // hold several panes, and the pointer is what tells them apart; a drop that
                // names no point is the group Neovim's cursor is in, which is where a group
                // of one pane would be anyway.
                let target = at.and_then(|at| self.pane_at(canvas, at)).or_else(|| {
                    self.canvases.get(&canvas).and_then(|canvas| canvas.layout.focus_target())
                });
                let Some(target) = target else {
                    return;
                };
                if target == window {
                    return;
                }
                if list.len() <= 1 {
                    self.merge_only_tab(window, buffer, target, None);
                    return;
                }
                self.leave_tab(window, buffer, &list);
                // The tab is on the other strip before the switch confirms it, so neither
                // strip flickers back to what it showed a moment ago.
                let taken = self.tabs.entry(target).or_default();
                if !taken.contains(&buffer) {
                    taken.push(buffer);
                }
                self.draw_tabs();
                if let Some(handler) = get_active_handler() {
                    send_ui(ParallelCommand::SetWindowBuffer { window: target, buffer }, &handler);
                }
            }
            EditorCommand::ShowTabDrop { canvas, at } => self.show_tab_drop(canvas, at),
            EditorCommand::HideTabDrop => self.hide_tab_drop(),
            EditorCommand::RequestPaneDrag { window } => {
                // The drag is the view's the press started in, which is the canvas holding it.
                let Some(canvas) = self.canvas_holding(window) else {
                    return;
                };
                let Some(title) = self
                    .tab_current
                    .get(&window)
                    .and_then(|buffer| self.tab_labels.get(buffer))
                    .map(group_title)
                else {
                    return;
                };
                let (foreground, background) = self.attr_colors(self.tab_selected_style);
                let payload = EventPayload::for_canvas(
                    UserEvent::StartPaneDrag { window, title, foreground, background },
                    canvas,
                );
                let _ = self.event_loop_proxy.send_event(payload);
            }
            EditorCommand::RequestCanvas(use_for) => {
                let canvas = self.next_canvas();
                trace!("canvas {canvas} granted for {use_for:?}");
                let payload =
                    EventPayload::for_canvas(UserEvent::CanvasGranted { canvas, use_for }, canvas);
                let _ = self.event_loop_proxy.send_event(payload);
            }
            EditorCommand::TearOffTab { window, buffer, canvas } => {
                trace!("tear off buffer {buffer} of window {window} onto canvas {canvas}");
                if !self.tabs.get(&window).is_some_and(|tabs| tabs.contains(&buffer)) {
                    // The tab went away between the press and the drop — closed from another
                    // window, or by an autocmd on the way. The OS window for it was opened
                    // before this arrived, and nothing would ever be drawn into it.
                    trace!("buffer {buffer} is no tab of window {window}: closing canvas {canvas}");
                    self.drop_canvas(canvas);
                    return;
                }
                let Some(grid) = self.grid_of(window) else {
                    return;
                };
                let list = self.tabs.get(&window).cloned().unwrap_or_default();
                if list.len() <= 1 {
                    // The group has nothing else to show: the window itself is what goes,
                    // and its canvas is left empty and closed like any other move. The
                    // window was torn off, not dropped anywhere, so it takes the whole of
                    // the canvas it was given.
                    self.move_to_canvas(grid, canvas, None);
                    return;
                }
                // The tab leaves this group, and the group shows its neighbour while the
                // torn-off buffer is on its way to the window made for it.
                self.leave_tab(window, buffer, &list);
                self.draw_tabs();
                let Some(handler) = get_active_handler() else {
                    return;
                };
                send_ui(ParallelCommand::SplitWindow { window, buffer, canvas }, &handler);
            }
            EditorCommand::MoveWindowToCanvas { window, canvas, at } => {
                let Some(grid) = self.grid_of(window) else {
                    return;
                };
                self.move_to_canvas(grid, canvas, at);
            }
            EditorCommand::FocusCanvas { canvas } => {
                // The command line follows the window being typed in, whether or not
                // Neovim's current window has to change for that.
                self.take_focus(canvas);
                let Some(target) =
                    self.canvases.get(&canvas).and_then(|canvas| canvas.layout.focus_target())
                else {
                    return;
                };
                let already = self
                    .current_grid
                    .and_then(|grid| self.canvases.values().find_map(|c| c.layout.window(grid)))
                    == Some(target);
                if already {
                    return;
                }
                let Some(handler) = get_active_handler() else {
                    return;
                };
                trace!("canvas {canvas} took the focus: making window {target} current");
                send_ui(ParallelCommand::SetCurrentWindow { window: target }, &handler);
            }
            EditorCommand::MergeTabsIntoCanvas { from, into } => {
                self.merge_tabs_into_canvas(from, into);
            }
            EditorCommand::DismissMessages => {
                if self.ext_windows && !self.messages.is_empty() {
                    // A message or the `:messages` history is what the user is dismissing, and
                    // either of them goes now that they have done something; `clear()` ends the
                    // paging with the messages.
                    self.dismiss_messages();
                    // No redraw follows a dismissal: nothing changed on Neovim's side, so
                    // the batch that clears the band has to be sent from here or the message
                    // stays on screen.
                    self.flush_draw_batch();
                }
            }
        }
    }

    /// The canvas holding `window`, for a tree operation that only knows the handle.
    fn canvas_id_of_window(&self, window: u64) -> u64 {
        self.canvases
            .iter()
            .find_map(|(id, canvas)| canvas.layout.holds(window).then_some(*id))
            .unwrap_or_else(|| self.some_canvas())
    }

    /// Places every window from the tree, and tells Neovim the sizes it chose.
    ///
    /// This is the point where the client, not the server, decides the layout: the
    /// rectangles come from [`Layout::settle`], and each one is reported back with
    /// `nvim_ui_try_resize_grid` so that the server's idea of the size agrees with what
    /// is drawn. Only the text area is reported — the statusline row below each window
    /// belongs to the client — and sizes that were already reported are not sent again.
    fn apply_layout(&mut self) {
        let canvases: Vec<u64> = self.canvases.keys().copied().collect();
        for id in canvases {
            self.apply_canvas(id);
        }

        // The strips hang off the same rectangles, so they are redrawn whenever the layout
        // is. What they read comes from the cache — the order this client keeps and the
        // labels Neovim pushed — so a layout pass asks nothing: an RPC here would be one per
        // pass, and every RPC can dirty the screen, which is a loop rather than a redraw.
        self.reposition_floats();
        self.draw_tabs();
        self.draw_statuslines();
        self.draw_footer();
        self.draw_messages();
        self.update_titles();
    }

    /// Places the windows of canvas `id`, and tells Neovim the sizes it chose.
    fn apply_canvas(&mut self, id: u64) {
        let canvas = self.layout_canvas(id);
        if canvas.width == 0 || canvas.height == 0 {
            return;
        }

        let (rects, leaves) = {
            let Some(state) = self.canvases.get_mut(&id) else {
                return;
            };
            let rects = state.layout.settle(canvas);
            let leaves = state.layout.leaves();
            (rects, leaves)
        };
        if self.applied_rects.get(&id) != Some(&rects) {
            trace!("apply_layout canvas={id} size={canvas:?} leaves={leaves:?} rects={rects:?}");
            self.applied_rects.insert(id, rects.clone());
        }
        let order: Vec<u64> = leaves.iter().map(|leaf| leaf.window).collect();
        if self.applied_order.get(&id) != Some(&order) {
            trace!("layout order canvas={id} windows={order:?}");
            self.applied_order.insert(id, order);
        }
        for leaf in leaves {
            let Some(area) = rects.get(&leaf.grid) else {
                continue;
            };
            let text = {
                let Some(state) = self.canvases.get(&id) else {
                    return;
                };
                state.layout.text_rect(*area)
            };
            self.set_window_position(
                leaf.grid,
                TiledWindowLayout { window: leaf.window, rect: text },
            );

            let size = Size::new(text.max.x - text.min.x, text.max.y - text.min.y);
            if size.width == 0 || size.height == 0 {
                continue;
            }
            if self.reported_sizes.get(&leaf.grid) == Some(&size) {
                continue;
            }
            self.reported_sizes.insert(leaf.grid, size);
            if let Some(handler) = get_active_handler() {
                send_ui(
                    ParallelCommand::ResizeWindow {
                        grid: leaf.grid,
                        width: size.width,
                        height: size.height,
                    },
                    &handler,
                );
            }
        }
    }

    /// Records that `window` shows `buffer`, which is what makes it a tab of that group.
    ///
    /// A buffer the group already has is not added twice: it keeps the place it was put in.
    /// A group that shows a buffer again after it left — `:b other` — gets its tab back at
    /// the end, which is where a buffer comes back to.
    fn record_window_buffer(&mut self, window: u64, buffer: u64) {
        let tabs = self.tabs.entry(window).or_default();
        if !tabs.contains(&buffer) {
            tabs.push(buffer);
        }
        self.tab_current.insert(window, buffer);
        self.prune_strip(window);
        self.draw_tabs_now();
        self.update_titles();
    }

    /// Takes the buffers that cannot be a tab off `window`'s strip.
    ///
    /// A buffer may be one when Neovim says so, and the buffer the window shows is one
    /// whatever it is: a group with nothing left on its strip has nothing to draw.
    fn prune_strip(&mut self, window: u64) {
        let Some(tabs) = self.tabs.get_mut(&window) else {
            return;
        };
        let current = self.tab_current.get(&window).copied();
        tabs.retain(|buffer| {
            Some(*buffer) == current || self.tab_labels.get(buffer).is_none_or(|label| label.tab)
        });
    }

    /// Takes every buffer that cannot be a tab off every strip.
    ///
    /// What a `buf_tab` that takes a buffer off the list looks like: the buffer stays in
    /// every group's order until the order is swept, which is what this does.
    fn prune_strips(&mut self) {
        let windows: Vec<u64> = self.tabs.keys().copied().collect();
        for window in windows {
            self.prune_strip(window);
        }
    }

    /// Acts on the release that ends a press on the tab strip over `window`.
    ///
    /// The tabs were drawn here, so which buffer a cell belongs to comes from the runs the
    /// last draw recorded. A press on a tab's close glyph that comes up on that same tab
    /// closes it. A release on the tab that was pressed picks it, on another tab of the same
    /// strip reorders the tab there, on another strip of the same OS window moves it to that
    /// group, and on a pane — its strip or its text — moves it to the group that pane shows.
    /// Its own pane, and off the window, drops it nowhere.
    fn handle_tab_release(
        &mut self,
        window: u64,
        from: u64,
        to: Option<(u64, u64)>,
        at: GridPos<f32>,
    ) {
        let Some(run) = self.tab_run_at(window, from) else {
            return;
        };
        if closes_on_release(run, from, window, to) {
            self.close_tab(window, run.buffer);
            return;
        }
        let Some((strip, column)) = to else {
            // Let go of over a pane rather than over a strip: the tab joins that pane's
            // group, at the end of its list, which is the rule a drop from another OS window
            // already follows. Its own pane is where it already is.
            let target =
                self.canvas_holding(window).and_then(|canvas| self.pane_at(canvas, (at.x, at.y)));
            if let Some(target) = target.filter(|target| *target != window) {
                self.move_tab(window, run.buffer, target, u64::MAX);
            }
            return;
        };
        if strip == window && self.tab_at_column(window, column) == Some(run.buffer) {
            self.show_tab(window, run.buffer);
            return;
        }
        self.move_tab(window, run.buffer, strip, column);
    }

    /// Runs a strip request Nvim named, against the strip of the window it names.
    ///
    /// Nothing about this is a key the client took: Nvim says what the user asked for — a
    /// mapping, or a gesture the client reported through it — and the order, the selection and
    /// the buffers are the client's, so this is where it happens.
    fn handle_tab_command(&mut self, window: u64, command: TabCommand) {
        let list = self.tabs.get(&window).cloned().unwrap_or_default();
        let Some(current) = self.tab_current.get(&window).copied() else {
            return;
        };
        match command {
            TabCommand::Next | TabCommand::Previous => {
                if list.is_empty() {
                    return;
                }
                let at = list.iter().position(|held| *held == current).unwrap_or(0);
                // Wrapping, because a group of two tabs has nowhere else to go and the key
                // would otherwise do nothing half the time.
                let next = if matches!(command, TabCommand::Next) {
                    list[(at + 1) % list.len()]
                } else {
                    list[(at + list.len() - 1) % list.len()]
                };
                self.show_tab(window, next);
            }
            TabCommand::Select(position) => {
                if let Some(buffer) = list.get(position.saturating_sub(1) as usize).copied() {
                    self.show_tab(window, buffer);
                }
            }
            TabCommand::Close => self.close_tab(window, current),
            TabCommand::Detach => self.detach_tab(window, current),
            TabCommand::Move { canvas, forward } => {
                self.move_tab_along(window, current, canvas, forward);
            }
        }
    }

    /// Asks for an OS window of its own for the tab `window` shows.
    ///
    /// A last tab alone on its canvas is not detached: the tear-off moves the window itself,
    /// so the OS window the tab is in would be closed and another opened where the window
    /// layer puts it, which looks like the window jumping for no reason. What is left behind
    /// keeps this answer for the drag too.
    fn detach_tab(&mut self, window: u64, buffer: u64) {
        let canvas = self.canvas_id_of_window(window);
        let last_of_group = self.tabs.get(&window).is_none_or(|list| list.len() <= 1);
        let alone_on_canvas =
            self.canvases.get(&canvas).is_some_and(|state| state.layout.leaves().len() <= 1);
        if last_of_group && alone_on_canvas {
            return;
        }
        trace!("detaching tab {buffer} of window {window}");
        let _ = self
            .event_loop_proxy
            .send_event(EventPayload::all(UserEvent::TearOffTab { window, buffer }));
    }

    /// Moves the tab `window` shows to another group: the next window of its canvas, or the
    /// next OS window's.
    ///
    /// Both wrap, so a canvas of two windows and a session of two OS windows have somewhere to
    /// go in either direction. The tab lands at the end of the strip that takes it, the way a
    /// tab dropped on that group with the pointer does, and a move that names the group the tab
    /// is already in does nothing.
    fn move_tab_along(&mut self, window: u64, buffer: u64, canvas: bool, forward: bool) {
        let target = if canvas {
            self.neighbor_canvas(window, forward)
        } else {
            self.neighbor_window(window, forward)
        };
        if let Some(target) = target.filter(|target| *target != window) {
            self.move_tab(window, buffer, target, u64::MAX);
        }
    }

    /// The window the next group along would be showing, in the canvas `window` is on.
    ///
    /// The order is the one the layout draws in, which is the order of a `:wincmd w`: the tree
    /// walked left to right, top to bottom.
    fn neighbor_window(&mut self, window: u64, forward: bool) -> Option<u64> {
        let canvas = self.canvas_id_of_window(window);
        let holders = self.canvases.get(&canvas)?.layout.leaves();
        let at = holders.iter().position(|leaf| leaf.window == window)?;
        let count = holders.len();
        let next = if forward { (at + 1) % count } else { (at + count - 1) % count };
        holders.get(next).map(|leaf| leaf.window)
    }

    /// The window the next OS window along would be showing.
    ///
    /// A canvas is the client's, and the id order is the order they were made in: the oldest
    /// OS window is the first, which is where "the next one" starts counting from.
    fn neighbor_canvas(&mut self, window: u64, forward: bool) -> Option<u64> {
        let canvas = self.canvas_id_of_window(window);
        let ids: Vec<u64> = self.canvases.keys().copied().collect();
        let at = ids.iter().position(|id| *id == canvas)?;
        let count = ids.len();
        // One OS window has no next one, and wrapping onto itself would move nothing anyway:
        // saying so keeps the caller from asking.
        if count <= 1 {
            return None;
        }
        let next = if forward { (at + 1) % count } else { (at + count - 1) % count };
        let state = self.canvases.get(&ids[next])?;
        state.layout.focus_target()
    }

    /// Switches `window` to `buffer`, unless it already shows it.
    fn show_tab(&mut self, window: u64, buffer: u64) {
        if self.tab_current.get(&window) == Some(&buffer) {
            return;
        }
        let Some(handler) = get_active_handler() else {
            return;
        };
        send_ui(ParallelCommand::SetWindowBuffer { window, buffer }, &handler);
    }

    /// Moves the tab of `buffer` from one group to another, or within its own strip.
    ///
    /// A tab is a buffer a group remembers, so this is client state alone: the order changes
    /// here, and only a move to another group has to tell the server, because that group has
    /// to start showing the buffer.
    fn move_tab(&mut self, from: u64, buffer: u64, to: u64, column: u64) {
        let Some(source) = self.tabs.get(&from).cloned() else {
            return;
        };
        if !source.contains(&buffer) {
            return;
        }
        if from != to && source.len() <= 1 {
            let at = Some(self.tab_drop_index(to, column, buffer));
            self.merge_only_tab(from, buffer, to, at);
            return;
        }
        let index = self.tab_drop_index(to, column, buffer);
        if from == to {
            let Some(tabs) = self.tabs.get_mut(&from) else {
                return;
            };
            let Some(position) = tabs.iter().position(|held| *held == buffer) else {
                return;
            };
            let held = tabs.remove(position);
            tabs.insert(index.min(tabs.len()), held);
            self.draw_tabs_now();
            return;
        }
        trace!("tab {buffer} moving from group {from} to {to} at {column}");
        // The source group gives the tab up the same way a close does, so it stays gone
        // there until that window shows the buffer again.
        self.leave_tab(from, buffer, &source);
        let taken = self.tabs.entry(to).or_default();
        taken.retain(|held| *held != buffer);
        taken.insert(index.min(taken.len()), buffer);
        self.draw_tabs_now();
        // The group that took the tab shows it, which is a switch the drawn strip already
        // claims: `show_tab` would see nothing to do.
        if let Some(handler) = get_active_handler() {
            send_ui(ParallelCommand::SetWindowBuffer { window: to, buffer }, &handler);
        }
    }

    /// Moves a group's only tab into another group, closing the group it came from.
    ///
    /// A group with one tab is that tab: there is nothing left to show once it leaves, so the
    /// window closes with it rather than sitting empty. Dropping such a tab on another group
    /// therefore merges the two, which is what the gesture looks like it does — leaving the
    /// tab where it was is the one answer the drop cannot mean.
    ///
    /// The tab joins the target before the source closes, so the buffer is on screen somewhere
    /// while the close travels. The source window is closed by the server rather than by the
    /// canvas machinery: closing it here would merge a lone window back into another canvas,
    /// which is the opposite of merging its tab away.
    fn merge_only_tab(&mut self, from: u64, buffer: u64, to: u64, at: Option<usize>) {
        if !self.tabs.get(&from).is_some_and(|tabs| tabs.contains(&buffer)) {
            return;
        }
        trace!("tab {buffer} merging group {from} into {to}");
        let position = at.unwrap_or(usize::MAX);
        let taken = self.tabs.entry(to).or_default();
        taken.retain(|held| *held != buffer);
        taken.insert(position.min(taken.len()), buffer);
        if let Some(handler) = get_active_handler() {
            send_ui(ParallelCommand::SetWindowBuffer { window: to, buffer }, &handler);
            send_ui(ParallelCommand::CloseWindow { window: from }, &handler);
        }
        // The source group's strip goes with the window: it is on its way out, and drawing
        // its tab meanwhile would put the tab on screen twice.
        self.tabs.remove(&from);
        self.tab_current.remove(&from);
        self.draw_tabs_now();
    }

    /// Takes the tabs of every window on `from` onto the first window of `into`.
    ///
    /// This is what closing an OS window does: its panes are not rearranged onto the window
    /// that is left — nobody arranged them there — they go away, and the buffers they showed
    /// stay open as tabs of the group that survives. The group that takes them is the oldest
    /// split of the canvas that is left, the same one for every tab, so a window closed with a
    /// 2x2 of panes contributes four strips' worth of tabs to one strip.
    ///
    /// A buffer the surviving group already has is not added twice, and the group ends up
    /// showing the first tab that came from the closed window, so what was just closed is what
    /// is on screen afterwards.
    fn merge_tabs_into_canvas(&mut self, from: u64, into: u64) {
        let panes: Vec<u64> = self
            .canvases
            .get(&from)
            .map(|state| state.layout.leaves().iter().map(|leaf| leaf.window).collect())
            .unwrap_or_default();
        if panes.is_empty() {
            // Nothing on it was showing anything: there is no tab to keep.
            self.drop_canvas(from);
            self.apply_layout();
            return;
        }
        // The oldest split of the canvas that is left: the first leaf its tree holds, which is
        // where a canvas that was never arranged keeps its only window.
        let target = self
            .canvases
            .get(&into)
            .and_then(|state| state.layout.leaves().first().map(|leaf| leaf.window));
        let Some(target) = target else {
            // The canvas taking them has no window to put a tab on, which a canvas with a size
            // always has; dropping `from` keeps the windows it had rather than losing them.
            trace!("canvas {into} has no window to take the tabs of canvas {from}");
            return;
        };

        let mut first_merged: Option<u64> = None;
        for window in panes {
            let list = self.tabs.get(&window).cloned().unwrap_or_default();
            for buffer in list {
                let taken = self.tabs.entry(target).or_default();
                if !taken.contains(&buffer) {
                    taken.push(buffer);
                }
                first_merged.get_or_insert(buffer);
            }
            // The pane goes with the OS window it was drawn in. Its tabs are on the surviving
            // strip already, so the window can be closed before anything is drawn again.
            self.tabs.remove(&window);
            self.tab_current.remove(&window);
            self.tab_runs.remove(&window);
            if let Some(handler) = get_active_handler() {
                send_ui(ParallelCommand::CloseWindow { window }, &handler);
            }
        }

        if let Some(buffer) = first_merged
            && let Some(handler) = get_active_handler()
        {
            send_ui(ParallelCommand::SetWindowBuffer { window: target, buffer }, &handler);
        }
        self.draw_tabs_now();
        // The canvas is not dropped here. Its windows are being closed by Neovim, and that
        // report is what takes each leaf off the tree and the canvas away with the last one
        // (`close_window`): dropping it first would leave the grids unmapped while Neovim still
        // lists their windows as tiled, and the frame check would put them back as strays.
        trace!(
            "canvas {from} closing: tabs merged onto window {target} of canvas {into}, {} kept",
            self.tabs.get(&target).map(|tabs| tabs.len()).unwrap_or_default()
        );
    }

    /// Where a tab dropped at `column` of `window`'s strip lands, once `moving` is taken out.
    fn tab_drop_index(&self, window: u64, column: u64, moving: u64) -> usize {
        let list = self.tabs.get(&window).cloned().unwrap_or_default();
        let runs: Vec<TabRun> = self.tab_runs.get(&window).cloned().unwrap_or_default();
        drop_index(&list, &runs, column, moving)
    }

    /// The run covering `column` of `window`'s strip, as it was last drawn.
    fn tab_run_at(&self, window: u64, column: u64) -> Option<TabRun> {
        self.tab_runs
            .get(&window)?
            .iter()
            .find(|run| run.start <= column && column < run.end)
            .copied()
    }

    /// Re-sends every cell of `window`'s grid, and only that one.
    ///
    /// A window that changes canvas was drawn by a renderer that holds none of its cells,
    /// and a renderer only receives the cells that changed, so the canvas that takes it
    /// would otherwise paint the few cells that happen to change there and nothing else.
    fn redraw_window(&self, window: u64) {
        if let Some(handler) = get_active_handler() {
            send_ui(ParallelCommand::RedrawWindow { window }, &handler);
        }
    }

    /// The buffer whose tab covers `column` of `window`'s strip, as it was last drawn.
    fn tab_at_column(&self, window: u64, column: u64) -> Option<u64> {
        self.tab_runs
            .get(&window)?
            .iter()
            .find(|run| run.start <= column && column < run.end)
            .map(|run| run.buffer)
    }

    /// Records that `buffer` is leaving `window`'s strip, and switches the group away from it
    /// when it was the tab on screen.
    ///
    /// `list` is the order before the removal, because that is what says where the neighbour
    /// is. Nothing puts the tab back: only a window entering the buffer again does, which is
    /// `:b other` and is exactly when it should come back.
    fn leave_tab(&mut self, window: u64, buffer: u64, list: &[u64]) {
        self.tabs.entry(window).or_default().retain(|held| *held != buffer);
        if self.tab_current.get(&window) != Some(&buffer) {
            return;
        }
        let Some(index) = list.iter().position(|held| *held == buffer) else {
            return;
        };
        let Some(next) =
            (if index > 0 { list.get(index - 1) } else { list.get(index + 1) }).copied()
        else {
            return;
        };
        // The strip shows the tab the group is switching to before the switch lands, so what
        // is left on it does not read as a stale selection for a frame.
        self.tab_current.insert(window, next);
        if let Some(handler) = get_active_handler() {
            send_ui(ParallelCommand::SetWindowBuffer { window, buffer: next }, &handler);
        }
    }

    /// Takes a buffer off a group's tab strip.
    ///
    /// A tab is the client's, so closing one is not deleting the buffer: the buffer stays
    /// open, it just leaves this group's strip. What the group shows afterwards is the tab
    /// to the left of the closed one, or the one after it when the first tab was closed —
    /// the neighbour, because the order is on screen and a most-recently-used stack would
    /// jump somewhere the user cannot see.
    ///
    /// The last tab closes the group itself, because a window with no tabs has nothing to
    /// show; see [`Editor::close_group`].
    fn close_tab(&mut self, window: u64, buffer: u64) {
        let Some(list) = self.tabs.get(&window).cloned() else {
            return;
        };
        if !list.contains(&buffer) {
            return;
        }
        if list.len() <= 1 {
            self.close_group(window);
            return;
        }
        self.leave_tab(window, buffer, &list);
        self.draw_tabs_now();
    }

    /// Closes what the group is alone in, when its last tab is closed.
    ///
    /// A group that shares its canvas with another pane loses the pane: the canvas keeps its
    /// OS window, the tree drops the window, and the server closes it. A group alone on its
    /// canvas loses the OS window instead, which is the same thing the window's own close
    /// button does — its windows merge back into another canvas, or the session ends when it
    /// was the last one. Closing the *window* there would be the server's `:close` on the
    /// last window of a tabpage, which it refuses.
    fn close_group(&mut self, window: u64) {
        let canvas = self.canvas_id_of_window(window);
        let shares_canvas =
            self.canvases.get(&canvas).is_some_and(|canvas| canvas.layout.leaves().len() > 1);
        trace!("last tab of window {window} closing its group, canvas {canvas}");
        if shares_canvas {
            if let Some(handler) = get_active_handler() {
                send_ui(ParallelCommand::CloseWindow { window }, &handler);
            }
        } else {
            self.send_canvas_command(canvas, WindowCommand::CloseGroup);
        }
    }

    /// Draws the strips and sends what was drawn, for a change no server event caused.
    ///
    /// The batch is finished on `Flush`, and a click on a tab the group is not showing asks
    /// the server nothing: waiting for a flush there would leave the strip as it was until
    /// something else happened to redraw. Splitting a batch this way is safe — the commands
    /// are applied in the order they were queued.
    fn draw_tabs_now(&mut self) {
        self.draw_tabs();
        if let Some(batch) = self.draw_command_batcher.finish_batch() {
            self.send_draw_batch(batch);
        }
    }

    /// Draws a tab strip over every window, filling the row the tree kept for it.
    fn draw_tabs(&mut self) {
        if !self.ext_windows || self.canvases.values().all(|canvas| canvas.size.width == 0) {
            return;
        }
        if self.tabs.is_empty() {
            // No window has entered a buffer yet, so no group has a tab to draw.
            return;
        }

        let fill = self.tab_fill_style;
        let mut drawn = HashSet::new();
        let canvases: Vec<u64> = self.canvases.keys().copied().collect();
        for id in canvases {
            self.draw_canvas_tabs(id, fill, &mut drawn);
        }

        let stale: Vec<u64> = self.tab_strips.difference(&drawn).copied().collect();
        for window in stale {
            self.close_chrome_strip(tabline_grid(window));
            self.tab_runs.remove(&window);
        }
        self.tab_strips = drawn;
    }

    /// Draws the tab strips of canvas `id`, adding their windows to `drawn`.
    fn draw_canvas_tabs(&mut self, id: u64, fill: u64, drawn: &mut HashSet<u64>) {
        let area_of_canvas = self.layout_canvas(id);
        // Where each strip goes, taken before anything is drawn: the layout and the drawing
        // state are both on the editor.
        let strips: Vec<(u64, GridRect<u64>)> = {
            let Some(canvas) = self.canvases.get(&id) else {
                return;
            };
            let rects = canvas.layout.rects(area_of_canvas);
            canvas
                .layout
                .leaves()
                .into_iter()
                .filter_map(|leaf| {
                    let area = rects.get(&leaf.grid).copied()?;
                    let text = canvas.layout.text_rect(area);
                    // No row was kept: the window is too short to have a tab strip.
                    let height = text.min.y.saturating_sub(area.min.y);
                    let width = text.max.x - text.min.x;
                    if height == 0 || width == 0 {
                        return None;
                    }
                    let rect = GridRect::from_origin_and_size(
                        (text.min.x, area.min.y).into(),
                        (width, height).into(),
                    );
                    Some((leaf.window, rect))
                })
                .collect()
        };

        for (window, rect) in strips {
            let grid = tabline_grid(window);
            let Some(buffers) = self.tabs.get(&window) else {
                continue;
            };
            drawn.insert(window);

            let width = rect.max.x - rect.min.x;
            let height = rect.max.y - rect.min.y;
            let selected = self.tab_selected_style;
            let unselected = self.tab_style;
            let current = self.tab_current.get(&window).copied();
            let mut cells: Vec<GridLineCell> = Vec::new();
            let mut runs: Vec<TabRun> = Vec::new();
            for buffer in buffers {
                let label = self.tab_labels.get(buffer);
                let style = if current == Some(*buffer) { selected } else { unselected };
                let start = cells.len() as u64;
                cells.extend(tab_text(label).chars().map(|character| GridLineCell {
                    text: character.to_string(),
                    highlight_id: Some(style),
                    repeat: None,
                }));
                let end = cells.len() as u64;
                let close = Some((start + tab_close_start(label), end));
                runs.push(TabRun { buffer: *buffer, start, end, close });
            }
            if cells.len() as u64 >= width {
                cells.truncate(width as usize);
            } else {
                // Paint the rest of the strip, so it reads as a bar rather than a few tabs
                // floating over the buffer background.
                cells.push(GridLineCell {
                    text: " ".to_string(),
                    highlight_id: Some(fill),
                    repeat: Some(width - cells.len() as u64),
                });
            }
            // A tab the strip had no room for cannot be clicked, and a glyph whose cell was
            // cut off has nothing to click either.
            runs.retain(|run| run.start < width);
            for run in &mut runs {
                run.end = run.end.min(width);
                run.close = run
                    .close
                    .filter(|(start, _)| *start < width)
                    .map(|(start, end)| (start, end.min(width)));
            }
            self.tab_runs.insert(window, runs);

            self.set_chrome_position(id, grid, rect);
            if let Some(strip) = self.windows.get_mut(&grid) {
                for row in 0..height {
                    strip.draw_grid_line(
                        &mut self.draw_command_batcher,
                        row,
                        0,
                        cells.clone(),
                        &self.defined_styles,
                    );
                }
            }
        }
    }

    /// Draws the statusline strip under every window, in the row the tree kept for it.
    ///
    /// Neovim sends no statusline rows under a client-owned layout, so it sends the strip
    /// itself: the runs, with the attribute each is drawn in. Where the strip goes is the
    /// layout's, which is why the same runs are drawn again whenever the tree moves.
    fn draw_statuslines(&mut self) {
        if !self.ext_windows || self.canvases.values().all(|canvas| canvas.size.width == 0) {
            return;
        }

        let mut drawn = HashSet::new();
        let canvases: Vec<u64> = self.canvases.keys().copied().collect();
        for id in canvases {
            let strips = self.statusline_strips_of(id);
            for (window, rect, width, height) in strips {
                self.draw_statusline_on(id, window, rect, width, height);
                drawn.insert(window);
            }
        }

        let stale: Vec<u64> = self.statusline_strips.difference(&drawn).copied().collect();
        for window in stale {
            self.close_chrome_strip(statusline_grid(window));
        }
        self.statusline_strips = drawn;
        self.statuslines
            .retain(|window, _| self.canvases.values().any(|canvas| canvas.layout.holds(*window)));
        self.draw_separators();
    }

    /// Draws the statusline strip of one window, wherever the layout has put it.
    ///
    /// What a statusline event does: Neovim sends one whenever it would have drawn the
    /// strip, and the other windows' strips did not change.
    fn draw_window_statusline(&mut self, window: u64) {
        if !self.ext_windows {
            return;
        }
        let canvas = self
            .canvases
            .iter()
            .find_map(|(id, canvas)| canvas.layout.holds(window).then_some(*id));
        let Some(id) = canvas else {
            // A window the client has no pane for: a float, or one that is already closed.
            return;
        };
        let strip = self.statusline_strips_of(id).into_iter().find(|(strip, ..)| *strip == window);
        let Some((window, rect, width, height)) = strip else {
            return;
        };
        self.statusline_strips.insert(window);
        self.draw_statusline_on(id, window, rect, width, height);
    }

    /// The statusline strips of canvas `id`: the window, its rectangle, and its size.
    fn statusline_strips_of(&self, id: u64) -> Vec<(u64, GridRect<u64>, u64, u64)> {
        let area = self.layout_canvas(id);
        let Some(canvas) = self.canvases.get(&id) else {
            return Vec::new();
        };
        let rects = canvas.layout.rects(area);
        canvas
            .layout
            .leaves()
            .into_iter()
            .filter_map(|leaf| {
                let area = rects.get(&leaf.grid).copied()?;
                let text = canvas.layout.text_rect(area);
                // No row was kept: the window is too short to have a statusline.
                if text.max.y >= area.max.y {
                    return None;
                }
                let width = text.max.x - text.min.x;
                let height = area.max.y - text.max.y;
                if width == 0 {
                    return None;
                }
                let rect = GridRect::from_origin_and_size(
                    (text.min.x, text.max.y).into(),
                    (width, height).into(),
                );
                Some((leaf.window, rect, width, height))
            })
            .collect()
    }

    /// Draws the strip of `window` at `rect` on canvas `id`.
    fn draw_statusline_on(
        &mut self,
        id: u64,
        window: u64,
        rect: GridRect<u64>,
        width: u64,
        height: u64,
    ) {
        let grid = statusline_grid(window);
        self.set_chrome_position(id, grid, rect);
        let runs = self.statuslines.get(&window).cloned().unwrap_or_default();
        let mut cells =
            styled_text_cells(runs.iter().map(|run| (run.attribute, run.text.as_str())));
        cells.truncate(width as usize);
        let column = cells.len() as u64;
        if column < width {
            // Paint the rest of the band, so the strip reads as a bar and not as a few
            // characters floating over the buffer background. The band is the attribute the
            // last run is drawn in, which is the strip's own: every item of a 'statusline'
            // that names no group is built with it.
            let band = runs.last().map_or(0, |run| run.attribute);
            cells.push(GridLineCell {
                text: " ".to_string(),
                highlight_id: Some(band),
                repeat: Some(width - column),
            });
        }
        if let Some(strip) = self.windows.get_mut(&grid) {
            for row in 0..height {
                strip.draw_grid_line(
                    &mut self.draw_command_batcher,
                    row,
                    0,
                    cells.clone(),
                    &self.defined_styles,
                );
            }
        }
    }

    /// Draws the footer row: the command line on the left, `'showcmd'` on the right.
    ///
    /// Neovim sends both and draws neither: `'cmdheight'` is 0 while `ext_cmdline` is on.
    /// When there is nothing to show, the strip is cleared and then closed — the row
    /// belongs to no window, so nothing else would repaint it.
    fn draw_footer(&mut self) {
        if !self.ext_windows {
            return;
        }
        // The command line is the session's, but only one canvas is being typed in: a
        // second window showing the same line reads as a line of its own, which is how a
        // `:` ends up in the window the user is not in. It is the canvas of the window with
        // the focus, so a window that loses the focus drops its footer and gets it back
        // when it is typed in again.
        let active = if self.canvases.contains_key(&self.focused_canvas) {
            self.focused_canvas
        } else {
            DEFAULT_CANVAS
        };
        let canvases: Vec<u64> = self.canvases.keys().copied().collect();
        for id in canvases {
            self.draw_canvas_footer(id, id == active);
        }
    }

    /// Draws the footer row of canvas `id`, which shows the command line only when
    /// `active`: on any other canvas the row is cleared, and then closed.
    fn draw_canvas_footer(&mut self, id: u64, active: bool) {
        let canvas = self.layout_canvas(id);
        if canvas.width == 0 || canvas.height == 0 {
            return;
        }
        let grid = cmdline_grid(id);

        let width = canvas.width;
        let row = if active {
            self.cmdline.as_ref().map(|cmdline| cmdline.row(width as usize))
        } else {
            None
        };
        // `'showcmd'` sits at the right end of the row, and only ever alongside no command
        // line: Neovim shows it in normal mode, where the line is not open.
        let showcmd = match (active, self.cmdline.is_some(), self.showcmd.clone()) {
            (true, false, Some(content)) => Some(content),
            _ => None,
        };
        if row.is_none() && showcmd.is_none() {
            // Nothing to show. If something was showing, the strip goes the way every other
            // strip goes: `close_chrome_strip` paints its cells blank into the batch that is
            // open and `flush_draw_batch` closes it in the next one, because a close in the
            // same batch as the clear leaves the cleared pixels behind. Finishing the batch
            // here is what closing on a later flush used to be for.
            if self.cmdline_drawn.remove(&id) {
                self.close_chrome_strip(grid);
                self.flush_draw_batch();
            }
            return;
        }

        let mut cells: Vec<GridLineCell> = row
            .iter()
            .flat_map(|row| &row.cells)
            .map(|(attribute, character)| GridLineCell {
                text: character.to_string(),
                // `None` would inherit the previous cell's style, which would run the
                // cursor's reversed style along the rest of the line: 0 is "default".
                highlight_id: Some(attribute.unwrap_or(0)),
                repeat: None,
            })
            .collect();
        // Padded one cell at a time: the cursor may sit on the cell after the text, and a
        // repeated cell carries one style for all its copies, so marking it as the cursor
        // would reverse the rest of the row.
        cells.resize_with(width as usize, || GridLineCell {
            text: " ".to_string(),
            highlight_id: Some(0),
            repeat: None,
        });
        cells.truncate(width as usize);

        if let Some(caret) =
            row.as_ref().map(|row| row.caret).filter(|caret| (*caret as u64) < width)
        {
            let attribute = row.as_ref().and_then(|row| row.cells.get(caret)).and_then(|(a, _)| *a);
            let style = self.caret_style_id(attribute);
            cells[caret].highlight_id = Some(style);
        }

        if let Some(showcmd) = &showcmd {
            let run = styled_cells(showcmd);
            let start = (width as usize).saturating_sub(run.len());
            for (index, cell) in run.into_iter().enumerate() {
                if let Some(slot) = cells.get_mut(start + index) {
                    *slot = cell;
                }
            }
        }

        let rect =
            GridRect::from_origin_and_size((0, canvas.height).into(), (width, CMDLINE_ROWS).into());
        self.set_chrome_position(id, grid, rect);
        if let Some(strip) = self.windows.get_mut(&grid) {
            for line in 0..CMDLINE_ROWS {
                strip.draw_grid_line(
                    &mut self.draw_command_batcher,
                    line,
                    0,
                    cells.clone(),
                    &self.defined_styles,
                );
            }
        }

        trace!(
            "footer canvas {id} rect {rect:?} cells {} drawn {}",
            cells.len(),
            row.is_some() || showcmd.is_some()
        );
        if row.is_some() || showcmd.is_some() {
            self.cmdline_drawn.insert(id);
        }
    }

    /// Makes `canvas` the one whose chrome the client draws: the command line, the message
    /// band, and the title that names what it holds.
    ///
    /// Only the drawing follows. Which Neovim window is current stays Neovim's to say, and
    /// which OS window has the keyboard stays the compositor's.
    fn take_focus(&mut self, canvas: u64) {
        if self.focused_canvas == canvas {
            return;
        }
        self.focused_canvas = canvas;
        self.draw_footer();
        // A message is read where it was provoked, so the band follows the focus the same
        // way the line does.
        self.draw_messages();
    }

    /// Follows the window Neovim moved its cursor into, when it is on another canvas.
    ///
    /// `CTRL-W w` cycles every window of the tabpage, and a quickfix or LSP jump lands
    /// wherever the file opens: either can leave the current window in an OS window the user
    /// is not typing in. The cursor was the only thing that followed — the command line and
    /// the band stayed behind, so a `:` opened in one window and the text went to another.
    /// The chrome follows the cursor now, and the OS window is asked to come forward, which
    /// on Wayland is only ever a request (see `WindowCommand::FocusWindow`).
    fn follow_current_window(&mut self) {
        let Some(grid) = self.current_grid else {
            return;
        };
        let canvas = self.canvas_id_of(grid);
        if canvas == self.focused_canvas || !self.canvases.contains_key(&canvas) {
            return;
        }
        trace!("window {grid} took the cursor on canvas {canvas}: following it");
        self.take_focus(canvas);
        self.send_canvas_command(canvas, WindowCommand::FocusWindow);
    }

    /// Tells each OS window what to call itself.
    ///
    /// The title Neovim writes names the buffer of the window the cursor is in, and every OS
    /// window used to wear it: two windows read as the same buffer, and the one being edited
    /// was not the one named. A canvas that does not hold that window names the buffer its own
    /// tab strip is on instead, which is what a window title is for.
    ///
    /// A float that has the focus is not an exception: Neovim's title then names the float's
    /// own buffer — `minifiles://7//tmp/tree` for an opened explorer — which is a name nothing
    /// on screen shows and the user cannot act on. The canvas is still the one being edited, so
    /// it keeps naming the buffer its tab strip draws.
    fn update_titles(&mut self) {
        let current = self.canvas_id_of(self.current_grid.unwrap_or_default());
        let current_is_float = self.focused_float.is_some();
        let canvases: Vec<u64> = self.canvases.keys().copied().collect();
        for id in canvases {
            let title = if id == current && !current_is_float {
                self.window_title.clone()
            } else {
                self.canvas_title(id).unwrap_or_else(|| self.window_title.clone())
            };
            if self.canvas_titles.get(&id) == Some(&title) {
                continue;
            }
            self.canvas_titles.insert(id, title.clone());
            self.send_canvas_command(id, WindowCommand::TitleChanged(title));
        }
    }

    /// What canvas `id` should be called: the buffer its own current tab is on.
    ///
    /// A canvas with nothing on it yet has no name to give, and falls back to the session's.
    fn canvas_title(&self, id: u64) -> Option<String> {
        let window = self.canvases.get(&id)?.layout.focus_target()?;
        let buffer = self.tab_current.get(&window)?;
        self.tab_labels.get(buffer).map(group_title)
    }

    /// Takes the message band away, because the user has moved on.
    ///
    /// Neovim only sends `msg_clear` when the whole screen is cleared, so the lifetime of a
    /// message is the client's to decide. A message stays until the next input, which is
    /// what a terminal does with its message row.
    fn dismiss_messages(&mut self) {
        if !self.ext_windows || self.messages.is_empty() {
            return;
        }
        trace!("dismissing the message band");
        self.messages.clear();
        self.draw_messages();
    }

    /// Draws the messages Neovim sent, as a band over the bottom of the layout.
    ///
    /// With `ext_messages` there is no message area to draw into: the lines arrive as
    /// events and the client places them. They cover the bottom rows of the canvas, the
    /// way a message area would, and stop above the footer row so the command line stays
    /// readable. The rows below the band are windows, which repaint themselves, so a
    /// band that shrinks leaves nothing behind.
    fn draw_messages(&mut self) {
        if !self.ext_windows {
            return;
        }
        // The messages are the session's, but only one canvas is being typed in. A message
        // shown in every OS window reads as several messages — `E37: No write since last
        // change` in a window nobody asked in — so it goes to the canvas of the window with
        // the focus, and the others clear theirs, the way the command line does.
        let active = if self.canvases.contains_key(&self.focused_canvas) {
            self.focused_canvas
        } else {
            DEFAULT_CANVAS
        };
        let canvases: Vec<u64> = self.canvases.keys().copied().collect();
        for id in canvases {
            self.draw_canvas_messages(id, id == active);
        }
    }

    /// Draws the message band of canvas `id`, which shows the messages only when `active`.
    fn draw_canvas_messages(&mut self, id: u64, active: bool) {
        let canvas = self.layout_canvas(id);
        if canvas.width == 0 || canvas.height == 0 {
            return;
        }
        let grid = message_grid(id);

        if self.messages.is_empty() || !active {
            self.close_chrome_strip(grid);
            return;
        }

        let width = canvas.width;
        // The last row of the layout is the statusline of the bottom window, and the row
        // after it the footer: a message band sits above both, so what the client draws
        // as chrome stays where it is. Neovim's own message area would overwrite them.
        let bottom = canvas.height.saturating_sub(1).max(1);
        // `:messages` is read, not glanced at, so the pager takes every row it can and the
        // tail of the history fills them from the bottom up, where the newest lines are.
        let rows = if self.messages.paging() { bottom } else { MESSAGE_ROWS.min(bottom) } as usize;
        let lines: Vec<StyledContent> = self.messages.visible(rows).into_iter().cloned().collect();

        let height = (lines.len() as u64).min(bottom);
        let rect =
            GridRect::from_origin_and_size((0, bottom - height).into(), (width, height).into());
        trace!("messages canvas {id} rect {rect:?} lines {}", lines.len());
        self.set_chrome_position(id, grid, rect);

        let band = self.message_style_id(0);
        for (row, line) in lines.iter().enumerate() {
            let mut cells = styled_text_cells(
                line.iter()
                    .map(|(attribute, text)| (self.message_style_id(*attribute), text.as_str())),
            );
            cells.truncate(width as usize);
            // Every cell carries a style: `None` would inherit the previous one.
            cells.resize_with(width as usize, || GridLineCell {
                text: " ".to_string(),
                highlight_id: Some(band),
                repeat: None,
            });
            if let Some(strip) = self.windows.get_mut(&grid) {
                strip.draw_grid_line(
                    &mut self.draw_command_batcher,
                    row as u64,
                    0,
                    cells,
                    &self.defined_styles,
                );
            }
        }
    }

    /// Style id for a message cell drawn with Neovim's `attribute`.
    ///
    /// Message attributes usually set only a foreground (`ErrorMsg`, `WarningMsg`), and a
    /// cell whose attribute has no background is drawn transparent — over a client-owned
    /// layout that means the buffer shows through the message. The default background is
    /// filled in so the band reads as a band.
    fn message_style_id(&mut self, attribute: u64) -> u64 {
        if let Some(id) = self.message_styles.get(&attribute) {
            return *id;
        }
        let mut style = match self.defined_styles.get(&attribute) {
            Some(style) => (**style).clone(),
            None => Style::new(self.default_colors.clone()),
        };
        if style.colors.background.is_none() {
            style.colors.background = self.default_colors.background;
        }
        if style.colors.foreground.is_none() {
            style.colors.foreground = self.default_colors.foreground;
        }
        let id = CHROME_STYLE_BASE + self.next_chrome_style;
        self.next_chrome_style += 1;
        self.defined_styles.insert(id, Arc::new(style));
        self.message_styles.insert(attribute, id);
        id
    }

    /// Style id for the cell under the command line's cursor: the attribute it sits on,
    /// reversed, so the caret reads as a block the way a terminal cursor would.
    fn caret_style_id(&mut self, attribute: Option<u64>) -> u64 {
        if let Some(id) = self.caret_styles.get(&attribute) {
            return *id;
        }
        let mut style = match attribute.and_then(|attribute| self.defined_styles.get(&attribute)) {
            Some(style) => (**style).clone(),
            None => style_from(StatuslineStyle::default()),
        };
        style.reverse = true;
        let id = CHROME_STYLE_BASE + self.next_chrome_style;
        self.next_chrome_style += 1;
        self.defined_styles.insert(id, Arc::new(style));
        self.caret_styles.insert(attribute, id);
        id
    }

    /// Moves the boundary a separator draws, as a mouse drag on it asks.
    ///
    /// The separator belongs to no Neovim window: what a drag changes is the client's own
    /// proportions, which are then handed to Neovim as window sizes. Without that, Neovim
    /// would keep the widths its frame tree had and the next redraw would put the boundary
    /// back where it was.
    fn handle_gutter_drag(&mut self, drag: GutterDrag) {
        match drag {
            GutterDrag::Press { cell } => {
                let cell = (cell.x, cell.y);
                let canvas = self.canvas_id_of(self.current_grid.unwrap_or_default());
                let area = self.layout_canvas(canvas);
                self.gutter_drag = self
                    .canvases
                    .get(&canvas)
                    .map(|state| state.layout.gutters(area))
                    .unwrap_or_default()
                    .into_iter()
                    .find(|gutter| {
                        gutter.rect.min.x <= cell.0
                            && cell.0 < gutter.rect.max.x
                            && gutter.rect.min.y <= cell.1
                            && cell.1 < gutter.rect.max.y
                    })
                    .map(|gutter| GutterDragState {
                        path: gutter.path,
                        index: gutter.index,
                        axis: gutter.axis,
                        start_size: gutter.size,
                    });
                trace!("gutter press at {cell:?}: {:?}", self.gutter_drag);
            }
            GutterDrag::Move { columns, rows } => {
                let Some(drag) = self.gutter_drag.clone() else {
                    return;
                };
                let travel = match drag.axis {
                    Axis::Columns => columns,
                    Axis::Rows => rows,
                };
                let start = i64::try_from(drag.start_size).unwrap_or(i64::MAX);
                let requested = (start + travel).max(1) as u64;
                let floor = match drag.axis {
                    Axis::Columns => MIN_DRAG_COLUMNS,
                    Axis::Rows => MIN_DRAG_ROWS,
                };
                let canvas = self.canvas_id_of(self.current_grid.unwrap_or_default());
                if self
                    .canvas_mut(canvas)
                    .layout
                    .resize_child(&drag.path, drag.index, requested, floor)
                {
                    self.apply_layout();
                }
            }
            GutterDrag::Release => {
                self.gutter_drag = None;
            }
        }
    }

    /// Carries the tab a drag picked, drawn under the pointer.
    ///
    /// The strip and its tabs are the client's, so the feedback that one of them is being
    /// carried is too: the pill is the tab's own title, drawn over whatever the pointer is
    /// over, on the canvas the strip is on. A pointer that leaves that canvas pins the pill
    /// to the edge it left by — the drop, not the pointer, is what decides where the tab
    /// goes, so the pill is never the thing being aimed at.
    fn handle_tab_drag(&mut self, drag: TabDrag) {
        match drag {
            TabDrag::Press { window, column, at } => {
                self.end_tab_pill();
                let canvas = self.canvas_id_of_window(window);
                // The press names a column of the strip: which tab that is was settled when
                // the strip was drawn, and it is the tab that was picked, not the one the
                // pointer ends up over.
                let picked = self
                    .tab_runs
                    .get(&window)
                    .and_then(|runs| {
                        runs.iter()
                            .find(|run| run.start <= column && column < run.end)
                            .map(|run| (run.start, run.buffer))
                    })
                    .map(|(start, buffer)| (start, buffer, tab_text(self.tab_labels.get(&buffer))));
                let Some((start, buffer, title)) = picked else {
                    return;
                };

                let last_of_group = self.tabs.get(&window).is_none_or(|list| list.len() <= 1);
                let alone_on_canvas = self
                    .canvases
                    .get(&canvas)
                    .is_some_and(|state| state.layout.leaves().len() <= 1);
                let may_tear_off = !(last_of_group && alone_on_canvas);

                let style = self.tab_selected_style;
                let mut cells: Vec<GridLineCell> = vec![TabPill::cell(" ", style)];
                cells.extend(
                    title.chars().map(|character| TabPill::cell(character.to_string(), style)),
                );
                cells.push(TabPill::cell(" ", style));

                let area = self.layout_canvas(canvas);
                let width = (cells.len() as u64).min(area.width).max(1);
                cells.truncate(width as usize);
                trace!("tab pill for window {window} at {at:?}: {} cells", width);

                self.tab_pill = Some(TabPill {
                    canvas,
                    // The padding cell is where the pointer holds it, so it does not jump
                    // when the drag starts.
                    grab: (column.saturating_sub(start) + 1).min(width - 1),
                    at: (at.x as f64, at.y as f64),
                    width,
                    title,
                    buffer,
                    offered: false,
                    may_tear_off,
                });
                let Some(rect) = self.tab_pill_rect() else {
                    self.tab_pill = None;
                    return;
                };
                self.set_chrome_position(canvas, DRAG_PILL_GRID_ID, rect);
                if let Some(strip) = self.windows.get_mut(&DRAG_PILL_GRID_ID) {
                    strip.draw_grid_line(
                        &mut self.draw_command_batcher,
                        0,
                        0,
                        cells,
                        &self.defined_styles,
                    );
                }
                // Nothing else is drawing while the button is held, so the batch has to be
                // sent here: waiting for a redraw Neovim would send means the pill never
                // leaves this process.
                self.flush_draw_batch();
            }
            TabDrag::Move { at } => {
                let Some(canvas) = self.tab_pill.as_ref().map(|pill| pill.canvas) else {
                    return;
                };
                if let Some(pill) = self.tab_pill.as_mut() {
                    pill.at = (at.x as f64, at.y as f64);
                }
                let Some(rect) = self.tab_pill_rect() else {
                    return;
                };
                // The pill is drawn on this canvas and cannot leave it, so a pointer that
                // does is handed to the compositor, which draws the tab wherever it goes.
                if let Some(title) = self.take_tab_offer(canvas) {
                    self.offer_tab_drag(canvas, title);
                }
                self.set_chrome_position(canvas, DRAG_PILL_GRID_ID, rect);
                self.flush_draw_batch();
            }
            TabDrag::End => self.end_tab_pill(),
        }
    }

    /// The title of the pill the compositor has yet to be asked to carry, when the pointer
    /// carrying it left the canvas the pill is drawn on.
    fn take_tab_offer(&mut self, canvas: u64) -> Option<String> {
        if !self.tab_pill_left_canvas(canvas) {
            return None;
        }
        let pill = self.tab_pill.as_mut()?;
        if pill.offered {
            return None;
        }
        pill.offered = true;
        Some(pill.title.clone())
    }

    /// Whether the pointer carrying the pill is outside the canvas the pill is drawn on.
    fn tab_pill_left_canvas(&self, canvas: u64) -> bool {
        let Some(pill) = self.tab_pill.as_ref() else {
            return false;
        };
        let area = self.layout_canvas(canvas);
        pill.at.0 < 0.
            || pill.at.1 < 0.
            || pill.at.0 >= area.width as f64
            || pill.at.1 >= area.height as f64
    }

    /// Has the window layer carry the tab the pill holds, from here on.
    ///
    /// The pill is a grid on the canvas the strip is on, so past its edge there is nothing to
    /// draw it on. The image the compositor carries is drawn there instead: the tab's own
    /// title, in the colours the strip draws the selected tab in.
    fn offer_tab_drag(&self, canvas: u64, title: String) {
        let Some(pill) = self.tab_pill.as_ref() else {
            return;
        };
        let (foreground, background) = self.attr_colors(self.tab_selected_style);
        let payload = EventPayload::for_canvas(
            UserEvent::StartTabDrag {
                title,
                foreground,
                background,
                buffer: pill.buffer,
                may_tear_off: pill.may_tear_off,
            },
            canvas,
        );
        let _ = self.event_loop_proxy.send_event(payload);
    }

    /// Where the pill is drawn: under the pointer, held by the cell it was picked at.
    ///
    /// Clamped to the canvas, which is what pins it to the edge when the pointer leaves.
    fn tab_pill_rect(&self) -> Option<GridRect<u64>> {
        let pill = self.tab_pill.as_ref()?;
        let area = self.layout_canvas(pill.canvas);
        if area.width == 0 || area.height == 0 {
            return None;
        }
        let width = pill.width.min(area.width).max(1);
        let x = (pill.at.0 - pill.grab as f64).round().clamp(0.0, (area.width - width) as f64);
        let y = (pill.at.1 - 0.5).round().clamp(0.0, area.height.saturating_sub(1) as f64);
        Some(GridRect::from_origin_and_size(((x as u64), (y as u64)).into(), (width, 1).into()))
    }

    /// Takes the pill away, if one is being carried.
    ///
    /// The cells are painted blank and the window is closed one batch later, like every
    /// other strip this client retires: closing alone leaves the pixels, because nothing
    /// below the strip repaints them.
    fn end_tab_pill(&mut self) {
        // The outline of the pane the tab would land in was about this drag: the tab has
        // been let go of, or the drag was lost, and either way there is nothing it points at.
        self.hide_tab_drop();
        if self.tab_pill.take().is_none() {
            return;
        }
        self.close_chrome_strip(DRAG_PILL_GRID_ID);
        // The pill was retired outside a redraw, so this batch is the one that clears it.
        self.flush_draw_batch();
    }

    /// Fills the cells kept between side-by-side panes with the vertical separator.
    fn draw_separators(&mut self) {
        let canvases: Vec<u64> = self.canvases.keys().copied().collect();
        for id in canvases {
            self.draw_canvas_separators(id);
        }
        // A window that is gone from every canvas takes its appearance with it: the next one
        // to use that handle is told about itself before it is drawn.
        self.separators
            .retain(|window, _| self.canvases.values().any(|canvas| canvas.layout.holds(*window)));
    }

    /// Draws the separators between the panes of canvas `id`.
    fn draw_canvas_separators(&mut self, id: u64) {
        let area = self.layout_canvas(id);
        let separators: Vec<(GridRect<u64>, Separator)> = {
            let Some(canvas) = self.canvases.get(&id) else {
                return;
            };
            let gutters = canvas.layout.gutters(area);
            gutters
                .into_iter()
                .filter(|gutter| gutter.axis == Axis::Columns)
                .map(|gutter| (gutter.rect, self.separator_for(gutter.owner)))
                .collect()
        };

        for (index, (rect, separator)) in separators.iter().enumerate() {
            let grid = separator_grid(id, index);
            self.set_chrome_position(id, grid, *rect);
            let height = rect.max.y - rect.min.y;
            let width = rect.max.x - rect.min.x;
            // A separator is a column, not a line: one cell per row.
            let cell = GridLineCell {
                text: separator.fill.clone(),
                highlight_id: Some(separator.attribute),
                repeat: Some(width),
            };
            if let Some(strip) = self.windows.get_mut(&grid) {
                for row in 0..height {
                    strip.draw_grid_line(
                        &mut self.draw_command_batcher,
                        row,
                        0,
                        vec![cell.clone()],
                        &self.defined_styles,
                    );
                }
            }
        }

        // Separators that are no longer between anything are closed.
        let drawn_before = self.separator_strips.get(&id).copied().unwrap_or_default();
        for index in separators.len()..drawn_before {
            self.close_chrome_strip(separator_grid(id, index));
        }
        self.separator_strips.insert(id, separators.len());
    }

    /// What the separator column beside `window` is drawn with.
    ///
    /// A window Neovim has said nothing about yet — it is told at the first redraw of the
    /// window, which can come after the client has placed it — falls back to any appearance
    /// that has arrived: every window of a session shares them unless the user set
    /// `'fillchars'` or `'winhighlight'` per window.
    fn separator_for(&self, window: Option<u64>) -> Separator {
        window
            .and_then(|window| self.separators.get(&window).cloned())
            .or_else(|| self.separators.values().next().cloned())
            .unwrap_or_default()
    }

    /// The colours attribute `id` is drawn in, over the session's defaults.
    ///
    /// A cell is drawn from an id; an image the compositor carries has to be told the
    /// colours, so they are resolved here, reverse video included.
    fn attr_colors(&self, id: u64) -> (Option<Color4f>, Option<Color4f>) {
        let Some(style) = self.defined_styles.get(&id) else {
            return (self.default_colors.foreground, self.default_colors.background);
        };
        let foreground = style.colors.foreground.or(self.default_colors.foreground);
        let background = style.colors.background.or(self.default_colors.background);
        if style.reverse { (background, foreground) } else { (foreground, background) }
    }

    /// Places a strip this client draws: it owns the grid, so it sets the size too.
    fn set_chrome_position(&mut self, canvas: u64, grid: u64, rect: GridRect<u64>) {
        // A strip is no grid of Neovim's, so nothing else would say which canvas its
        // batch belongs to: the routing needs it as much as a window does.
        self.canvas_of_grid.insert(grid, canvas);
        // A close queued for this grid belongs to the pixels of its last life, which this
        // draw covers: left pending it would close the strip that just came back, and the
        // window would show nothing where the strip is drawn.
        self.chrome_closing.retain(|(retired, _)| *retired != grid);
        let previous = self.chrome_canvas.insert(grid, canvas);
        match previous {
            Some(previous) if previous != canvas => {
                // It was drawn on another canvas and the pixels stayed there: clear them,
                // and start again on this canvas instead of re-positioning the old strip.
                self.send_canvas_batch(
                    previous,
                    vec![DrawCommand::Window { grid_id: grid, command: WindowDrawCommand::Close }],
                );
                self.windows.remove(&grid);
            }
            _ => {}
        }
        let size = rect.size();
        let size = (size.width, size.height);
        let position = (rect.min.x as f64, rect.min.y as f64);
        if let Some(strip) = self.windows.get_mut(&grid) {
            strip.position(&mut self.draw_command_batcher, None, size, position, false);
        } else {
            let strip = Window::new(
                grid,
                WindowType::Chrome,
                None,
                position,
                size,
                &mut self.draw_command_batcher,
            );
            self.windows.insert(grid, strip);
        }
    }

    /// Takes a strip this client drew off the screen and out of the batch routing.
    ///
    /// The cells are painted blank here and the strip itself is closed one batch later:
    /// closing alone leaves the pixels, because nothing below the strip repaints them —
    /// Neovim never drew there. Clearing and closing cannot travel in the same batch,
    /// for the reason the footer's clear and close do not.
    fn close_chrome_strip(&mut self, grid: u64) {
        let Some(mut strip) = self.windows.remove(&grid) else {
            self.canvas_of_grid.remove(&grid);
            self.chrome_canvas.remove(&grid);
            return;
        };
        let width = strip.get_width();
        let height = strip.get_height();
        if width > 0 && height > 0 {
            let blank =
                GridLineCell { text: " ".to_string(), highlight_id: Some(0), repeat: Some(width) };
            for row in 0..height {
                strip.draw_grid_line(
                    &mut self.draw_command_batcher,
                    row,
                    0,
                    vec![blank.clone()],
                    &self.defined_styles,
                );
            }
        }
        // The pixels are cleared on the canvas the strip was drawn on, which is not
        // necessarily the one it would be routed to now.
        if let Some(canvas) = self.chrome_canvas.remove(&grid) {
            trace!("retiring chrome strip grid={grid} canvas={canvas}");
            self.chrome_closing.push((grid, canvas));
        }
        self.canvas_of_grid.remove(&grid);
    }

    /// Closes the strips whose cells were painted blank in the batch before.
    /// Sends what is queued, then closes any strip this batch retired.
    ///
    /// A strip's pixels are cleared by the batch that draws over them and its window is
    /// closed one batch later, so something that retires a strip outside a redraw has to
    /// finish a batch of its own or the clear never leaves.
    fn flush_draw_batch(&mut self) {
        if let Some(batch) = self.draw_command_batcher.finish_batch() {
            self.send_draw_batch(batch);
            self.close_retired_strips();
        }
    }

    fn close_retired_strips(&mut self) {
        for (grid, canvas) in std::mem::take(&mut self.chrome_closing) {
            self.send_canvas_batch(
                canvas,
                vec![DrawCommand::Window { grid_id: grid, command: WindowDrawCommand::Close }],
            );
        }
        // The batch that closed these windows has been sent, so the mapping those closes were
        // routed by can go. A grid Neovim has already handed to another window keeps that
        // window's mapping: it is a live window again, not a life that ended.
        for (grid, canvas) in std::mem::take(&mut self.windows_closing) {
            if self.canvas_of_grid.get(&grid) == Some(&canvas) && !self.windows.contains_key(&grid)
            {
                self.canvas_of_grid.remove(&grid);
            }
        }
    }

    fn set_window_position(&mut self, grid: u64, layout: TiledWindowLayout) {
        // A drag is the pointer writing the boundary: the cells are already where the user put
        // them, so easing into place would show the pane trailing the separator by the animation
        // length on every step.
        let animate = self.gutter_drag.is_none();
        if let Some(window) = self.windows.get_mut(&grid) {
            window.position_tiled(&mut self.draw_command_batcher, layout, animate);
        } else {
            let new_window = Window::new_tiled(grid, layout, &mut self.draw_command_batcher);
            self.windows.insert(grid, new_window);
        }
    }

    fn set_window_float_position(
        &mut self,
        grid: u64,
        anchor: AnchorInfo,
        screen_col: Option<u64>,
        screen_row: Option<u64>,
    ) {
        if anchor.anchor_grid_id == grid {
            warn!("NeoVim requested a window to float relative to itself. This is not supported.");
            return;
        }

        // A float is drawn by this client over the window it hangs off, so it belongs on
        // that window's canvas: left out of the routing it fell back to the base canvas and
        // a hover in a torn-off window opened over the base one. A float the server composes
        // itself hangs off the base grid, which is the base canvas.
        let float_canvas = self.canvas_id_of(anchor.anchor_grid_id);
        self.canvas_of_grid.insert(grid, float_canvas);

        let parent_position = self.get_window_top_left(anchor.anchor_grid_id);
        let float_area = self.layout_canvas(float_canvas);
        if let Some(window) = self.windows.get_mut(&grid) {
            let width = window.get_width();
            let height = window.get_height();
            let neovim_composed = anchor.anchor_type == WindowAnchor::Absolute;
            let (left, top, sort_order) =
                if neovim_composed {
                    // NOTE: screen_col is None when the window is just resized
                    if let (Some(screen_col), Some(screen_row)) = (screen_col, screen_row) {
                        (screen_col as f64, screen_row as f64, anchor.sort_order.clone())
                    } else {
                        let (left, top) = window.get_grid_position();
                        (left, top, anchor.sort_order.clone())
                    }
                } else {
                    let (mut modified_left, mut modified_top) = anchor
                        .anchor_type
                        .modified_top_left(anchor.anchor_left, anchor.anchor_top, width, height);

                    if !anchor.editor_relative
                        && let Some((parent_left, parent_top)) = parent_position
                    {
                        modified_left += parent_left;
                        modified_top += parent_top;
                    }
                    let (left, top) = Self::clamped_to_canvas(
                        float_area,
                        (modified_left, modified_top),
                        width as f64,
                        height as f64,
                    );

                    // Only update the sort order if it's the first position request (no anchor_info), or
                    // the z_index changes
                    let sort_order = if let Some(old_anchor) = &window.anchor_info {
                        if anchor.sort_order.z_index == old_anchor.sort_order.z_index {
                            old_anchor.sort_order.clone()
                        } else {
                            anchor.sort_order.clone()
                        }
                    } else {
                        anchor.sort_order.clone()
                    };
                    (left, top, sort_order)
                };
            let mut anchor = anchor;
            anchor.sort_order = sort_order;

            window.position(
                &mut self.draw_command_batcher,
                Some(anchor),
                (width, height),
                (left, top),
                self.gutter_drag.is_none(),
            );
            window.show(&mut self.draw_command_batcher);
        } else {
            error!("Attempted to float window that does not exist.");
        }
    }

    /// Where a float hangs, given its anchor's current rectangle.
    ///
    /// `None` when there is nothing to recompute: the window is not a float, or the server
    /// composes it itself in base-grid cells, and the base grid does not move.
    fn float_top_left(&self, grid: u64) -> Option<(f64, f64)> {
        let window = self.windows.get(&grid)?;
        let anchor = window.anchor_info.clone()?;
        if anchor.anchor_type == WindowAnchor::Absolute {
            return None;
        }
        let (mut left, mut top) = anchor.anchor_type.modified_top_left(
            anchor.anchor_left,
            anchor.anchor_top,
            window.get_width(),
            window.get_height(),
        );
        // An editor-relative float's offsets are already from the canvas's top left, which is
        // where this places everything; the anchor window only says which canvas it is on.
        if !anchor.editor_relative
            && let Some((parent_left, parent_top)) = self.get_window_top_left(anchor.anchor_grid_id)
        {
            left += parent_left;
            top += parent_top;
        }
        let canvas = self.canvas_id_of(anchor.anchor_grid_id);
        Some(Self::clamped_to_canvas(
            self.layout_canvas(canvas),
            (left, top),
            window.get_width() as f64,
            window.get_height() as f64,
        ))
    }

    /// `position` pulled inside `canvas`, leaving `width` by `height` cells of the float visible.
    ///
    /// A plugin that centres itself for the whole editor asks for a place that a canvas holding
    /// a split does not have: the float is drawn over the canvas, so a place off it means a
    /// float that is not drawn at all.
    fn clamped_to_canvas(area: Size, position: (f64, f64), width: f64, height: f64) -> (f64, f64) {
        let left = position.0.min((area.width as f64 - width).max(0.0)).max(0.0);
        let top = position.1.min((area.height as f64 - height).max(0.0)).max(0.0);
        (left, top)
    }

    /// Puts every float back on its anchor, after the layout moved one.
    ///
    /// A tiled window is moved by this client, and Neovim has nothing to redraw when it is, so
    /// it never re-sends `win_float_pos`: a hover or a signature left where it opened while the
    /// window under it moved — a separator drag, `CTRL-W =`, a pane closed beside it. The anchor
    /// is stored with the float, so the place can be worked out again from the tree.
    fn reposition_floats(&mut self) {
        let floats: Vec<u64> = self
            .windows
            .iter()
            .filter(|(_, window)| window.anchor_info.is_some())
            .map(|(grid, _)| *grid)
            .collect();
        for grid in floats {
            let Some((anchor, width, height, left, top)) =
                self.windows.get(&grid).and_then(|window| {
                    let anchor = window.anchor_info.clone()?;
                    let (left, top) = self.float_top_left(grid)?;
                    Some((anchor, window.get_width(), window.get_height(), left, top))
                })
            else {
                continue;
            };
            if let Some(window) = self.windows.get_mut(&grid) {
                if window.get_grid_position() != (left, top) {
                    trace!("float {grid} follows its anchor to {left},{top}");
                }
                window.position(
                    &mut self.draw_command_batcher,
                    Some(anchor),
                    (width, height),
                    (left, top),
                    false,
                );
            }
        }
    }

    fn set_message_position(
        &mut self,
        grid: u64,
        grid_top: u64,
        scrolled: bool,
        z_index: Option<u64>,
        comp_index: Option<u64>,
    ) {
        // HACK: workaround https://github.com/neovide/neovide/issues/3150 by ignoring grid id 0.
        // The real grid id should always be something else. But Neovim 0.11.3 sends an extra
        // msg_set_pos with grid id 0.
        if grid == 0 {
            return;
        }
        let z_index = z_index.unwrap_or(MSG_ZINDEX); // From the Neovim source code
        let parent_width = self.windows.get(&1).map(|parent| parent.get_width()).unwrap_or(1);

        let anchor_info = AnchorInfo {
            anchor_grid_id: 1, // Base Grid
            anchor_type: WindowAnchor::NorthWest,
            anchor_left: 0.0,
            anchor_top: grid_top as f64,
            // The band is placed by this client against its own canvas, not from an offset a
            // plugin configured.
            editor_relative: false,
            sort_order: SortOrder {
                z_index,
                composition_order: comp_index.unwrap_or(self.composition_order),
            },
        };

        if let Some(window) = self.windows.get_mut(&grid) {
            window.window_type = WindowType::Message { scrolled };
            window.position(
                &mut self.draw_command_batcher,
                Some(anchor_info),
                (parent_width, window.get_height()),
                (0.0, grid_top as f64),
                false,
            );
            window.show(&mut self.draw_command_batcher);
        } else {
            let new_window = Window::new(
                grid,
                WindowType::Message { scrolled },
                Some(anchor_info),
                (0.0, grid_top as f64),
                (parent_width, 1),
                &mut self.draw_command_batcher,
            );
            self.windows.insert(grid, new_window);
        }
    }

    fn get_window_top_left(&self, grid: u64) -> Option<(f64, f64)> {
        let window = self.windows.get(&grid)?;
        let window_anchor_info = &window.anchor_info;

        match window_anchor_info {
            Some(AnchorInfo { anchor_type: WindowAnchor::Absolute, .. }) => {
                Some(window.get_grid_position())
            }
            Some(anchor_info) => {
                let (parent_anchor_left, parent_anchor_top) =
                    self.get_window_top_left(anchor_info.anchor_grid_id)?;

                let (anchor_modified_left, anchor_modified_top) =
                    anchor_info.anchor_type.modified_top_left(
                        anchor_info.anchor_left,
                        anchor_info.anchor_top,
                        window.get_width(),
                        window.get_height(),
                    );

                Some((
                    parent_anchor_left + anchor_modified_left,
                    parent_anchor_top + anchor_modified_top,
                ))
            }
            None => Some(window.get_grid_position()),
        }
    }

    fn set_cursor_position(&mut self, grid: u64, grid_left: u64, grid_top: u64) {
        // Entering a window can move which canvas the title belongs to, and the cursor moves
        // far more often than the window it is in changes. A move into or out of a float
        // changes it as well: the title names the buffer of the window the cursor is in, and
        // Neovim sends it before the cursor arrives, so the canvas has to be told again once
        // it knows the float is the one being edited in.
        let float_of_cursor =
            self.windows.get(&grid).filter(|window| window.is_float()).map(|_| grid);
        let entered = self.current_grid != Some(grid) || self.focused_float != float_of_cursor;
        self.focused_float = float_of_cursor;
        if self.ext_windows
            && self.canvases.values().any(|canvas| canvas.layout.window(grid).is_some())
        {
            self.current_grid = Some(grid);
            self.current_cell = (grid_left, grid_top);
            // The canvas showing it remembers it, so that window can be made current again
            // when its OS window is the one with the focus.
            if let Some(window) =
                self.canvases.values().find_map(|canvas| canvas.layout.window(grid))
                && let Some(canvas) = self.canvas_holding(window)
                && let Some(canvas) = self.canvases.get_mut(&canvas)
            {
                canvas.layout.mark_current(window);
            }
        }
        if entered {
            self.update_titles();
            self.follow_current_window();
        }
        let mut window = self.windows.get_mut(&grid);
        if let Some(window) = &mut window
            && let Some(anchor) = window.anchor_info.as_mut()
        {
            // Neovim moves a window to the top of the layer each time the cursor enters it, so do the same here as well
            self.composition_order += 1;
            anchor.sort_order.composition_order = self.composition_order;
            self.draw_command_batcher.queue(DrawCommand::Window {
                grid_id: grid,
                command: WindowDrawCommand::SortOrder(anchor.sort_order.clone()),
            });
        }

        if self.settings.get::<WindowSettings>().cursor_hack
            && let Some(Window { window_type: WindowType::Message { .. }, .. }) = window
        {
            // When the user presses ":" to type a command, the cursor is sent to the gutter
            // in position 1 (right after the ":"). In all other cases, we want to skip
            // positioning to avoid confusing movements.
            let intentional = grid_left == 1;
            // If the cursor was already in this message, we can still move within it.
            let already_there = self.cursor.parent_window_id == grid;
            // This ^ check alone is a bit buggy though, since it fails when the cursor is
            // technically still in the edit window but "temporarily" at the cmdline. (#1207)
            let using_cmdline = matches!(self.current_mode, EditorMode::CmdLine);

            if !intentional && !already_there && !using_cmdline {
                trace!(
                    "Cursor unexpectedly sent to message buffer {grid} ({grid_left}, {grid_top})"
                );
                return;
            }
        }

        self.cursor.parent_window_id = grid;
        self.cursor.grid_position = (grid_left, grid_top);

        #[cfg(target_os = "macos")]
        if self.windows.get(&grid).and_then(Window::visible_tiled_layout).is_some() {
            self.active_editor_grid = Some(grid);
        }
    }

    fn draw_grid_line(&mut self, grid: u64, row: u64, column_start: u64, cells: &[GridLineCell]) {
        #[cfg(target_os = "macos")]
        self.update_match_paren_cache_from_grid_line(grid, row, column_start, cells);

        if let Some(window) = self.windows.get_mut(&grid) {
            window.draw_grid_line(
                &mut self.draw_command_batcher,
                row,
                column_start,
                cells.to_vec(),
                &self.defined_styles,
            );
        }
    }

    #[cfg(target_os = "macos")]
    fn reset_match_paren_cache_state(&mut self) {
        self.match_paren_cache.clear();
        self.match_paren_dirty = false;
        self.match_paren_cache_cleared_in_batch = false;
    }

    #[cfg(target_os = "macos")]
    fn update_match_paren_highlight_id(&mut self, id: u64, name: &str) {
        if name.starts_with("MatchParen") {
            log::info!("MatchParen highlight id defined: {id} ({name})");
            self.match_paren_highlight_ids.insert(id);
        } else {
            self.match_paren_highlight_ids.remove(&id);
        }

        self.reset_match_paren_cache_state();
    }

    #[cfg(target_os = "macos")]
    fn update_match_paren_highlight(&mut self, id: u64, name: Option<&str>) {
        let Some(name) = name else {
            return;
        };

        self.update_match_paren_highlight_id(id, name);
    }

    #[cfg(target_os = "macos")]
    fn register_match_paren_highlight_id(&mut self, id: u64) {
        self.match_paren_highlight_ids.insert(id);
        self.reset_match_paren_cache_state();
    }

    #[cfg(target_os = "macos")]
    fn handle_highlight_group_set(&mut self, name: &str, id: u64) {
        if name.starts_with("MatchParen") {
            self.register_match_paren_highlight_id(id);
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn handle_highlight_group_set(&mut self, _name: &str, _id: u64) {}

    #[cfg(target_os = "macos")]
    fn grid_cell_text(&self, grid: u64, row: u64, column: u64) -> Option<String> {
        self.windows.get(&grid).and_then(|window| {
            let (text, ..) = window.get_cursor_grid_cell(column, row);
            (!text.is_empty()).then_some(text)
        })
    }

    #[cfg(target_os = "macos")]
    fn match_paren_expected_char(&self) -> Option<char> {
        let (cursor_column, cursor_row) = self.cursor.grid_position;
        let cursor_grid = self.cursor.parent_window_id;
        if let Some(text) = self.grid_cell_text(cursor_grid, cursor_row, cursor_column)
            && let Some(expected_char) = Self::match_paren_expected_char_from_text(&text)
        {
            return Some(expected_char);
        }

        if let Some(left_column) = cursor_column.checked_sub(1)
            && let Some(text) = self.grid_cell_text(cursor_grid, cursor_row, left_column)
            && let Some(expected_char) = Self::match_paren_expected_char_from_text(&text)
        {
            return Some(expected_char);
        }

        Self::match_paren_expected_char_from_text(&self.cursor.grid_cell.0)
    }

    #[cfg(target_os = "macos")]
    fn text_matches_expected_char(text: &Option<String>, expected: char) -> bool {
        text.as_deref().and_then(|value| value.chars().next()) == Some(expected)
    }

    #[cfg(target_os = "macos")]
    fn match_paren_expected_char_from_text(text: &str) -> Option<char> {
        let cursor_char = text.chars().next()?;
        match cursor_char {
            '(' => Some(')'),
            ')' => Some('('),
            '[' => Some(']'),
            ']' => Some('['),
            '{' => Some('}'),
            '}' => Some('{'),
            '<' => Some('>'),
            '>' => Some('<'),
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    fn match_paren_kind_for_char(cursor_char: char) -> Option<MatchParenKind> {
        match cursor_char {
            '(' | ')' => Some(MatchParenKind::Paren),
            '[' | ']' => Some(MatchParenKind::Bracket),
            '{' | '}' => Some(MatchParenKind::Brace),
            '<' | '>' => Some(MatchParenKind::Angle),
            _ => None,
        }
    }

    #[cfg(target_os = "macos")]
    fn remove_match_paren_cache_range(
        &mut self,
        grid: u64,
        row: u64,
        column_start: u64,
        column_end: u64,
    ) {
        let Some(cache) = self.match_paren_cache.get_mut(&grid) else {
            return;
        };

        let mut to_remove = Vec::new();
        for &(cached_row, cached_column) in cache.keys() {
            if cached_row == row && cached_column >= column_start && cached_column < column_end {
                to_remove.push((cached_row, cached_column));
            }
        }

        for key in to_remove {
            cache.remove(&key);
        }

        if cache.is_empty() {
            self.match_paren_cache.remove(&grid);
        }
    }

    #[cfg(target_os = "macos")]
    fn update_match_paren_cache_range_with_text(
        &mut self,
        grid: u64,
        row: u64,
        column_start: u64,
        column_end: u64,
        highlight_id: u64,
        text: Option<&str>,
    ) {
        if !self.match_paren_highlight_ids.contains(&highlight_id) {
            return;
        }

        let cache = self.match_paren_cache.entry(grid).or_default();
        let value = text.map(str::to_string);
        for column in column_start..column_end {
            cache.insert((row, column), value.clone());
        }
    }

    #[cfg(target_os = "macos")]
    fn update_match_paren_cache_range_from_grid(
        &mut self,
        grid: u64,
        row: u64,
        column_start: u64,
        column_end: u64,
        highlight_id: u64,
    ) {
        if !self.match_paren_highlight_ids.contains(&highlight_id) {
            self.remove_match_paren_cache_range(grid, row, column_start, column_end);
            return;
        }

        let mut values = Vec::new();
        for column in column_start..column_end {
            let text = self.grid_cell_text(grid, row, column);
            values.push((column, text));
        }

        let cache = self.match_paren_cache.entry(grid).or_default();
        for (column, text) in values {
            cache.insert((row, column), text);
        }
    }

    #[cfg(target_os = "macos")]
    fn handle_match_paren_grid_highlight(
        &mut self,
        grid: u64,
        row: u64,
        column_start: u64,
        column_end: u64,
        highlight_id: u64,
    ) {
        let is_match_paren = self.match_paren_highlight_ids.contains(&highlight_id);
        if is_match_paren && !self.match_paren_cache_cleared_in_batch {
            self.match_paren_cache.clear();
            self.match_paren_cache_cleared_in_batch = true;
        }

        self.update_match_paren_cache_range_from_grid(
            grid,
            row,
            column_start,
            column_end,
            highlight_id,
        );

        if is_match_paren {
            self.match_paren_dirty = true;
        }
    }

    #[cfg(target_os = "macos")]
    fn match_paren_candidates_from_cache(&self, grid: u64) -> Vec<MatchParenCandidate> {
        if self.cursor.parent_window_id != grid {
            return Vec::new();
        }

        let Some(cache) = self.match_paren_cache.get(&grid) else {
            return Vec::new();
        };

        let cursor_column = self.cursor.grid_position.0;
        let cursor_row = self.cursor.grid_position.1;
        let cursor_span = if self.cursor.double_width { 2 } else { 1 };

        cache
            .iter()
            .map(|(&(row, column), text)| {
                let text = text.clone().or_else(|| self.grid_cell_text(grid, row, column));

                let is_cursor = row == cursor_row
                    && column >= cursor_column
                    && column < cursor_column.saturating_add(cursor_span);

                MatchParenCandidate { row, column, text, is_cursor }
            })
            .collect()
    }

    #[cfg(target_os = "macos")]
    fn match_paren_candidate_from_cache(&self, grid: u64) -> Option<MatchParenCandidate> {
        let candidates = self.match_paren_candidates_from_cache(grid);
        self.select_match_paren_candidate(candidates)
    }

    #[cfg(target_os = "macos")]
    fn select_match_paren_candidate(
        &self,
        candidates: Vec<MatchParenCandidate>,
    ) -> Option<MatchParenCandidate> {
        if candidates.is_empty() {
            return None;
        }

        let cursor_column = self.cursor.grid_position.0;
        let cursor_row = self.cursor.grid_position.1;
        let distance = |candidate: &MatchParenCandidate| {
            (candidate.row.abs_diff(cursor_row), candidate.column.abs_diff(cursor_column))
        };

        let expected = self.match_paren_expected_char().or_else(|| {
            candidates
                .iter()
                .find_map(|candidate| {
                    candidate.is_cursor.then(|| {
                        candidate
                            .text
                            .as_deref()
                            .and_then(Self::match_paren_expected_char_from_text)
                    })
                })
                .flatten()
        });

        let mut non_cursor: Vec<MatchParenCandidate> =
            candidates.into_iter().filter(|candidate| !candidate.is_cursor).collect();

        if non_cursor.is_empty() {
            return None;
        }

        let expected = expected?;

        let expected_kind = Self::match_paren_kind_for_char(expected);
        if let Some(expected_kind) = expected_kind {
            non_cursor.retain(|candidate| {
                candidate
                    .text
                    .as_deref()
                    .and_then(|value| value.chars().next())
                    .and_then(Self::match_paren_kind_for_char)
                    == Some(expected_kind)
            });
        }

        let matching_candidates: Vec<MatchParenCandidate> = non_cursor
            .into_iter()
            .filter(|candidate| Self::text_matches_expected_char(&candidate.text, expected))
            .collect();

        if matching_candidates.is_empty() {
            return None;
        }

        matching_candidates.into_iter().min_by_key(distance)
    }

    #[cfg(target_os = "macos")]
    fn update_match_paren_cache_from_grid_line(
        &mut self,
        grid: u64,
        row: u64,
        column_start: u64,
        cells: &[GridLineCell],
    ) {
        if self.match_paren_highlight_ids.is_empty() {
            return;
        }

        let mut column = column_start;
        let mut current_highlight = None;
        let mut saw_match_paren = false;

        for cell in cells {
            current_highlight = cell.highlight_id.or(current_highlight);
            let repeat = cell.repeat.unwrap_or(1);
            if repeat == 0 {
                continue;
            }

            let column_end = column.saturating_add(repeat);
            let Some(highlight_id) = current_highlight else {
                column = column_end;
                continue;
            };

            if self.match_paren_highlight_ids.contains(&highlight_id) {
                if !self.match_paren_cache_cleared_in_batch {
                    self.match_paren_cache.clear();
                    self.match_paren_cache_cleared_in_batch = true;
                }
                saw_match_paren = true;
            }

            let text = if cell.text.is_empty() { None } else { Some(cell.text.as_str()) };

            self.update_match_paren_cache_range_with_text(
                grid,
                row,
                column,
                column_end,
                highlight_id,
                text,
            );

            column = column_end;
        }

        if !saw_match_paren {
            return;
        }

        self.match_paren_dirty = true;
    }

    #[cfg(target_os = "macos")]
    fn maybe_flash_match_paren(&mut self, grid: u64, row: u64, column: u64, text: Option<String>) {
        if self.cursor.parent_window_id == grid && self.cursor.grid_position.1 == row {
            let cursor_column = self.cursor.grid_position.0;
            let cursor_span = if self.cursor.double_width { 2 } else { 1 };
            let cursor_end = cursor_column.saturating_add(cursor_span);
            if column >= cursor_column && column < cursor_end {
                return;
            }
        }

        const MATCH_PAREN_FLASH_MIN_INTERVAL: std::time::Duration =
            std::time::Duration::from_millis(200);
        let now = std::time::Instant::now();
        let match_position = (grid, row, column);
        let should_flash = !matches!(
            self.last_match_paren_flash,
            Some((last_grid, last_row, last_column, last_time))
                if (last_grid, last_row, last_column) == match_position
                    && now.duration_since(last_time) < MATCH_PAREN_FLASH_MIN_INTERVAL
        );

        self.last_match_paren_flash = Some((grid, row, column, now));
        if should_flash {
            self.send_window_command(WindowCommand::HighlightMatchingPair {
                grid,
                row,
                column,
                text,
            });
        }
    }

    #[cfg(target_os = "macos")]
    fn maybe_flash_match_paren_from_cache(&mut self) {
        if !self.match_paren_dirty {
            return;
        }

        if !self.settings.get::<WindowSettings>().highlight_matching_pair {
            return;
        }

        self.match_paren_dirty = false;

        if self.match_paren_expected_char().is_none() {
            return;
        }

        let grid = self.cursor.parent_window_id;
        if let Some(candidate) = self.match_paren_candidate_from_cache(grid) {
            self.maybe_flash_match_paren(grid, candidate.row, candidate.column, candidate.text);
        }
    }

    fn handle_intro_banner_for_line(&mut self, grid: u64, row: u64, cells: &[GridLineCell]) {
        if !self.intro_message_extender.sponsor_allowed() {
            return;
        }

        match self.intro_message_extender.preprocess_line(grid, cells) {
            IntroProcessing::Skip => return,
            IntroProcessing::ClearBanner => {
                self.intro_message_extender.maybe_hide_banner(
                    grid,
                    &mut self.windows,
                    &mut self.draw_command_batcher,
                );
                return;
            }
            IntroProcessing::Process => {}
        }

        let line_text = grid_line_cells_to_text(cells);
        let sponsor_banner_row =
            self.intro_message_extender.banner_injection_row(grid, row, &line_text);

        self.maybe_inject_intro_banner(grid, sponsor_banner_row);
        if sponsor_banner_row.is_none() {
            self.intro_message_extender.maybe_hide_banner(
                grid,
                &mut self.windows,
                &mut self.draw_command_batcher,
            );
        }
    }

    fn maybe_inject_intro_banner(&mut self, grid: u64, banner_row: Option<u64>) {
        if let Some(start_row) = banner_row
            && let Some(window) = self.windows.get_mut(&grid)
        {
            self.intro_message_extender.inject_banner(
                grid,
                window,
                start_row,
                &mut self.draw_command_batcher,
            );
        }
    }

    fn send_cursor_info(&mut self) {
        tracy_zone!("send_cursor_info");
        let (grid_left, grid_top) = self.cursor.grid_position;
        if let Some(window) = self.windows.get(&self.cursor.parent_window_id) {
            let (character, style, double_width) = window.get_cursor_grid_cell(grid_left, grid_top);
            self.cursor.grid_cell = (character, style);
            self.cursor.double_width = double_width;
        } else {
            self.cursor.double_width = false;
            self.cursor.grid_cell = (" ".to_string(), None);
        }
        self.draw_command_batcher.queue(DrawCommand::UpdateCursor(self.cursor.clone()));
    }

    fn set_option(&mut self, gui_option: GuiOption) {
        trace!("Option set {:?}", gui_option);

        match gui_option {
            GuiOption::GuiFont(guifont) => {
                if guifont == *"*" {
                    self.send_window_command(WindowCommand::ListAvailableFonts);
                } else {
                    self.draw_command_batcher.queue(DrawCommand::FontChanged(guifont));

                    self.redraw_screen();
                }
            }
            GuiOption::LineSpace(linespace) => {
                self.draw_command_batcher.queue(DrawCommand::LineSpaceChanged(linespace as f32));

                self.redraw_screen();
            }
            _ => (),
        }
    }

    fn redraw_screen(&mut self) {
        for window in self.windows.values() {
            window.redraw(&mut self.draw_command_batcher);
        }
    }

    fn set_ui_ready(&mut self) {
        if !self.ui_ready {
            self.ui_ready = true;
            // The capture still decides when the window is shown (`UIReady`), even when
            // there is nothing to capture: a client that owns the chrome keeps
            // `ext_messages` on, so its messages are drawn as they arrive rather than
            // collected here.
            self.startup_message_capture =
                StartupMessageCapture::UntilFirstFlush(StartupFlushReason::FirstGrid);
        }
    }

    fn reset_startup_message_capture(&mut self) {
        self.ui_ready = false;
        self.startup_message_capture = StartupMessageCapture::BeforeFirstGrid;
    }

    fn handle_startup_message(
        &mut self,
        kind: MessageKind,
        content: StyledContent,
        replace_last: bool,
        append: bool,
    ) {
        if !self.startup_message_capture.is_active() {
            return;
        }

        if kind == MessageKind::ReturnPrompt {
            self.finish_startup_capture_on_prompt();
        }

        let content = styled_content_to_plain_text(content);
        if content.is_empty() {
            return;
        }

        self.draw_command_batcher.queue(DrawCommand::StartupMessage {
            message: StartupMessage { kind, content },
            replace_last,
            append,
        });
    }

    fn clear_startup_messages(&mut self) {
        if self.startup_message_capture.is_active() {
            self.draw_command_batcher.queue(DrawCommand::ClearStartupMessages);
        }
    }

    fn advance_startup_capture_on_flush(&mut self) {
        if let StartupMessageCapture::UntilFirstFlush(reason) = self.startup_message_capture {
            let command = match reason {
                StartupFlushReason::Prompt => DrawCommand::StartupPrompt,
                StartupFlushReason::FirstGrid => DrawCommand::UIReady,
            };
            self.draw_command_batcher.queue(command);
            self.startup_message_capture = StartupMessageCapture::RestoringMessageUi;
        } else if self.startup_message_capture == StartupMessageCapture::MessageUiRestored {
            self.draw_command_batcher.queue(DrawCommand::ReplayStartupMessages);
            self.startup_message_capture = StartupMessageCapture::Finished;
        }
    }

    fn finish_startup_capture_on_prompt(&mut self) {
        if self.startup_message_capture == StartupMessageCapture::BeforeFirstGrid {
            self.startup_message_capture =
                StartupMessageCapture::UntilFirstFlush(StartupFlushReason::Prompt);
        }
    }

    fn replay_startup_messages(&self) {
        self.send_draw_batch(vec![DrawCommand::ReplayStartupMessages]);
    }
}

/// The name a group's OS window should show: the buffer its current tab is on.
///
/// The name is the one the tab draws, so the window and its strip cannot disagree about
/// which buffer that is.
fn group_title(label: &TabLabel) -> String {
    if label.modified { format!("{} [+]", label.name) } else { label.name.clone() }
}

/// Turns styled text into the cells a strip draws.
///
/// Attribute 0 is Neovim's "default": a cell with no style of its own.
fn styled_cells(content: &StyledContent) -> Vec<GridLineCell> {
    styled_text_cells(content.iter().map(|(attribute, text)| (*attribute, text.as_str())))
}

/// Turns styled text into grid cells, one cell per cell Neovim would use.
///
/// A character is not a cell. A wide one — a CJK ideograph, an emoji with an emoji
/// presentation — takes two, and the second is an empty cell: that is how Neovim sends
/// them, and the renderer draws the glyph across both. A zero-width character (a combining
/// mark) belongs to the cell before it. One cell per character instead made every following
/// cell land one place to the left, and drew wide glyphs on top of each other.
///
/// Widths come from `unicode-width`, which reads UAX #11 the way 'ambiwidth' does by
/// default: an ambiguous character is one cell.
fn styled_text_cells<'a>(runs: impl IntoIterator<Item = (u64, &'a str)>) -> Vec<GridLineCell> {
    let mut cells: Vec<GridLineCell> = Vec::new();
    for (style, text) in runs {
        for character in text.chars() {
            let width = UnicodeWidthChar::width(character).unwrap_or(1);
            if width == 0
                && let Some(cell) = cells.last_mut()
            {
                cell.text.push(character);
                continue;
            }
            cells.push(GridLineCell {
                text: character.to_string(),
                highlight_id: Some(style),
                repeat: None,
            });
            if width == 2 {
                // The right half of a wide character: it keeps the style, so a background
                // colour covers both cells, and draws nothing.
                cells.push(GridLineCell {
                    text: String::new(),
                    highlight_id: Some(style),
                    repeat: None,
                });
            }
        }
    }
    cells
}

fn grid_line_cells_to_text(cells: &[GridLineCell]) -> String {
    let mut text = String::new();
    for cell in cells {
        let repeat = cell.repeat.unwrap_or(1);
        for _ in 0..repeat {
            text.push_str(&cell.text);
        }
    }
    text
}

pub fn start_editor_handler(
    session_id: SessionId,
    event_loop_proxy: EventLoopProxy<EventPayload>,
    running_tracker: RunningTracker,
    settings: Arc<Settings>,
    clipboard: ClipboardHandle,
) -> EditorHandle {
    let (event_sender, mut event_receiver) = unbounded_channel();
    let commands = EditorCommands(event_sender.clone());
    let (ui_command_sender, ui_command_receiver) = unbounded_channel();
    let handler = NeovimHandler::new(
        event_sender,
        ui_command_sender,
        ui_command_receiver,
        event_loop_proxy.clone(),
        running_tracker,
        session_id,
        settings.clone(),
        clipboard,
    );
    thread::spawn(move || {
        let mut editor = Editor::new(session_id, event_loop_proxy.clone(), settings.clone());

        while let Some(event) = event_receiver.blocking_recv() {
            match event {
                EditorEvent::Redraw(event) => editor.handle_redraw_event(event),
                EditorEvent::Command(command) => editor.handle_command(command),
            }
        }
    });
    EditorHandle { handler, commands }
}

/// Which canvases each command of a batch is drawn on.
///
/// A grid command belongs to the canvas that grid is laid out on, and everything else is the
/// route's own state — styles, fonts, the mode, the command line, the cursor — which every
/// canvas draws. Getting that split wrong is how three separate bugs looked the same: a command
/// line on every window, strips landing in a window that never showed them, a cursor drawn by
/// all of the windows at once. The decision lives here, away from the editor, where it can be
/// tested without a server.
///
/// `canvases` is every canvas there is, `canvas_of` says which one holds a grid or a window, and
/// `held` says whether this client knows a grid at all.
fn route_commands(
    batch: Vec<DrawCommand>,
    canvases: Vec<u64>,
    canvas_of: &dyn Fn(u64) -> u64,
    held: &dyn Fn(u64) -> bool,
) -> Vec<(u64, Vec<DrawCommand>)> {
    let mut per_canvas: BTreeMap<u64, Vec<DrawCommand>> = BTreeMap::new();
    for command in batch {
        match &command {
            DrawCommand::Window { grid_id, .. } => {
                // A strip this client draws is routed by the canvas it was placed on. Without
                // one it is a strip that has already been retired, and the base canvas is no
                // place for it: it would be drawn into a window that never showed it, where
                // its row covers whatever that window keeps there.
                if is_chrome_grid(*grid_id) && !held(*grid_id) {
                    trace!("dropping {command:?} for a strip no canvas holds");
                    continue;
                }
                per_canvas.entry(canvas_of(*grid_id)).or_default().push(command);
            }
            // The cursor is the current window's, so only the canvas showing that window draws
            // it. Handed to every canvas it is drawn on all of them, and moving in one OS
            // window drags a block around the buffer the others show. The rest are told it is
            // off: the copy a renderer holds is state, drawn again every frame, so staying
            // silent would leave the block where it was.
            DrawCommand::UpdateCursor(cursor) => {
                let owner = canvas_of(cursor.parent_window_id);
                for canvas in &canvases {
                    let mut cursor = cursor.clone();
                    cursor.enabled = cursor.enabled && *canvas == owner;
                    per_canvas.entry(*canvas).or_default().push(DrawCommand::UpdateCursor(cursor));
                }
            }
            // The intro band is the session's: it is the messages Neovim showed before the
            // first frame, replayed once the message UI is back. It belongs where Neovim's
            // own grid is, which is the window that ran the startup; handed to every canvas
            // it replayed into every OS window the user had open.
            _ if is_startup_band(&command) => {
                if canvases.contains(&DEFAULT_CANVAS) {
                    per_canvas.entry(DEFAULT_CANVAS).or_default().push(command);
                }
            }
            _ => {
                for canvas in &canvases {
                    per_canvas.entry(*canvas).or_default().push(command.clone());
                }
            }
        }
    }
    per_canvas.into_iter().collect()
}

/// Whether `command` draws the band Neovim's startup messages are replayed into.
fn is_startup_band(command: &DrawCommand) -> bool {
    matches!(
        command,
        DrawCommand::StartupMessage { .. }
            | DrawCommand::ClearStartupMessages
            | DrawCommand::StartupPrompt
            | DrawCommand::UIReady
            | DrawCommand::ReplayStartupMessages
    )
}

/// Based on formula in https://graphicdesign.stackexchange.com/questions/62368/automatically-select-a-foreground-color-based-on-a-background-color
/// Check if the color is light or dark
fn is_light_color(color: &Color4f) -> bool {
    0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b > 0.5
}

/// Get the proper dark/light theme for a background_color.
fn window_theme_for_background(background_color: Option<Color4f>) -> Option<Theme> {
    background_color?;

    match background_color.unwrap() {
        color if is_light_color(&color) => Some(Theme::Light),
        _ => Some(Theme::Dark),
    }
}

/// Where a layout and the windows the server tiles disagree.
///
/// Both halves are `(window, grid)` pairs so a repair has the grid to work with: a window
/// that has to be put back needs the grid it draws into, which only the announcement that
/// created the entry knows.
#[derive(Debug, Default, PartialEq, Eq)]
struct Drift {
    /// Leaves the server does not tile. The repair drops them.
    stray: Vec<(u64, u64)>,
    /// Windows the server tiles that no canvas holds. The repair puts them back.
    missing: Vec<(u64, u64)>,
}

/// The side of `rect` that `at` is nearest, in cells.
///
/// A window dropped on a pane takes the part of it the pointer was in, so the gesture's own
/// answer is the side the point is closest to: a drop near the left edge lands left of the pane
/// rather than after it. Both axes are measured in shares of the pane, so a pane that is wide
/// and short is not won by its short sides.
fn nearest_edge(rect: GridRect<u64>, at: (f32, f32)) -> Edge {
    let x = (at.0.max(0.0) as u64).clamp(rect.min.x, rect.max.x);
    let y = (at.1.max(0.0) as u64).clamp(rect.min.y, rect.max.y);
    // A pane's last row and column belong to it: `max` is one past it.
    let width = (rect.max.x - rect.min.x).max(1) as f32;
    let height = (rect.max.y - rect.min.y).max(1) as f32;
    let distances = [
        (Edge::Left, (x - rect.min.x) as f32 / width),
        (Edge::Right, rect.max.x.saturating_sub(x) as f32 / width),
        (Edge::Above, (y - rect.min.y) as f32 / height),
        (Edge::Below, rect.max.y.saturating_sub(y) as f32 / height),
    ];
    distances
        .into_iter()
        .min_by(|(_, left), (_, right)| left.total_cmp(right))
        .map_or(Edge::Right, |(edge, _)| edge)
}

fn layout_drift(leaves: &[Leaf], server_tiled: &HashMap<u64, u64>) -> Drift {
    Drift {
        stray: leaves
            .iter()
            .filter(|leaf| !server_tiled.contains_key(&leaf.window))
            .map(|leaf| (leaf.window, leaf.grid))
            .collect(),
        missing: server_tiled
            .iter()
            .filter(|(window, _)| !leaves.iter().any(|leaf| leaf.window == **window))
            .map(|(window, grid)| (*window, *grid))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two canvases with one graph each: 7 on canvas 0 and 8 on canvas 1.
    fn route(batch: Vec<DrawCommand>) -> Vec<(u64, Vec<DrawCommand>)> {
        let canvas_of = |grid: u64| usize::from(grid == 8) as u64;
        route_commands(batch, vec![0, 1], &canvas_of, &|_| true)
    }

    fn cursor(parent_window_id: u64) -> Cursor {
        Cursor { parent_window_id, enabled: true, ..Cursor::default() }
    }

    /// The windows a batch draws on each canvas, by grid.
    fn windows(routed: &[(u64, Vec<DrawCommand>)], canvas: u64) -> Vec<u64> {
        routed
            .iter()
            .find(|(id, _)| *id == canvas)
            .map(|(_, commands)| {
                commands
                    .iter()
                    .filter_map(|command| match command {
                        DrawCommand::Window { grid_id, .. } => Some(*grid_id),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The cursors a batch leaves on each canvas, enabled or not.
    fn cursors(routed: &[(u64, Vec<DrawCommand>)], canvas: u64) -> Vec<bool> {
        routed
            .iter()
            .find(|(id, _)| *id == canvas)
            .map(|(_, commands)| {
                commands
                    .iter()
                    .filter_map(|command| match command {
                        DrawCommand::UpdateCursor(cursor) => Some(cursor.enabled),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn window_command(grid_id: u64) -> DrawCommand {
        DrawCommand::Window { grid_id, command: WindowDrawCommand::Clear }
    }

    #[test]
    fn a_grid_command_goes_to_the_canvas_that_lays_it_out() {
        let routed = route(vec![window_command(7), window_command(8)]);

        // The second OS window is the one that gets its own window, and the first is not
        // sent the other's: that is the whole of the routing.
        assert_eq!(vec![7], windows(&routed, 0));
        assert_eq!(vec![8], windows(&routed, 1));
    }

    #[test]
    fn a_cursor_names_the_window_it_belongs_to() {
        let routed = route(vec![DrawCommand::UpdateCursor(cursor(8))]);

        // Every canvas hears about it, because a renderer draws the copy it holds again every
        // frame: the ones that are not the owner are told it is off, not left in the dark.
        assert_eq!(vec![false], cursors(&routed, 0));
        assert_eq!(vec![true], cursors(&routed, 1));
    }

    /// Every command a batch leaves on a canvas.
    fn all_commands(routed: &[(u64, Vec<DrawCommand>)], canvas: u64) -> Vec<DrawCommand> {
        routed
            .iter()
            .find(|(id, _)| *id == canvas)
            .map(|(_, commands)| commands.clone())
            .unwrap_or_default()
    }

    #[test]
    fn the_startup_band_goes_to_the_window_that_started_neovim() {
        // Two canvases, and a replay that used to be handed to both: the window the user
        // tore off is not the one the startup messages belong to.
        let routed = route(vec![DrawCommand::ReplayStartupMessages]);

        assert_eq!(vec![DrawCommand::ReplayStartupMessages], all_commands(&routed, 0));
        assert!(all_commands(&routed, 1).is_empty());
    }

    #[test]
    fn a_route_wide_command_reaches_every_canvas() {
        let routed = route(vec![DrawCommand::ModeChanged(EditorMode::Normal)]);

        assert_eq!(2, routed.len());
        for (_, commands) in &routed {
            assert_eq!(1, commands.len());
        }
    }

    fn leaf(window: u64, grid: u64) -> Leaf { Leaf { window, grid, size: Size::default() } }

    #[test]
    fn a_layout_that_matches_the_windows_neovim_tiles_has_no_drift() {
        let leaves = vec![leaf(1000, 2), leaf(1001, 3)];
        let server = HashMap::from([(1000, 2), (1001, 3)]);

        assert_eq!(Drift::default(), layout_drift(&leaves, &server));
    }

    #[test]
    fn a_leaf_the_server_does_not_tile_is_reported_with_its_grid() {
        // The window was closed and the leaf stayed behind: the repair needs the grid,
        // because that is what the tree removes by.
        let leaves = vec![leaf(1000, 2), leaf(1001, 3)];
        let server = HashMap::from([(1000, 2)]);

        assert_eq!(
            Drift { stray: vec![(1001, 3)], missing: vec![] },
            layout_drift(&leaves, &server)
        );
    }

    #[test]
    fn a_window_the_server_tiles_that_no_canvas_holds_is_reported_with_its_grid() {
        // A layout request that could not be mapped leaves the window announced by
        // `win_pos` and placed by nobody.
        let leaves = vec![leaf(1000, 2)];
        let server = HashMap::from([(1000, 2), (1001, 3)]);

        assert_eq!(
            Drift { stray: vec![], missing: vec![(1001, 3)] },
            layout_drift(&leaves, &server)
        );
    }

    #[test]
    fn a_strip_no_canvas_holds_is_dropped_rather_than_drawn_on_the_base() {
        // A retired strip: chrome grid 8 (a strip) that the client no longer has a canvas for.
        let chrome = tabline_grid(8);
        let routed = route_commands(
            vec![window_command(chrome), window_command(7)],
            vec![0, 1],
            &|grid| usize::from(grid == 8) as u64,
            &|grid| grid != chrome,
        );

        assert_eq!(vec![7], windows(&routed, 0));
        assert!(windows(&routed, 1).is_empty());
    }

    #[test]
    fn statusline_colors_become_a_render_style() {
        let style = style_from(StatuslineStyle {
            fg: Some(0xff0000),
            bg: Some(0x00ff00),
            special: None,
            bold: true,
            italic: false,
            underline: true,
            strikethrough: false,
        });

        let foreground = style.colors.foreground.expect("the foreground is set");
        assert_eq!((1.0, 0.0, 0.0), (foreground.r, foreground.g, foreground.b));
        let background = style.colors.background.expect("the background is set");
        assert_eq!((0.0, 1.0, 0.0), (background.r, background.g, background.b));
        assert_eq!(None, style.colors.special);
        assert!(style.bold);
        assert!(!style.italic);
        assert_eq!(Some(UnderlineStyle::Underline), style.underline);
    }

    #[test]
    fn a_statusline_style_without_colors_keeps_the_defaults() {
        let style = style_from(StatuslineStyle::default());

        assert!(style.colors.foreground.is_none());
        assert!(style.colors.background.is_none());
        assert!(!style.bold);
        assert_eq!(None, style.underline);
    }

    /// Text of the cells, with `.` standing for a cell that draws nothing.
    fn cells_of(runs: &[(u64, &str)]) -> String {
        styled_text_cells(runs.iter().copied())
            .into_iter()
            .map(|cell| if cell.text.is_empty() { ".".to_string() } else { cell.text })
            .collect()
    }

    #[test]
    fn ascii_text_is_one_cell_per_character() {
        assert_eq!("abc", cells_of(&[(0, "abc")]));
    }

    #[test]
    fn a_wide_character_takes_two_cells() {
        // The second cell draws nothing: the glyph is drawn across both.
        assert_eq!("世.a", cells_of(&[(0, "世a")]));
    }

    #[test]
    fn a_combining_mark_joins_the_cell_before_it() {
        assert_eq!("e\u{301}", cells_of(&[(0, "e\u{301}")]));
    }

    #[test]
    fn a_combining_mark_with_no_cell_before_it_gets_one_of_its_own() {
        assert_eq!("\u{301}a", cells_of(&[(0, "\u{301}a")]));
    }

    #[test]
    fn every_cell_carries_the_style_of_its_run() {
        let cells = styled_text_cells([(3, "世"), (7, "b")]);

        assert_eq!(
            vec![Some(3), Some(3), Some(7)],
            cells.iter().map(|cell| cell.highlight_id).collect::<Vec<_>>()
        );
    }

    fn label(name: &str, modified: bool) -> TabLabel {
        TabLabel { name: name.to_string(), tab: true, modified }
    }

    #[test]
    fn a_window_is_named_after_the_buffer_its_own_tab_is_on() {
        assert_eq!("b.txt", group_title(&label("b.txt", false)));
    }

    #[test]
    fn a_window_marks_the_unsaved_buffer_it_shows() {
        assert_eq!("a.txt [+]", group_title(&label("a.txt", true)));
    }

    #[test]
    fn a_tab_is_padded_and_marks_unsaved_changes() {
        assert_eq!(" b.txt \u{d7} ", tab_text(Some(&label("b.txt", false))));
        assert_eq!(" b.txt + \u{d7} ", tab_text(Some(&label("b.txt", true))));
    }

    #[test]
    fn every_tab_carries_a_close_glyph() {
        // A group's only tab closes the group, so the glyph is never a button that cannot
        // work, and a tab that is not on screen can be closed without switching to it first.
        assert_eq!(" b.txt \u{d7} ", tab_text(Some(&label("b.txt", false))));
    }

    #[test]
    fn a_tab_with_no_label_yet_still_draws() {
        // The report of a buffer a window entered races the label Neovim sends for it, and a
        // strip that dropped the tab until the label arrived would flicker.
        assert_eq!(" [No Name] \u{d7} ", tab_text(None));
        assert_eq!(2 + "[No Name]".len() as u64, tab_close_start(None));
    }

    fn strip_of(buffers: &[u64]) -> (Vec<u64>, Vec<TabRun>) {
        // Tabs of nine cells, which is what ` NAME x ` comes to for a five-letter name.
        let runs = buffers
            .iter()
            .enumerate()
            .map(|(index, buffer)| {
                let start = index as u64 * 9;
                TabRun {
                    buffer: *buffer,
                    start,
                    end: start + 9,
                    close: Some((start + 7, start + 9)),
                }
            })
            .collect();
        (buffers.to_vec(), runs)
    }

    #[test]
    fn a_tab_dropped_before_another_lands_before_it() {
        let (list, runs) = strip_of(&[1, 2, 3]);
        // The last tab, let go on the left half of the first.
        assert_eq!(0, drop_index(&list, &runs, 2, 3));
    }

    #[test]
    fn a_tab_dropped_after_another_lands_after_it() {
        let (list, runs) = strip_of(&[1, 2, 3]);
        // The first tab, let go on the right half of the second: the index is counted in the
        // list the tab has already left, which is why it is one less than the drawn position.
        assert_eq!(1, drop_index(&list, &runs, 15, 1));
    }

    #[test]
    fn a_tab_dropped_past_the_last_one_goes_to_the_end() {
        let (list, runs) = strip_of(&[1, 2, 3]);
        // Nothing drawn past cell 27, which is where the strip's tabs stop.
        assert_eq!(2, drop_index(&list, &runs, 40, 1));
    }

    #[test]
    fn a_press_on_the_close_glyph_closes_it_where_it_came_up() {
        let (_, runs) = strip_of(&[1, 2]);
        // The glyph of the second tab is cells 16 and 17, and the tab runs to 17.
        assert!(closes_on_release(runs[1], 16, 7, Some((7, 17))));
        // A button that drifts off the glyph and comes up on the same tab still closes it:
        // the tab is the button, and a cell of slop inside it is not a drag.
        assert!(closes_on_release(runs[1], 16, 7, Some((7, 10))));
    }

    #[test]
    fn a_press_on_the_close_glyph_let_go_elsewhere_moves_instead() {
        let (_, runs) = strip_of(&[1, 2]);
        // Over another tab of the same strip, over another strip, and over a pane: all of
        // them are drags, and a drag that closed the tab would hide the buffer it carried.
        assert!(!closes_on_release(runs[1], 16, 7, Some((7, 2))));
        assert!(!closes_on_release(runs[1], 16, 7, Some((8, 17))));
        assert!(!closes_on_release(runs[1], 16, 7, None));
        // Off the glyph is not a close at all, wherever the button came up.
        assert!(!closes_on_release(runs[1], 10, 7, Some((7, 10))));
    }

    /// A pane 8 cells wide and 6 tall, starting at (10, 2).
    fn pane() -> GridRect<u64> { GridRect::from_min_max((10, 2), (18, 8)) }

    #[test]
    fn a_window_dropped_near_a_side_of_a_pane_takes_that_side() {
        assert_eq!(Edge::Left, nearest_edge(pane(), (10.0, 5.0)));
        assert_eq!(Edge::Right, nearest_edge(pane(), (17.0, 5.0)));
        assert_eq!(Edge::Above, nearest_edge(pane(), (14.0, 2.0)));
        assert_eq!(Edge::Below, nearest_edge(pane(), (14.0, 7.0)));
    }

    #[test]
    fn the_middle_of_a_pane_is_won_by_the_side_it_is_nearest() {
        // Three cells in from the left of eight is nearer the left than the right.
        assert_eq!(Edge::Left, nearest_edge(pane(), (13.0, 5.0)));
        // One cell short of the right edge is nearer the right.
        assert_eq!(Edge::Right, nearest_edge(pane(), (16.0, 5.0)));
    }

    #[test]
    fn a_point_past_a_pane_measures_from_the_edge_it_is_past() {
        // A drop outside the pane cannot be nearer the side it went past.
        assert_eq!(Edge::Left, nearest_edge(pane(), (-40.0, 5.0)));
        assert_eq!(Edge::Right, nearest_edge(pane(), (400.0, 5.0)));
        assert_eq!(Edge::Above, nearest_edge(pane(), (14.0, -40.0)));
        assert_eq!(Edge::Below, nearest_edge(pane(), (14.0, 400.0)));
    }

    #[test]
    fn the_close_area_starts_where_the_glyph_is_drawn() {
        // A click is mapped through these columns, so they have to follow the drawn text.
        for modified in [false, true] {
            let drawn = label("b.txt", modified);
            let text = tab_text(Some(&drawn));
            let glyph = text.chars().position(|character| character == '\u{d7}');
            assert_eq!(glyph.map(|column| column as u64), Some(tab_close_start(Some(&drawn))));
        }
        // A longer name moves the glyph with it.
        let drawn = label("a-rather-long-name.txt", false);
        let text = tab_text(Some(&drawn));
        let glyph = text.chars().position(|character| character == '\u{d7}');
        assert_eq!(glyph.map(|column| column as u64), Some(tab_close_start(Some(&drawn))));
    }
}
