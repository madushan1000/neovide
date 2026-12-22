use std::convert::TryInto;
use std::error;
use std::fmt::Debug;
use std::fmt::{self};
use std::io::Cursor;

use log::debug;
use log::warn;
use rmpv::Value;
use rmpv::decode::read_value;
use serde::Deserialize;
use skia_safe::Color4f;
use strum::AsRefStr;

use super::RestartDetails;
use crate::editor::Colors;
use crate::editor::CursorMode;
use crate::editor::CursorShape;
use crate::editor::Style;
use crate::editor::UnderlineStyle;
use crate::units::GridPos;
use crate::window::ProgressBarUpdate;
use crate::window::UserEvent;

#[derive(Clone, Debug)]
pub enum ParseError {
    Array(Value),
    Map(Value),
    String(Value),
    U64(Value),
    I64(Value),
    F64(Value),
    Bool(Value),
    WindowAnchor(Value),
    Format(String),
}
type Result<T> = std::result::Result<T, ParseError>;

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            ParseError::Array(value) => write!(f, "invalid array format {value}"),
            ParseError::Map(value) => write!(f, "invalid map format {value}"),
            ParseError::String(value) => write!(f, "invalid string format {value}"),
            ParseError::U64(value) => write!(f, "invalid u64 format {value}"),
            ParseError::I64(value) => write!(f, "invalid i64 format {value}"),
            ParseError::F64(value) => write!(f, "invalid f64 format {value}"),
            ParseError::Bool(value) => write!(f, "invalid bool format {value}"),
            ParseError::WindowAnchor(value) => {
                write!(f, "invalid window anchor format {value}")
            }
            ParseError::Format(debug_text) => {
                write!(f, "invalid event format {debug_text}")
            }
        }
    }
}

impl error::Error for ParseError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> { None }
}

#[derive(Clone, Debug)]
pub struct GridLineCell {
    /// The UTF-8 text that should be put in the cell. Will be an empty string for the right cell
    /// of a double-width char.
    pub text: String,
    /// A highlight id defined by a previous [`RedrawEvent::HighlightAttributesDefine`]. If `None`,
    /// the most recently seen `highlight_id` in the same [`RedrawEvent::GridLine`] should be used
    /// (it is always sent for the first cell in the event).
    pub highlight_id: Option<u64>,
    /// Repeat the cell the given number of times if `Some`, draw it once otherwise. Double-width
    /// chars never use this.
    pub repeat: Option<u64>,
}

pub type StyledContent = Vec<(u64, String)>;

/// Neovim's name for a message it updates in place.
///
/// `msg_show` carries one, and a message arriving under a name already on screen replaces
/// that one rather than being shown again — which is how a progress message reports itself
/// without printing a line per update. Either an integer or a string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageId {
    Integer(i64),
    Text(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Unknown,
    Confirm,
    ConfirmSubstitute,
    Error,
    Echo,
    EchoMessage,
    EchoError,
    LuaError,
    RpcError,
    ReturnPrompt,
    QuickFix,
    SearchCount,
    Warning,
}

impl MessageKind {
    pub fn parse(kind: &str) -> MessageKind {
        match kind {
            "confirm" => MessageKind::Confirm,
            "confirm_sub" => MessageKind::ConfirmSubstitute,
            "emsg" => MessageKind::Error,
            "echo" => MessageKind::Echo,
            "echomsg" => MessageKind::EchoMessage,
            "echoerr" => MessageKind::EchoError,
            "lua_error" => MessageKind::LuaError,
            "rpc_error" => MessageKind::RpcError,
            "return_prompt" => MessageKind::ReturnPrompt,
            "quickfix" => MessageKind::QuickFix,
            "search_count" => MessageKind::SearchCount,
            "wmsg" => MessageKind::Warning,
            _ => MessageKind::Unknown,
        }
    }

    pub fn is_error(self) -> bool {
        matches!(
            self,
            MessageKind::Error
                | MessageKind::EchoError
                | MessageKind::LuaError
                | MessageKind::RpcError
        )
    }

    pub fn highlight_group(self) -> Option<&'static str> {
        match self {
            MessageKind::Warning => Some("WarningMsg"),
            MessageKind::Error
            | MessageKind::EchoError
            | MessageKind::LuaError
            | MessageKind::RpcError => Some("ErrorMsg"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupMessage {
    pub kind: MessageKind,
    pub content: String,
}

#[allow(unused)]
#[derive(Clone, Debug)]
pub enum GuiOption {
    ArabicShape(bool),
    AmbiWidth(String),
    Emoji(bool),
    GuiFont(String),
    GuiFontSet(String),
    GuiFontWide(String),
    LineSpace(f64),
    Pumblend(u64),
    ShowTabLine(u64),
    TermGuiColors(bool),
    Unknown(String, Value),
}

#[derive(Clone, Debug, PartialEq)]
pub enum WindowAnchor {
    NorthWest,
    NorthEast,
    SouthWest,
    SouthEast,
    Absolute,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EditorMode {
    // The set of modes reported will change in new versions of Nvim, for
    // instance more sub-modes and temporary states might be represented as
    // separate modes. (however we can safely do this as these are the main modes)
    // for instance if we are in Terminal mode and even though status-line shows Terminal,
    // we still get one of these as the _editor_ mode.
    Normal,
    Insert,
    Visual,
    Replace,
    CmdLine,
    Unknown(String),
}

/// Deserialized representations of [UI events] sent by the neovim process.
///
/// [UI events]: https://neovim.io/doc/user/ui.html
/// Layout requests from Neovim, sent only to a UI that owns the layout
/// (`ext_windows`); see `:help ui-ext-windows`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowLayoutRequest {
    /// A split created window `win2` (grid `grid2`) from `win1` (grid `grid1`).
    /// `flags` is where it was asked to go: 0=below, 1=above, 2=right, 3=left.
    ///
    /// `canvas` is what this client passed to `nvim_ui_win_split` when it asked for the new
    /// window, and 0 for a split Neovim made itself: the split says which canvas the window it
    /// made belongs on, so no client-side guess joins the two events.
    Split { grid1: u64, win1: u64, grid2: u64, win2: u64, flags: u64, canvas: u64 },
    /// Neovim proposes this size for a window; the client may ignore it.
    Resize { grid: u64, window: u64, width: u64, height: u64 },
    /// Neovim would have equalized the window sizes.
    ResizeEqual,
    /// A window was asked to move to an edge: 0=below, 1=above, 2=right, 3=left.
    Move { grid: u64, window: u64, flags: u64 },
    /// A window was asked to exchange places with another one.
    Exchange { grid: u64, window: u64, count: u64 },
    /// Windows were asked to rotate: `direction` 0=downwards, 1=upwards.
    Rotate { grid: u64, window: u64, direction: u64, count: u64 },
    /// The user asked to move the cursor to another window; Neovim has not moved
    /// it, so the client decides where the focus goes.
    MoveCursor { direction: u64, count: u64 },
    /// The visible window set was replaced (a tabpage change).
    LayoutReset { tabpage: u64 },
    /// Tabpage `tabpage` is gone (`:tabclose`, `:tabonly`, a `:quit` on its last
    /// window). Nothing else says so: it is absent from the next `LayoutReset`
    /// rather than named by it.
    TabpageClose { tabpage: u64 },
}

/// A run of a statusline: its text, and the attribute to draw it with.
///
/// The attribute is the id `hl_attr_define` defined, the one a `grid_line` cell carries: the
/// server built the strip, so the client draws what it was sent instead of resolving a
/// highlight group to colours of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatuslineRun {
    pub attribute: u64,
    pub text: String,
}

/// How one run of a statusline is drawn.
///
/// This is deliberately not a highlight id: the client draws the statusline itself, so it
/// needs the colours, not an id it may have no attribute definition for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Deserialize)]
pub struct StatuslineStyle {
    /// Packed `0xRRGGBB`, or `None` for the default.
    pub fg: Option<u32>,
    pub bg: Option<u32>,
    pub special: Option<u32>,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub underline: bool,
    #[serde(default)]
    pub strikethrough: bool,
}

/// What a tab for a buffer is drawn from, as Neovim last sent it (`buf_tab`).
///
/// Which buffers are on a strip, and in what order, is the client's own history: Neovim has
/// no per-window buffer list and keeps none. What it owns is the name, whether the buffer
/// may be a tab at all, and whether it is modified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabLabel {
    /// The name to draw, without its directory, or `[No Name]`.
    pub name: String,
    /// Whether the buffer may be a tab at all: listed, with no 'buftype', and with a name
    /// or something in it.
    pub tab: bool,
    /// Whether the buffer has unsaved changes.
    pub modified: bool,
}

impl TabLabel {
    /// Whether this says the buffer is gone: it was wiped, so its tab goes with it.
    pub fn gone(&self) -> bool { self.name.is_empty() && !self.tab }
}

/// What a `win_tab` request asks of the strip of the window it names.
///
/// The tab list is the client's, so walking it, picking from it, closing out of it, moving a
/// tab to another group and tearing one off all happen here. Nvim names the request — which is
/// what makes a strip gesture bindable — and the client is the only one that can carry it out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TabCommand {
    Next,
    Previous,
    /// The tab at that position, counted from one as `:tabnext {count}` is.
    Select(u64),
    /// Closes the tab the window shows, which is a close glyph's job done from a key.
    Close,
    /// The tab the window shows, into an OS window of its own.
    Detach,
    /// The tab the window shows, into another group: another OS window when `canvas` is set,
    /// and the next window of this one's layout when it is not.
    Move {
        canvas: bool,
        forward: bool,
    },
}

#[derive(Clone, Debug, AsRefStr)]
pub enum RedrawEvent {
    /// Set the window title.
    SetTitle {
        title: String,
    },
    /// Request the UI to restart Neovim.
    Restart {
        details: RestartDetails,
    },
    /// The `connect` event sent by neovim to the current UI. It carries only
    /// the destination. The handler forwards it to the window wrapper, which
    /// waits for an exit report from this session before switching.
    Connect {
        address: String,
    },
    ModeInfoSet {
        cursor_modes: Vec<CursorMode>,
    },
    /// UI-related option changed.
    ///
    /// Triggered when the UI first connects to Nvim, and whenever an option is changed by the
    /// user or a plugin.
    ///
    /// Options are not represented here if their effects are communicated in other UI events. For
    /// example, instead of forwarding the 'mouse' option value, the [`RedrawEvent::MouseOn`] and
    /// [`RedrawEvent::MouseOff`] UI events directly indicate if mouse support is active. Some
    /// options like 'ambiwidth' have already taken effect on the grid, where appropriate empty
    /// cells are added, however a UI might still use such options when rendering raw text sent
    /// from Nvim, like for ui-cmdline.
    OptionSet {
        gui_option: GuiOption,
    },
    /// Editor mode changed. The set of modes reported will change in new versions of Nvim, for
    /// instance more submodes and temporary states might be represented as separate modes.
    ModeChange {
        /// The current mode.
        mode: EditorMode,
        /// An index into the array emitted in [`RedrawEvent::ModeInfoSet`]. UIs should change the
        /// cursor style according to the properties specified in the corresponding item.
        mode_index: u64,
    },
    /// 'mouse' was enabled in the current editor mode.
    MouseOn,
    /// 'mouse' was disabled in the current editor mode.
    MouseOff,
    /// Indicates to the UI that it must stop rendering the cursor. This event is misnamed and does
    /// not actually have anything to do with busyness.
    BusyStart,
    /// Indicates to the UI that it must resume rendering the cursor. This event is misnamed and
    /// does not actually have anything to do with busyness.
    BusyStop,
    /// Nvim is done redrawing the screen. For an implementation that renders to an internal
    /// buffer, this is the time to display the redrawn parts to the user.
    Flush,
    /// The grid is resized to `width` and `height` cells.
    Resize {
        grid: u64,
        width: u64,
        height: u64,
    },
    /// Set the default foreground, background and special colors.
    ///
    /// The RGB values will always be valid colors, by default. If no colors have been set, they
    /// will default to black and white, depending on 'background'.
    ///
    /// **Note:** Unlike the corresponding [ui-grid-old] events, the screen is not always cleared after
    /// sending this event. The UI must repaint the screen with changed background color itself.
    ///
    /// [ui-grid-old]: https://neovim.io/doc/user/ui.html#ui-grid-old
    DefaultColorsSet {
        colors: Colors,
    },
    /// Add a highlight with `id` to the highlight table, with the attributes specified by `style`.
    ///
    /// `id` 0 will always be used for the default highlight with colors defined by
    /// `default_colors_set` and no styles applied.
    ///
    /// **Note:** Nvim may reuse id values if its internal highlight table is full. In that case Nvim
    /// will always issue redraws of screen cells that are affected by redefined ids, so UIs do not
    /// need to keep track of this themselves.
    HighlightAttributesDefine {
        id: u64,
        style: Style,
        name: Option<String>,
    },
    HighlightGroupSet {
        name: String,
        id: u64,
    },
    /// Redraw a continuous part of a `row` on a `grid`.
    ///
    /// If the array of cell changes doesn't reach to the end of the line, the rest should
    /// remain unchanged. A whitespace char, repeated enough to cover the remaining line, will
    /// be sent when the rest of the line should be cleared.
    GridLine {
        grid: u64,
        row: u64,
        /// The column to start redrawing at.
        column_start: u64,
        cells: Vec<GridLineCell>,
    },
    /// Highlight a range of cells without redrawing text.
    GridHighlight {
        grid: u64,
        row: u64,
        column_start: u64,
        column_end: u64,
        highlight_id: u64,
    },
    /// Clear a `grid`.
    Clear {
        grid: u64,
    },
    /// `grid` will not be used anymore.
    Destroy {
        grid: u64,
    },
    /// Makes `grid` the current grid and `row, column` the cursor position on this grid. This
    /// event will be sent at most once in a redraw batch and indicates the visible cursor
    /// position.
    CursorGoto {
        grid: u64,
        row: u64,
        column: u64,
    },
    Scroll {
        grid: u64,
        top: u64,
        bottom: u64,
        left: u64,
        right: u64,
        rows: i64,
        columns: i64,
    },
    /// Set the position and size of the grid in Nvim (i.e. the outer grid size). If the window was
    /// previously hidden, it should now be shown again.
    WindowPosition {
        grid: u64,
        window: u64,
        start_row: u64,
        start_column: u64,
        width: u64,
        height: u64,
    },
    /// Display or reconfigure floating window. The window should be displayed above another grid
    /// `anchor_grid` at the specified position `anchor_row` and `anchor_col`. For the meaning of
    /// `anchor` and more details of positioning, see [`nvim_open_win()`][nvim_open_win].
    /// `mouse_enabled` is true if the window can receive mouse events.
    ///
    /// [nvim_open_win]: https://neovim.io/doc/user/api.html#nvim_open_win()
    WindowFloatPosition {
        grid: u64,
        anchor: WindowAnchor,
        anchor_grid: u64,
        anchor_row: f64,
        anchor_column: f64,
        #[allow(unused)]
        mouse_enabled: bool,
        z_index: u64,
        comp_index: Option<u64>,
        screen_row: Option<u64>,
        screen_col: Option<u64>,
        /// The float was configured with `relative = 'editor'`, so `anchor_row` and
        /// `anchor_column` are offsets from its canvas's own top left rather than from the
        /// anchor window's corner. Absent from a server that does not own layouts.
        editor_relative: bool,
    },
    /// Display or reconfigure external window. The window should be displayed as a separate
    /// top-level window in the desktop environment, or something similar.
    #[allow(unused)]
    WindowExternalPosition {
        grid: u64,
    },
    /// Stop displaying the window. The window can be shown again later.
    WindowHide {
        grid: u64,
    },
    /// Close the window.
    WindowClose {
        grid: u64,
    },
    /// A layout request from Neovim, sent only to a UI that owns the layout
    /// (`ext_windows`). These are hints: the client decides what to do with them.
    WindowLayout(WindowLayoutRequest),
    /// Display messages on `grid`. It can be useful to draw a separator then [msgsep]. The builtin
    /// TUI draws a full line filled with `separator_character` ('fillchars' msgsep field) and
    /// `hl-MsgSeparator` highlight.
    ///
    /// When `ui-messages` is active, no message grid is used, and this event will not be sent.
    ///
    /// [msgsep]: https://neovim.io/doc/user/vim_diff.html#msgsep
    MessageSetPosition {
        grid: u64,
        /// The message grid will be displayed at this row of the default grid (grid=1), covering
        /// the full column width.
        row: u64,
        /// Indicates whether the message area has been scrolled to cover other grids.
        scrolled: bool,
        #[allow(unused)]
        separator_character: String,
        z_index: Option<u64>,
        comp_index: Option<u64>,
    },
    /// Indicates the range of buffer text displayed in the window, as well as the cursor position
    /// in the buffer. All positions are zero-based. `bottom_line` is set to one more than the line
    /// count of the buffer, if there are filler lines past the end. `scroll_delta` contains how
    /// much the top line of a window moved since `WindowViewport` was last emitted. It is intended
    /// to be used to implement smooth scrolling. For this purpose it only counts "virtual" or
    /// "displayed" lines, so folds only count as one line. When scrolling more than a full screen
    /// it is an approximate value.
    ///
    /// All updates, such as [`RedrawEvent::GridLine`], in a batch affects the new viewport,
    /// despite the fact that `WindowViewport` is received after the updates. Applications
    /// implementing, for example, smooth scrolling should take this into account and keep the grid
    /// separated from what's displayed on the screen and copy it to the viewport destination once
    /// win_viewport is received.
    WindowViewport {
        grid: u64,
        #[allow(unused)]
        window: u64,
        #[allow(unused)]
        top_line: f64,
        #[allow(unused)]
        bottom_line: f64,
        #[allow(unused)]
        current_line: f64,
        #[allow(unused)]
        current_column: f64,
        #[allow(unused)]
        line_count: Option<f64>,
        scroll_delta: Option<f64>,
    },
    /// Indicates the margins of a window grid which are _not_ part of the viewport as indicated by
    /// the [`RedrawEvent::WindowViewport`] event. This happens e.g. in the presence of ['winbar']
    /// and floating window borders.
    ///
    /// ['winbar']: https://neovim.io/doc/user/options.html#'winbar'
    WindowViewportMargins {
        grid: u64,
        top: u64,
        bottom: u64,
        left: u64,
        right: u64,
    },
    #[allow(unused)]
    CommandLineShow {
        content: StyledContent,
        position: u64,
        first_character: String,
        prompt: String,
        indent: u64,
        level: u64,
        /// Attribute the prompt is drawn with, when Neovim sends one.
        prompt_attribute: Option<u64>,
    },
    #[allow(unused)]
    CommandLinePosition {
        position: u64,
        level: u64,
    },
    #[allow(unused)]
    CommandLineSpecialCharacter {
        character: String,
        shift: bool,
        level: u64,
    },
    #[allow(unused)]
    CommandLineHide,
    #[allow(unused)]
    CommandLineBlockShow {
        lines: Vec<StyledContent>,
    },
    #[allow(unused)]
    CommandLineBlockAppend {
        line: StyledContent,
    },
    #[allow(unused)]
    CommandLineBlockHide,
    #[allow(unused)]
    MessageShow {
        kind: MessageKind,
        content: StyledContent,
        replace_last: bool,
        append: bool,
        /// Present when the message replaces one already showing under the same name.
        id: Option<MessageId>,
    },
    MessageClear,
    #[allow(unused)]
    MessageShowMode {
        content: StyledContent,
    },
    #[allow(unused)]
    MessageShowCommand {
        content: StyledContent,
    },
    #[allow(unused)]
    MessageRuler {
        content: StyledContent,
    },
    #[allow(unused)]
    MessageHistoryShow {
        /// `append` continues the line before, as it does for `msg_show`.
        entries: Vec<(MessageKind, StyledContent, bool)>,
    },
    Suspend,
    NeovimSessionStarted,
    StartupMessageUiRestored,
    NeovideSetRedraw(bool),
    /// The statusline of a window, as runs.
    ///
    /// Sent instead of drawn: the row is the client's under a client-owned layout, so the
    /// server builds the strip and says when, and the client puts it where it puts it.
    WinStatusline {
        window: u64,
        runs: Vec<StatuslineRun>,
    },
    /// What the separator column beside a window is drawn with.
    ///
    /// Both halves are window-local — `'fillchars'` and `'winhighlight'` — and neither is
    /// announced any other way: Neovim draws no column under a client-owned layout, so the
    /// client is told what it would have drawn it with, where it would have drawn it.
    WinSeparator {
        window: u64,
        attribute: u64,
        fill: String,
    },
    #[cfg(target_os = "macos")]
    ScrollbarWindow {
        window: u64,
        metadata: Option<ScrollbarWindowMetadata>,
    },
    NeovideIntroBannerAllowed(bool),
    /// A drag on one of the client's own separator strips. Not a server event: separators
    /// belong to the client, so they are what moves the boundary they draw.
    GutterDrag(GutterDrag),
    /// A tab held and dragged off its strip. Not a server event: the strip and the tabs on
    /// it belong to the client, so what is carried is drawn by the client too.
    TabDrag(TabDrag),
    /// The release that ends a press on one of the client's own tab strips.
    /// Not a server event: the strip and the tabs on it belong to the client.
    ///
    /// `from` is the cell the tab was pressed at, which is the tab that moved. `to` is the
    /// strip and cell the button was let go over, when that was a strip at all: the same
    /// group is a reorder, and another group in the same OS window is a move.
    ///
    /// `at` is where the button came up, in canvas cells, which is what says which group
    /// takes the tab when it was let go of over a pane rather than over its strip. A tab
    /// dropped on a pane joins that group, the same rule a drop from another OS window
    /// follows; dropping it back on its own pane moves nothing.
    TabRelease {
        window: u64,
        from: u64,
        to: Option<(u64, u64)>,
        at: GridPos<f32>,
    },
    /// Window `window` now shows `buffer`, from `win_buffer`.
    ///
    /// A tab is a buffer the window has shown, and Neovim has no such list: this is what
    /// makes a buffer a tab of that group, in the order the window went through them. The
    /// name, the mark and whether the buffer may be a tab at all come from `buf_tab`.
    WinBuffer {
        window: u64,
        buffer: u64,
    },
    /// The colours a tab strip is drawn with, from `tabline`.
    ///
    /// Each is the id of a highlight attribute the client was sent with `hl_attr_define`,
    /// so the strip is drawn without resolving `TabLine`, `TabLineSel` or `TabLineFill`.
    Tabline {
        /// A tab that is not the one its window shows.
        tab: u64,
        /// The tab its window shows.
        selected: u64,
        /// The rest of the strip.
        fill: u64,
    },
    /// What a tab for `buffer` is drawn from, from `buf_tab`.
    ///
    /// Sent when any of it changes, so nothing has to ask. A label [gone](TabLabel::gone)
    /// means the buffer was wiped and its tab goes with it.
    BufTab {
        buffer: u64,
        label: TabLabel,
    },
    /// The user asked for something on `window`'s tab strip, from `nvim_ui_tab_next()` and
    /// the rest. The strip is the client's, so the request is the client's to carry out.
    WinTab {
        window: u64,
        command: TabCommand,
    },
}

/// One step of a drag on a separator strip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GutterDrag {
    /// The pointer went down on the separator covering `cell`, in canvas cells.
    Press { cell: GridPos<u64> },
    /// The pointer is `columns`/`rows` cells from where it went down. Which of the two
    /// counts is the boundary's own axis, decided when the press found it.
    Move { columns: i64, rows: i64 },
    /// The pointer came up, or the drag was lost.
    Release,
}

/// A tab held and dragged, as the strip drew it.
///
/// What the drag carries is the tab's title, drawn as a small pill where the pointer is: the
/// strip and its tabs are the client's, so the feedback that one of them is being carried is
/// too. The pill lives on the canvas of the strip it was lifted from, and a pointer that
/// leaves that canvas pins it to the edge it left by — the release, not the pointer, is what
/// says where the tab goes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TabDrag {
    /// The pointer went down on `column` of the strip of editor window `window`, at `at`.
    ///
    /// Positions are in canvas cells and may be outside the canvas: it is where the pointer
    /// is, not where the pill ends up.
    Press { window: u64, column: u64, at: GridPos<f32> },
    /// The pointer moved to `at`, in canvas cells.
    Move { at: GridPos<f32> },
    /// The pointer came up, or the drag was lost.
    End,
}

/// Buffer identity and scrollbar eligibility reported for a Neovim window.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScrollbarWindowMetadata {
    pub buffer: u64,
    pub eligible: bool,
}

pub(crate) fn unpack_color(packed_color: u64) -> Color4f {
    let packed_color = packed_color as u32;
    let r = ((packed_color & 0x00ff_0000) >> 16) as f32;
    let g = ((packed_color & 0xff00) >> 8) as f32;
    let b = (packed_color & 0xff) as f32;
    Color4f { r: r / 255.0, g: g / 255.0, b: b / 255.0, a: 1.0 }
}

fn extract_values<const REQ: usize>(values: Vec<Value>) -> Result<[Value; REQ]> {
    if REQ > values.len() {
        Err(ParseError::Format(format!("{values:?}")))
    } else {
        let mut required_values = vec![Value::Nil; REQ];

        for (index, value) in values.into_iter().enumerate() {
            if index < REQ {
                required_values[index] = value;
            }
        }

        Ok(required_values.try_into().unwrap())
    }
}

fn extract_values_with_optional<const REQ: usize, const OPT: usize>(
    values: Vec<Value>,
) -> Result<([Value; REQ], [Option<Value>; OPT])> {
    if REQ > values.len() {
        Err(ParseError::Format(format!("{values:?}")))
    } else {
        let mut required_values = vec![Value::Nil; REQ];
        let mut optional_values = vec![None; OPT];

        for (index, value) in values.into_iter().enumerate() {
            if index < REQ {
                required_values[index] = value;
            } else if index - REQ < OPT {
                optional_values[index - REQ] = Some(value);
            }
        }

        Ok((required_values.try_into().unwrap(), optional_values.try_into().unwrap()))
    }
}

fn parse_array(array_value: Value) -> Result<Vec<Value>> {
    array_value.try_into().map_err(ParseError::Array)
}

fn parse_map(map_value: Value) -> Result<Vec<(Value, Value)>> {
    map_value.try_into().map_err(ParseError::Map)
}

fn parse_string(string_value: Value) -> Result<String> {
    match string_value {
        Value::String(s) => Ok(s.into_str().unwrap_or_else(|| String::from("\u{FFFD}"))),
        _ => Err(ParseError::String(string_value)),
    }
}

fn parse_u64(u64_value: Value) -> Result<u64> { u64_value.try_into().map_err(ParseError::U64) }

fn parse_handle_u64(value: Value) -> Result<u64> {
    match value {
        Value::Ext(_, data) => {
            let mut cursor = Cursor::new(data);
            let inner =
                read_value(&mut cursor).map_err(|_| ParseError::Format("invalid handle".into()))?;
            parse_u64(inner)
        }
        other => parse_u64(other),
    }
}

fn parse_i64(i64_value: Value) -> Result<i64> { i64_value.try_into().map_err(ParseError::I64) }

fn parse_f64(f64_value: Value) -> Result<f64> { f64_value.try_into().map_err(ParseError::F64) }

fn parse_bool(bool_value: Value) -> Result<bool> { bool_value.try_into().map_err(ParseError::Bool) }

fn parse_set_title(set_title_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [title] = extract_values(set_title_arguments)?;

    Ok(RedrawEvent::SetTitle { title: parse_string(title)? })
}

fn parse_restart(arguments: Vec<Value>) -> Result<RedrawEvent> {
    RestartDetails::from_values(arguments).map(|details| RedrawEvent::Restart { details })
}

fn parse_connect(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let address = arguments
        .into_iter()
        .next()
        .ok_or_else(|| ParseError::Format("connect event missing address".to_owned()))?;
    Ok(RedrawEvent::Connect { address: parse_string(address)? })
}

fn parse_mode_info_set(mode_info_set_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [_cursor_style_enabled, mode_info] = extract_values(mode_info_set_arguments)?;

    let mode_info_values = parse_array(mode_info)?;
    let mut cursor_modes = Vec::with_capacity(mode_info_values.len());

    for mode_info_value in mode_info_values {
        let info_map = parse_map(mode_info_value)?;
        let mut mode_info = CursorMode::default();

        for (name, value) in info_map {
            match parse_string(name)?.as_str() {
                "cursor_shape" => {
                    mode_info.shape = CursorShape::from_type_name(&parse_string(value)?);
                }
                "cell_percentage" => {
                    mode_info.cell_percentage = Some(parse_u64(value)? as f32 / 100.0);
                }
                "blinkwait" => {
                    mode_info.blinkwait = Some(parse_u64(value)?);
                }
                "blinkon" => {
                    mode_info.blinkon = Some(parse_u64(value)?);
                }
                "blinkoff" => {
                    mode_info.blinkoff = Some(parse_u64(value)?);
                }
                "attr_id" => {
                    mode_info.style_id = Some(parse_u64(value)?);
                }
                _ => {}
            }
        }

        cursor_modes.push(mode_info);
    }

    Ok(RedrawEvent::ModeInfoSet { cursor_modes })
}

fn parse_option_set(option_set_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [name, value] = extract_values(option_set_arguments)?;

    let name = parse_string(name)?;

    Ok(RedrawEvent::OptionSet {
        gui_option: match name.as_str() {
            "arabicshape" => GuiOption::ArabicShape(parse_bool(value)?),
            "ambiwidth" => GuiOption::AmbiWidth(parse_string(value)?),
            "emoji" => GuiOption::Emoji(parse_bool(value)?),
            "guifont" => GuiOption::GuiFont(parse_string(value)?),
            "guifontset" => GuiOption::GuiFontSet(parse_string(value)?),
            "guifontwide" => GuiOption::GuiFontWide(parse_string(value)?),
            "linespace" => GuiOption::LineSpace(parse_f64(value)?),
            "pumblend" => GuiOption::Pumblend(parse_u64(value)?),
            "showtabline" => GuiOption::ShowTabLine(parse_u64(value)?),
            "termguicolors" => GuiOption::TermGuiColors(parse_bool(value)?),
            _ => GuiOption::Unknown(name, value),
        },
    })
}

fn parse_mode_change(mode_change_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [mode, mode_index] = extract_values(mode_change_arguments)?;
    let mode_name = parse_string(mode)?;

    Ok(RedrawEvent::ModeChange {
        mode: match mode_name.as_str() {
            "normal" => EditorMode::Normal,
            "insert" => EditorMode::Insert,
            "visual" => EditorMode::Visual,
            "replace" => EditorMode::Replace,
            "cmdline_normal" | "cmdline_insert" | "cmdline_replace" => EditorMode::CmdLine,
            _ => EditorMode::Unknown(mode_name),
        },
        mode_index: parse_u64(mode_index)?,
    })
}

fn parse_grid_resize(grid_resize_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid_id, width, height] = extract_values(grid_resize_arguments)?;

    Ok(RedrawEvent::Resize {
        grid: parse_u64(grid_id)?,
        width: parse_u64(width)?,
        height: parse_u64(height)?,
    })
}

fn parse_default_colors(default_colors_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [foreground, background, special, _term_foreground, _term_background] =
        extract_values(default_colors_arguments)?;

    Ok(RedrawEvent::DefaultColorsSet {
        colors: Colors {
            foreground: Some(unpack_color(parse_u64(foreground)?)),
            background: Some(unpack_color(parse_u64(background)?)),
            special: Some(unpack_color(parse_u64(special)?)),
        },
    })
}

fn parse_style(style_map: Value, _info_array: Value) -> Result<Style> {
    let attributes = parse_map(style_map)?;

    let mut style = Style::new(Colors::new(None, None, None));

    for attribute in attributes {
        if let (Value::String(name), value) = attribute {
            match (name.as_str().unwrap(), value) {
                ("foreground", Value::Integer(packed_color)) => {
                    style.colors.foreground = Some(unpack_color(packed_color.as_u64().unwrap()))
                }
                ("background", Value::Integer(packed_color)) => {
                    style.colors.background = Some(unpack_color(packed_color.as_u64().unwrap()))
                }
                ("special", Value::Integer(packed_color)) => {
                    style.colors.special = Some(unpack_color(packed_color.as_u64().unwrap()))
                }
                ("reverse", Value::Boolean(reverse)) => style.reverse = reverse,
                ("italic", Value::Boolean(italic)) => style.italic = italic,
                ("bold", Value::Boolean(bold)) => style.bold = bold,
                ("strikethrough", Value::Boolean(strikethrough)) => {
                    style.strikethrough = strikethrough
                }
                ("blend", Value::Integer(blend)) => style.blend = blend.as_u64().unwrap() as u8,

                ("underline", Value::Boolean(true)) => {
                    style.underline = Some(UnderlineStyle::Underline)
                }
                ("undercurl", Value::Boolean(true)) => {
                    style.underline = Some(UnderlineStyle::UnderCurl)
                }
                ("underdotted" | "underdot", Value::Boolean(true)) => {
                    style.underline = Some(UnderlineStyle::UnderDot)
                }
                ("underdashed" | "underdash", Value::Boolean(true)) => {
                    style.underline = Some(UnderlineStyle::UnderDash)
                }
                ("underdouble" | "underlineline", Value::Boolean(true)) => {
                    style.underline = Some(UnderlineStyle::UnderDouble)
                }

                _ => debug!("Ignored style attribute: {name}"),
            }
        } else {
            debug!("Invalid attribute format");
        }
    }

    Ok(style)
}

fn parse_hl_name(infos: Value) -> Option<String> {
    fn take_names(values: Vec<(Value, Value)>, names: &mut Vec<String>) {
        let possible_keys = ["hi_name", "ui_name", "name", "link"];
        for (key, value) in values {
            let Some(key) = key.as_str() else { continue };
            if !possible_keys.contains(&key) {
                continue;
            }
            if let Some(name) = value.as_str() {
                names.push(name.to_string());
            }
        }
    }

    let mut names: Vec<String> = Vec::new();
    match infos {
        Value::Map(values) => take_names(values, &mut names),
        Value::Array(values) => {
            for value in values {
                if let Value::Map(v) = value {
                    take_names(v, &mut names);
                }
            }
        }
        _ => {}
    }

    if let Some(name) = names.iter().find(|name| name.starts_with("MatchParen")) {
        return Some(name.clone());
    }

    names.into_iter().next()
}

fn parse_hl_attr_define(hl_attr_define_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [id, attributes, _terminal_attributes, infos] = extract_values(hl_attr_define_arguments)?;

    let style = parse_style(attributes, infos.clone())?;
    Ok(RedrawEvent::HighlightAttributesDefine {
        id: parse_u64(id)?,
        style,
        name: parse_hl_name(infos),
    })
}

fn parse_hl_group_set(hl_group_set_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [name, id] = extract_values(hl_group_set_arguments)?;

    Ok(RedrawEvent::HighlightGroupSet { name: parse_string(name)?, id: parse_u64(id)? })
}

fn parse_grid_line_cell(grid_line_cell: Value) -> Result<GridLineCell> {
    fn take_value(val: &mut Value) -> Value { std::mem::replace(val, Value::Nil) }

    let mut cell_contents = parse_array(grid_line_cell)?;

    let text_value = cell_contents
        .first_mut()
        .map(take_value)
        .ok_or_else(|| ParseError::Format(format!("{cell_contents:?}")))?;

    let highlight_id = cell_contents.get_mut(1).map(take_value).map(parse_u64).transpose()?;
    let repeat = cell_contents.get_mut(2).map(take_value).map(parse_u64).transpose()?;

    Ok(GridLineCell { text: parse_string(text_value)?, highlight_id, repeat })
}

fn parse_grid_line(grid_line_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid_id, row, column_start, cells] = extract_values(grid_line_arguments)?;

    Ok(RedrawEvent::GridLine {
        grid: parse_u64(grid_id)?,
        row: parse_u64(row)?,
        column_start: parse_u64(column_start)?,
        cells: parse_array(cells)?
            .into_iter()
            .map(parse_grid_line_cell)
            .collect::<Result<Vec<GridLineCell>>>()?,
    })
}

fn parse_grid_highlight(grid_highlight_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid_id, row, column_start, column_end, highlight_id] =
        extract_values(grid_highlight_arguments)?;
    let validate = |v, field| {
        (if v < 0 {
            warn!("Negative grid highlight {field} received from Neovim {v}");
            0
        } else {
            v
        }) as u64
    };

    let grid = parse_u64(grid_id)?;
    let row = validate(parse_i64(row)?, "row");
    let column_start = validate(parse_i64(column_start)?, "column_start");
    let column_end = validate(parse_i64(column_end)?, "column_end");
    let highlight_id = validate(parse_i64(highlight_id)?, "highlight_id");

    Ok(RedrawEvent::GridHighlight { grid, row, column_start, column_end, highlight_id })
}

fn parse_grid_clear(grid_clear_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid_id] = extract_values(grid_clear_arguments)?;

    Ok(RedrawEvent::Clear { grid: parse_u64(grid_id)? })
}

fn parse_grid_destroy(grid_destroy_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid_id] = extract_values(grid_destroy_arguments)?;

    Ok(RedrawEvent::Destroy { grid: parse_u64(grid_id)? })
}

fn parse_grid_cursor_goto(cursor_goto_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid_id, row, column] = extract_values(cursor_goto_arguments)?;
    let validate = |v, field| {
        (if v < 0 {
            warn!("Negative cursor {field} received from Neovim {v}");
            0
        } else {
            v
        }) as u64
    };
    let grid = parse_u64(grid_id)?;
    let row = validate(parse_i64(row)?, "row");
    let column = validate(parse_i64(column)?, "column");

    Ok(RedrawEvent::CursorGoto { grid, row, column })
}

fn parse_grid_scroll(grid_scroll_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid_id, top, bottom, left, right, rows, columns] = extract_values(grid_scroll_arguments)?;
    Ok(RedrawEvent::Scroll {
        grid: parse_u64(grid_id)?,
        top: parse_u64(top)?,
        bottom: parse_u64(bottom)?,
        left: parse_u64(left)?,
        right: parse_u64(right)?,
        rows: parse_i64(rows)?,
        columns: parse_i64(columns)?,
    })
}

fn parse_win_split(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid1, win1, grid2, win2, flags, canvas] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::Split {
        grid1: parse_u64(grid1)?,
        win1: parse_handle_u64(win1)?,
        grid2: parse_u64(grid2)?,
        win2: parse_handle_u64(win2)?,
        flags: parse_u64(flags)?,
        canvas: parse_u64(canvas)?,
    }))
}

fn parse_win_resize(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid, window, width, height] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::Resize {
        grid: parse_u64(grid)?,
        window: parse_handle_u64(window)?,
        width: parse_u64(width)?,
        height: parse_u64(height)?,
    }))
}

fn parse_win_resize_equal(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::ResizeEqual))
}

fn parse_win_move(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid, window, flags] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::Move {
        grid: parse_u64(grid)?,
        window: parse_handle_u64(window)?,
        flags: parse_u64(flags)?,
    }))
}

fn parse_win_exchange(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid, window, count] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::Exchange {
        grid: parse_u64(grid)?,
        window: parse_handle_u64(window)?,
        count: parse_u64(count)?,
    }))
}

fn parse_win_rotate(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid, window, direction, count] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::Rotate {
        grid: parse_u64(grid)?,
        window: parse_handle_u64(window)?,
        direction: parse_u64(direction)?,
        count: parse_u64(count)?,
    }))
}

fn parse_win_move_cursor(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [direction, count] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::MoveCursor {
        direction: parse_u64(direction)?,
        count: parse_u64(count)?,
    }))
}

fn parse_win_layout_reset(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [tabpage] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::LayoutReset {
        tabpage: parse_handle_u64(tabpage)?,
    }))
}

fn parse_tabpage_close(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [tabpage] = extract_values(arguments)?;
    Ok(RedrawEvent::WindowLayout(WindowLayoutRequest::TabpageClose {
        tabpage: parse_handle_u64(tabpage)?,
    }))
}

fn parse_win_statusline(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [window, runs] = extract_values(arguments)?;
    let runs = parse_array(runs)?
        .into_iter()
        .map(|run| {
            // A run is `[attr, text, group]`. The group is the highlight id the text was
            // drawn in, which nothing needs: the attribute already says how to draw it.
            let [attribute, text] = extract_values(parse_array(run)?)?;
            Ok(StatuslineRun { attribute: parse_u64(attribute)?, text: parse_string(text)? })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(RedrawEvent::WinStatusline { window: parse_handle_u64(window)?, runs })
}

fn parse_win_separator(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [window, attribute, fill] = extract_values(arguments)?;

    Ok(RedrawEvent::WinSeparator {
        window: parse_handle_u64(window)?,
        attribute: parse_u64(attribute)?,
        fill: parse_string(fill)?,
    })
}

fn parse_win_buffer(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [window, buffer] = extract_values(arguments)?;

    Ok(RedrawEvent::WinBuffer {
        window: parse_handle_u64(window)?,
        buffer: parse_handle_u64(buffer)?,
    })
}

fn parse_tabline(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [tab, selected, fill] = extract_values(arguments)?;

    Ok(RedrawEvent::Tabline {
        tab: parse_u64(tab)?,
        selected: parse_u64(selected)?,
        fill: parse_u64(fill)?,
    })
}

fn parse_buf_tab(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [buffer, name, tab, modified] = extract_values(arguments)?;

    Ok(RedrawEvent::BufTab {
        buffer: parse_handle_u64(buffer)?,
        label: TabLabel {
            name: parse_string(name)?,
            tab: parse_bool(tab)?,
            modified: parse_bool(modified)?,
        },
    })
}

/// The action a `win_tab` request carries, as the client understands it.
///
/// An action this client does not know is not a reason to fail the batch: a newer Nvim may
/// name something it has never heard of, and the strip is still drawn from what did arrive.
fn parse_tab_command(action: &str, position: u64) -> Result<TabCommand> {
    match action {
        "next" => Ok(TabCommand::Next),
        "previous" => Ok(TabCommand::Previous),
        "select" => Ok(TabCommand::Select(position)),
        "close" => Ok(TabCommand::Close),
        "detach" => Ok(TabCommand::Detach),
        "move-next-window" => Ok(TabCommand::Move { canvas: false, forward: true }),
        "move-previous-window" => Ok(TabCommand::Move { canvas: false, forward: false }),
        "move-next-canvas" => Ok(TabCommand::Move { canvas: true, forward: true }),
        "move-previous-canvas" => Ok(TabCommand::Move { canvas: true, forward: false }),
        other => Err(ParseError::Format(format!("unknown tab action: {other}"))),
    }
}

fn parse_win_tab(arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [window, action, position] = extract_values(arguments)?;

    Ok(RedrawEvent::WinTab {
        window: parse_handle_u64(window)?,
        command: parse_tab_command(&parse_string(action)?, parse_u64(position)?)?,
    })
}

fn parse_win_pos(win_pos_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid, window, start_row, start_column, width, height] = extract_values(win_pos_arguments)?;

    Ok(RedrawEvent::WindowPosition {
        grid: parse_u64(grid)?,
        window: parse_handle_u64(window)?,
        start_row: parse_u64(start_row)?,
        start_column: parse_u64(start_column)?,
        width: parse_u64(width)?,
        height: parse_u64(height)?,
    })
}

fn parse_window_anchor(value: Value) -> Result<WindowAnchor> {
    let value_str = parse_string(value)?;
    match value_str.as_str() {
        "NW" => Ok(WindowAnchor::NorthWest),
        "NE" => Ok(WindowAnchor::NorthEast),
        "SW" => Ok(WindowAnchor::SouthWest),
        "SE" => Ok(WindowAnchor::SouthEast),
        _ => Err(ParseError::WindowAnchor(value_str.into())),
    }
}

fn parse_win_float_pos(win_float_pos_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let (
        [grid, _window, anchor, anchor_grid, anchor_row, anchor_column, mouse_enabled, z_index],
        [comp_index, screen_row, screen_col, editor_relative],
    ) = extract_values_with_optional(win_float_pos_arguments)?;

    Ok(RedrawEvent::WindowFloatPosition {
        grid: parse_u64(grid)?,
        anchor: parse_window_anchor(anchor)?,
        anchor_grid: parse_u64(anchor_grid)?,
        anchor_row: parse_f64(anchor_row)?,
        anchor_column: parse_f64(anchor_column)?,
        mouse_enabled: parse_bool(mouse_enabled)?,
        z_index: parse_u64(z_index)?,
        comp_index: comp_index.map(parse_u64).transpose()?,
        screen_row: screen_row.map(parse_u64).transpose()?,
        screen_col: screen_col.map(parse_u64).transpose()?,
        editor_relative: editor_relative.map(parse_bool).transpose()?.unwrap_or(false),
    })
}

fn parse_win_external_pos(win_external_pos_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid, _window] = extract_values(win_external_pos_arguments)?;

    Ok(RedrawEvent::WindowExternalPosition { grid: parse_u64(grid)? })
}

fn parse_win_hide(win_hide_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid] = extract_values(win_hide_arguments)?;

    Ok(RedrawEvent::WindowHide { grid: parse_u64(grid)? })
}

fn parse_win_close(win_close_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid] = extract_values(win_close_arguments)?;

    Ok(RedrawEvent::WindowClose { grid: parse_u64(grid)? })
}

fn parse_msg_set_pos(msg_set_pos_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let ([grid, row, scrolled, separator_character], [z_index, comp_index]) =
        extract_values_with_optional(msg_set_pos_arguments)?;

    Ok(RedrawEvent::MessageSetPosition {
        grid: parse_u64(grid)?,
        row: parse_u64(row)?,
        scrolled: parse_bool(scrolled)?,
        separator_character: parse_string(separator_character)?,
        z_index: z_index.map(parse_u64).transpose()?,
        comp_index: comp_index.map(parse_u64).transpose()?,
    })
}

fn parse_win_viewport(win_viewport_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let (
        [grid, window, top_line, bottom_line, current_line, current_column],
        [line_count, scroll_delta],
    ) = extract_values_with_optional(win_viewport_arguments)?;

    Ok(RedrawEvent::WindowViewport {
        grid: parse_u64(grid)?,
        window: parse_handle_u64(window)?,
        top_line: parse_f64(top_line)?,
        bottom_line: parse_f64(bottom_line)?,
        current_line: parse_f64(current_line)?,
        current_column: parse_f64(current_column)?,
        line_count: line_count.map(parse_f64).transpose()?,
        scroll_delta: scroll_delta.map(parse_f64).transpose()?,
    })
}

fn parse_win_viewport_margins(win_viewport_margins_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [grid, _window, top, bottom, left, right] = extract_values(win_viewport_margins_arguments)?;

    Ok(RedrawEvent::WindowViewportMargins {
        grid: parse_u64(grid)?,
        top: parse_u64(top)?,
        bottom: parse_u64(bottom)?,
        left: parse_u64(left)?,
        right: parse_u64(right)?,
    })
}

fn parse_styled_content(line: Value) -> Result<StyledContent> {
    parse_array(line)?
        .into_iter()
        .map(|tuple| {
            let [style_id, text] = extract_values(parse_array(tuple)?)?;

            Ok((parse_u64(style_id)?, parse_string(text)?))
        })
        .collect()
}

fn parse_cmdline_show(cmdline_show_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let (required, [prompt_attribute]) =
        extract_values_with_optional::<6, 1>(cmdline_show_arguments)?;
    let [content, position, first_character, prompt, indent, level] = required;

    Ok(RedrawEvent::CommandLineShow {
        content: parse_styled_content(content)?,
        position: parse_u64(position)?,
        first_character: parse_string(first_character)?,
        prompt: parse_string(prompt)?,
        indent: parse_u64(indent)?,
        level: parse_u64(level)?,
        // `hl_id` was added after the rest of the event, and is -1 when there is no
        // prompt to draw.
        prompt_attribute: prompt_attribute
            .map(parse_i64)
            .transpose()?
            .filter(|id| *id >= 0)
            .map(|id| id as u64),
    })
}

fn parse_cmdline_pos(cmdline_pos_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [position, level] = extract_values(cmdline_pos_arguments)?;

    Ok(RedrawEvent::CommandLinePosition {
        position: parse_u64(position)?,
        level: parse_u64(level)?,
    })
}

fn parse_cmdline_special_char(cmdline_special_char_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [character, shift, level] = extract_values(cmdline_special_char_arguments)?;

    Ok(RedrawEvent::CommandLineSpecialCharacter {
        character: parse_string(character)?,
        shift: parse_bool(shift)?,
        level: parse_u64(level)?,
    })
}

fn parse_cmdline_block_show(cmdline_block_show_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [lines] = extract_values(cmdline_block_show_arguments)?;

    Ok(RedrawEvent::CommandLineBlockShow {
        lines: parse_array(lines)?.into_iter().map(parse_styled_content).collect::<Result<_>>()?,
    })
}

fn parse_cmdline_block_append(cmdline_block_append_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [line] = extract_values(cmdline_block_append_arguments)?;

    Ok(RedrawEvent::CommandLineBlockAppend { line: parse_styled_content(line)? })
}

fn parse_msg_show(msg_show_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let ([kind, content, replace_last], [_history, append, id, _trigger]) =
        extract_values_with_optional(msg_show_arguments)?;

    Ok(RedrawEvent::MessageShow {
        kind: MessageKind::parse(&parse_string(kind)?),
        content: parse_styled_content(content)?,
        replace_last: parse_bool(replace_last)?,
        append: append.map(parse_bool).transpose()?.unwrap_or(false),
        id: id.and_then(parse_message_id),
    })
}

/// The name a message updates itself under, or `None` when it has none worth having.
fn parse_message_id(id: Value) -> Option<MessageId> {
    match id {
        Value::Integer(id) => Some(MessageId::Integer(id.as_i64()?)),
        Value::String(id) => Some(MessageId::Text(id.into_str()?)),
        _ => None,
    }
}

fn parse_msg_showmode(msg_showmode_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [content] = extract_values(msg_showmode_arguments)?;

    Ok(RedrawEvent::MessageShowMode { content: parse_styled_content(content)? })
}

fn parse_msg_showcmd(msg_showcmd_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [content] = extract_values(msg_showcmd_arguments)?;

    Ok(RedrawEvent::MessageShowCommand { content: parse_styled_content(content)? })
}

fn parse_msg_ruler(msg_ruler_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [content] = extract_values(msg_ruler_arguments)?;

    Ok(RedrawEvent::MessageRuler { content: parse_styled_content(content)? })
}

fn parse_msg_history_entry(entry: Value) -> Result<(MessageKind, StyledContent, bool)> {
    let ([kind, content], [append]) = extract_values_with_optional(parse_array(entry)?)?;

    Ok((
        MessageKind::parse(&parse_string(kind)?),
        parse_styled_content(content)?,
        append.map(parse_bool).transpose()?.unwrap_or(false),
    ))
}

fn parse_msg_history_show(msg_history_show_arguments: Vec<Value>) -> Result<RedrawEvent> {
    let [entries] = extract_values(msg_history_show_arguments)?;

    Ok(RedrawEvent::MessageHistoryShow {
        entries: parse_array(entries)?
            .into_iter()
            .map(parse_msg_history_entry)
            .collect::<Result<_>>()?,
    })
}

pub fn parse_redraw_event(event_value: Value) -> Result<Vec<RedrawEvent>> {
    let mut event_contents = parse_array(event_value)?.into_iter();
    let event_name = event_contents
        .next()
        .ok_or_else(|| ParseError::Format(format!("{event_contents:?}")))
        .and_then(parse_string)?;

    let events = event_contents;
    let mut parsed_events = Vec::with_capacity(events.len());

    for event in events {
        let event_parameters = parse_array(event)?;
        let event_parameters_copy = event_parameters.clone();
        let possible_parsed_event = match event_name.as_str() {
            "set_title" => Some(parse_set_title(event_parameters)),
            "restart" => Some(parse_restart(event_parameters)),
            "connect" => Some(parse_connect(event_parameters)),
            "set_icon" => None, // Ignore set icon for now
            "mode_info_set" => Some(parse_mode_info_set(event_parameters)),
            "option_set" => Some(parse_option_set(event_parameters)),
            "mode_change" => Some(parse_mode_change(event_parameters)),
            "mouse_on" => Some(Ok(RedrawEvent::MouseOn)),
            "mouse_off" => Some(Ok(RedrawEvent::MouseOff)),
            "busy_start" => Some(Ok(RedrawEvent::BusyStart)),
            "busy_stop" => Some(Ok(RedrawEvent::BusyStop)),
            "flush" => Some(Ok(RedrawEvent::Flush)),
            "grid_resize" => Some(parse_grid_resize(event_parameters)),
            "default_colors_set" => Some(parse_default_colors(event_parameters)),
            "hl_attr_define" => Some(parse_hl_attr_define(event_parameters)),
            "hl_group_set" => Some(parse_hl_group_set(event_parameters)),
            "grid_line" => Some(parse_grid_line(event_parameters)),
            "grid_highlight" => Some(parse_grid_highlight(event_parameters)),
            "grid_clear" => Some(parse_grid_clear(event_parameters)),
            "grid_destroy" => Some(parse_grid_destroy(event_parameters)),
            "grid_cursor_goto" => Some(parse_grid_cursor_goto(event_parameters)),
            "grid_scroll" => Some(parse_grid_scroll(event_parameters)),
            "win_pos" => Some(parse_win_pos(event_parameters)),
            "win_float_pos" => Some(parse_win_float_pos(event_parameters)),
            "win_external_pos" => Some(parse_win_external_pos(event_parameters)),
            "win_hide" => Some(parse_win_hide(event_parameters)),
            "win_close" => Some(parse_win_close(event_parameters)),
            "msg_set_pos" => Some(parse_msg_set_pos(event_parameters)),
            "win_split" => Some(parse_win_split(event_parameters)),
            "win_resize" => Some(parse_win_resize(event_parameters)),
            "win_resize_equal" => Some(parse_win_resize_equal(event_parameters)),
            "win_move" => Some(parse_win_move(event_parameters)),
            "win_exchange" => Some(parse_win_exchange(event_parameters)),
            "win_rotate" => Some(parse_win_rotate(event_parameters)),
            "win_move_cursor" => Some(parse_win_move_cursor(event_parameters)),
            "win_layout_reset" => Some(parse_win_layout_reset(event_parameters)),
            "tabpage_close" => Some(parse_tabpage_close(event_parameters)),
            "win_statusline" => Some(parse_win_statusline(event_parameters)),
            "win_separator" => Some(parse_win_separator(event_parameters)),
            "win_buffer" => Some(parse_win_buffer(event_parameters)),
            "tabline" => Some(parse_tabline(event_parameters)),
            "buf_tab" => Some(parse_buf_tab(event_parameters)),
            "win_tab" => Some(parse_win_tab(event_parameters)),
            "win_viewport" => Some(parse_win_viewport(event_parameters)),
            "win_viewport_margins" => Some(parse_win_viewport_margins(event_parameters)),
            "cmdline_show" => Some(parse_cmdline_show(event_parameters)),
            "cmdline_pos" => Some(parse_cmdline_pos(event_parameters)),
            "cmdline_special_char" => Some(parse_cmdline_special_char(event_parameters)),
            "cmdline_hide" => Some(Ok(RedrawEvent::CommandLineHide)),
            "cmdline_block_show" => Some(parse_cmdline_block_show(event_parameters)),
            "cmdline_block_append" => Some(parse_cmdline_block_append(event_parameters)),
            "cmdline_block_hide" => Some(Ok(RedrawEvent::CommandLineBlockHide)),
            "msg_show" => Some(parse_msg_show(event_parameters)),
            "msg_clear" => Some(Ok(RedrawEvent::MessageClear)),
            "msg_showmode" => Some(parse_msg_showmode(event_parameters)),
            "msg_showcmd" => Some(parse_msg_showcmd(event_parameters)),
            "msg_ruler" => Some(parse_msg_ruler(event_parameters)),
            "msg_history_show" => Some(parse_msg_history_show(event_parameters)),
            "suspend" => Some(Ok(RedrawEvent::Suspend)),
            _ => None,
        };

        if let Some(parsed_event) = possible_parsed_event {
            if let Ok(parsed_event) = parsed_event {
                parsed_events.push(parsed_event);
            } else {
                let parser_error = parsed_event.unwrap_err();
                let error = ParseError::Format(format!(
                    "for event '{event_name}' - {event_parameters_copy:?} - {parser_error}"
                ));
                return Err(error);
            }
        }
    }

    Ok(parsed_events)
}

fn parse_map_field<'a>(map: &'a [(Value, Value)], key: &str) -> Option<&'a Value> {
    map.iter().find_map(|(name, value)| (name.as_str() == Some(key)).then_some(value))
}

fn parse_progress_id(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(ToOwned::to_owned)
        .or_else(|| value.as_i64().map(|value| value.to_string()))
        .or_else(|| value.as_u64().map(|value| value.to_string()))
}

fn parse_progress_string(value: &Value) -> Option<String> { value.as_str().map(ToOwned::to_owned) }

fn parse_progress_percent(value: &Value) -> Option<f32> {
    value
        .as_f64()
        .map(|value| value as f32)
        .or_else(|| value.as_i64().map(|value| value as f32))
        .or_else(|| value.as_u64().map(|value| value as f32))
}

pub fn parse_progress_bar_event(value: Option<&Value>) -> Option<UserEvent> {
    let map = value.filter(|v| matches!(v, Value::Map(_)))?.as_map()?;
    let update = ProgressBarUpdate {
        id: parse_map_field(map, "id").and_then(parse_progress_id),
        source: parse_map_field(map, "source").and_then(parse_progress_string),
        status: parse_map_field(map, "status").and_then(parse_progress_string),
        percent: parse_map_field(map, "percent").and_then(parse_progress_percent),
    };

    Some(UserEvent::ShowProgressBar { update })
}

#[cfg(test)]
mod tests {
    use rmpv::Value;

    use super::MessageKind;
    use super::RedrawEvent;
    use super::StatuslineRun;
    use super::TabCommand;
    use super::TabLabel;
    use super::WindowLayoutRequest;
    use super::parse_msg_show;
    use super::parse_redraw_event;

    fn layout_event(name: &str, args: Vec<Value>) -> Vec<RedrawEvent> {
        parse_redraw_event(Value::Array(vec![Value::from(name), Value::Array(args)])).unwrap()
    }

    #[test]
    fn parses_window_layout_requests() {
        assert!(matches!(
            layout_event(
                "win_split",
                vec![
                    Value::from(3),
                    Value::from(1001),
                    Value::from(4),
                    Value::from(1002),
                    Value::from(3),
                    Value::from(7),
                ]
            )
            .as_slice(),
            [RedrawEvent::WindowLayout(WindowLayoutRequest::Split {
                grid1: 3,
                win1: 1001,
                grid2: 4,
                win2: 1002,
                flags: 3,
                canvas: 7,
            })]
        ));

        assert!(matches!(
            layout_event(
                "win_resize",
                vec![Value::from(3), Value::from(1001), Value::from(30), Value::from(20)]
            )
            .as_slice(),
            [RedrawEvent::WindowLayout(WindowLayoutRequest::Resize {
                grid: 3,
                window: 1001,
                width: 30,
                height: 20,
            })]
        ));

        assert!(matches!(
            layout_event("win_resize_equal", vec![]).as_slice(),
            [RedrawEvent::WindowLayout(WindowLayoutRequest::ResizeEqual)]
        ));

        assert!(matches!(
            layout_event("win_move", vec![Value::from(3), Value::from(1001), Value::from(2)])
                .as_slice(),
            [RedrawEvent::WindowLayout(WindowLayoutRequest::Move {
                grid: 3,
                window: 1001,
                flags: 2,
            })]
        ));

        assert!(matches!(
            layout_event("win_move_cursor", vec![Value::from(3), Value::from(1)]).as_slice(),
            [RedrawEvent::WindowLayout(WindowLayoutRequest::MoveCursor { direction: 3, count: 1 })]
        ));

        assert!(matches!(
            layout_event("win_layout_reset", vec![Value::from(2)]).as_slice(),
            [RedrawEvent::WindowLayout(WindowLayoutRequest::LayoutReset { tabpage: 2 })]
        ));

        assert!(matches!(
            layout_event("tabpage_close", vec![Value::from(2)]).as_slice(),
            [RedrawEvent::WindowLayout(WindowLayoutRequest::TabpageClose { tabpage: 2 })]
        ));
    }

    #[test]
    fn parses_what_a_separator_column_is_drawn_with() {
        assert!(matches!(
            layout_event(
                "win_separator",
                vec![Value::from(1001), Value::from(7), Value::from("\u{2551}")]
            )
            .as_slice(),
            [RedrawEvent::WinSeparator { window: 1001, attribute: 7, fill }]
                if fill == "\u{2551}"
        ));
    }

    #[test]
    fn parses_a_strip_request() {
        // The strip is the client's, so the request names what the user asked for and leaves
        // the carrying out here: every action Nvim can name has to arrive as the gesture it
        // stands for, or a bound key would do nothing.
        let request = |action: &str, position: u64| {
            layout_event(
                "win_tab",
                vec![Value::from(1001), Value::from(action), Value::from(position)],
            )
        };
        for (action, command) in [
            ("next", TabCommand::Next),
            ("previous", TabCommand::Previous),
            ("select", TabCommand::Select(3)),
            ("close", TabCommand::Close),
            ("detach", TabCommand::Detach),
            ("move-next-window", TabCommand::Move { canvas: false, forward: true }),
            ("move-previous-window", TabCommand::Move { canvas: false, forward: false }),
            ("move-next-canvas", TabCommand::Move { canvas: true, forward: true }),
            ("move-previous-canvas", TabCommand::Move { canvas: true, forward: false }),
        ] {
            assert!(
                matches!(request(action, 3).as_slice(), [RedrawEvent::WinTab { window: 1001, command: got }] if got == &command),
                "action {action} did not arrive as {command:?}"
            );
        }
    }

    #[test]
    fn parses_which_buffer_a_window_shows() {
        assert!(matches!(
            layout_event("win_buffer", vec![Value::from(1001), Value::from(3)]).as_slice(),
            [RedrawEvent::WinBuffer { window: 1001, buffer: 3 }]
        ));
    }

    #[test]
    fn parses_the_colours_a_tab_strip_is_drawn_with() {
        assert!(matches!(
            layout_event("tabline", vec![Value::from(4), Value::from(5), Value::from(6)])
                .as_slice(),
            [RedrawEvent::Tabline { tab: 4, selected: 5, fill: 6 }]
        ));
    }

    #[test]
    fn parses_what_a_tab_is_drawn_from() {
        assert!(matches!(
            layout_event(
                "buf_tab",
                vec![Value::from(1002), Value::from("main.py"), Value::from(true), Value::from(true)]
            )
            .as_slice(),
            [RedrawEvent::BufTab { buffer: 1002, label }]
                if label == &TabLabel {
                    name: "main.py".to_string(),
                    tab: true,
                    modified: true,
                }
        ));
    }

    #[test]
    fn a_buffer_with_no_name_and_no_tab_is_gone() {
        // A wiped buffer is announced once, with nothing to draw, because it is not in the
        // buffer list any more and nothing else would take its tab off the strip.
        assert!(matches!(
            layout_event(
                "buf_tab",
                vec![Value::from(1002), Value::from(""), Value::from(false), Value::from(false)]
            )
            .as_slice(),
            [RedrawEvent::BufTab { label, .. }] if label.gone()
        ));
        // An unnamed buffer with something in it is a tab, and not a gone one.
        assert!(!TabLabel { name: "[No Name]".to_string(), tab: true, modified: false }.gone());
    }

    #[test]
    fn parses_a_statusline_as_attributed_runs() {
        // `[attr, text, group]` per run, as `win_redr_stl_expr` builds them: the group is
        // the highlight id the text was drawn in, which the attribute already covers.
        let runs = Value::Array(vec![
            Value::Array(vec![Value::from(9), Value::from("[Scratch] "), Value::from(34)]),
            Value::Array(vec![Value::from(12), Value::from("1,1"), Value::from(0)]),
        ]);

        assert!(matches!(
            layout_event("win_statusline", vec![Value::from(1001), runs]).as_slice(),
            [RedrawEvent::WinStatusline { window: 1001, runs }] if runs == &[
                StatuslineRun { attribute: 9, text: "[Scratch] ".to_string() },
                StatuslineRun { attribute: 12, text: "1,1".to_string() },
            ]
        ));
    }

    #[test]
    fn connect_ui_event_carries_destination_address() {
        let event = Value::Array(vec![
            Value::from("connect"),
            Value::Array(vec![Value::from("/tmp/other-nvim.sock")]),
        ]);

        let parsed = parse_redraw_event(event).unwrap();
        assert!(matches!(
            parsed.as_slice(),
            [RedrawEvent::Connect { address }] if address == "/tmp/other-nvim.sock"
        ));
    }

    #[test]
    fn message_kind_marks_error_variants() {
        assert!(MessageKind::Error.is_error());
        assert!(MessageKind::EchoError.is_error());
        assert!(MessageKind::LuaError.is_error());
        assert!(MessageKind::RpcError.is_error());

        assert!(!MessageKind::Echo.is_error());
        assert!(!MessageKind::EchoMessage.is_error());
        assert!(!MessageKind::Warning.is_error());
    }

    #[test]
    fn message_kind_preserves_severity_highlights() {
        assert_eq!(MessageKind::Error.highlight_group(), Some("ErrorMsg"));
        assert_eq!(MessageKind::EchoError.highlight_group(), Some("ErrorMsg"));
        assert_eq!(MessageKind::Warning.highlight_group(), Some("WarningMsg"));
        assert_eq!(MessageKind::Echo.highlight_group(), None);
    }

    #[test]
    fn msg_show_defaults_append_to_false_for_older_payloads() {
        let event =
            parse_msg_show(vec![Value::from("echo"), Value::Array(vec![]), Value::from(false)])
                .unwrap();

        match event {
            RedrawEvent::MessageShow { append, .. } => assert!(!append),
            event => panic!("expected MessageShow, got {event:?}"),
        }
    }

    #[test]
    fn msg_show_parses_append_from_newer_payloads() {
        let event = parse_msg_show(vec![
            Value::from("echo"),
            Value::Array(vec![]),
            Value::from(false),
            Value::from(true),
            Value::from(true),
            Value::Nil,
            Value::from(""),
        ])
        .unwrap();

        match event {
            RedrawEvent::MessageShow { append, .. } => assert!(append),
            event => panic!("expected MessageShow, got {event:?}"),
        }
    }
}
