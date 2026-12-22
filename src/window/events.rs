//! Events exchanged between the bridge, editor, and winit application. A route
//! target remains valid before window creation and across Neovim session
//! switches. A window target identifies an existing winit window.

use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use skia_safe::Color4f;
use winit::event::DeviceId;
use winit::window::Theme;

use crate::bridge::SessionTransition;
use crate::renderer::DrawCommand;
use crate::settings::HotReloadConfigs;
use crate::settings::SettingsChanged;

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq)]
pub struct Pressure {
    device_id: DeviceId,
    pressure: f32,
    stage: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProgressBarUpdate {
    pub id: Option<String>,
    pub source: Option<String>,
    pub status: Option<String>,
    pub percent: Option<f32>,
}

impl ProgressBarUpdate {
    /// neovim stable and nightly encode the same save event differently.
    /// for example stable uses id = "bufwrite" with percent = 0 while nightly uses
    /// id = "nvim.bufwrite [file]" without a percent field.
    /// A determinate percentage on either shape is not treated as built-in save progress.
    pub fn is_neovim_bufwrite(&self) -> bool {
        self.source.as_deref() == Some("nvim")
            && match self.id.as_deref() {
                Some("bufwrite") => self.percent == Some(0.0), // stable
                Some(id) if id.starts_with("nvim.bufwrite ") => self.percent.is_none(), // nightly
                _ => false,
            }
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq)]
pub enum ForceClickKind {
    Text,
    Url,
    File,
}

#[cfg(target_os = "macos")]
impl From<&str> for ForceClickKind {
    fn from(value: &str) -> Self {
        match value {
            "url" => ForceClickKind::Url,
            "file" => ForceClickKind::File,
            _ => ForceClickKind::Text,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WindowCommand {
    TitleChanged(String),
    SetMouseEnabled(bool),
    ListAvailableFonts,
    FocusWindow,
    #[cfg(target_os = "macos")]
    TouchpadPressure {
        col: i64,
        row: i64,
        entity: String,
        guifont: String,
        kind: ForceClickKind,
    },
    #[cfg(target_os = "macos")]
    HighlightMatchingPair {
        grid: u64,
        row: u64,
        column: u64,
        text: Option<String>,
    },
    #[cfg(target_os = "macos")]
    DocumentStateChanged {
        path: String,
        modified: bool,
    },
    Minimize,
    /// Closes the OS window showing the canvas this is addressed to, as its own close
    /// button would: the windows on that canvas merge back into another one, or the session
    /// ends when it was the last. Sent when a group's last tab is closed.
    CloseGroup,
    ThemeChanged(Option<Theme>),
    #[cfg(windows)]
    RegisterRightClick,
    #[cfg(windows)]
    UnregisterRightClick,
}

#[cfg(target_os = "macos")]
#[derive(Clone, Debug, PartialEq)]
pub enum MacShortcutCommand {
    TogglePinnedWindow,
    ShowEditorSwitcher,
}

/// What a canvas is being asked for.
///
/// Carried both ways: the window layer asks for a canvas because a gesture needs one, and the
/// editor names what it granted, so the answer is applied to the gesture that asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanvasUse {
    /// An OS window for the tab showing `buffer` in `window`'s strip.
    TearOff { window: u64, buffer: u64 },
    /// An OS window for `window`, or for the window the cursor is in.
    Popout { window: Option<u64> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum UserEvent {
    DrawCommandBatch(Vec<DrawCommand>),
    #[cfg(target_os = "macos")]
    OpenFiles {
        files: Vec<String>,
        cwd: Option<String>,
        caller_cwd: Option<String>,
        tabs: bool,
        new_window: bool,
        neovim_bin: Option<String>,
        neovim_args: Option<Vec<String>>,
    },
    WindowCommand(WindowCommand),
    SettingsChanged(SettingsChanged),
    ConfigsChanged(Box<HotReloadConfigs>),
    #[allow(dead_code)]
    RedrawRequested,
    NeovimExited,
    NeovimLaunchError {
        message: String,
    },
    /// A failed connect whose route has attached to the previous server again.
    /// The application presents the failure while the editor window stays open.
    NeovimTransitionRecovered {
        message: String,
    },
    /// A switch announced on the old RPC channel, before that channel closes.
    /// The window wrapper holds it for this route until `NeovimExited` and uses
    /// `request_id` to reject a late abort report for an older restart.
    NeovimTransition {
        request_id: u64,
        transition: SessionTransition,
    },
    /// The old server answered a restart probe with nil or empty
    /// `v:exitreason`. Only a pending restart with this `request_id` is
    /// canceled. An event arriving after the request was consumed has no
    /// effect.
    NeovimRestartAborted {
        request_id: u64,
    },
    ShowProgressBar {
        update: ProgressBarUpdate,
    },
    /// Move a window into a new OS window of the same session.
    ///
    /// No window named means the one the cursor is in, which is what the
    /// `neovide.popout` notification asks for. A gesture names the window it happened on.
    PopoutWindow {
        window: Option<u64>,
    },
    /// A canvas ran out of windows, so the OS window showing it has nothing left to draw.
    CanvasEmptied {
        canvas: u64,
    },
    /// Opens an OS window of its own for the tab showing `buffer` in `window`'s strip.
    ///
    /// What a strip request asks for (`nvim_ui_tab_detach()`), which is the drag's tear-off
    /// without a pointer: the editor knows the strip, and the OS window is the window layer's,
    /// so it asks for one rather than making it.
    TearOffTab {
        window: u64,
        buffer: u64,
    },
    /// The compositor is asked to carry the window a statusline press is dragging.
    ///
    /// A press on a statusline that leaves its OS window moves that window to the one it is
    /// let go of over. Which one that is cannot be read from the release — the press holds an
    /// implicit grab, so the release comes back to the window it started in — so the drag is
    /// handed over the way a tab drag is, and the answer arrives with its end.
    StartPaneDrag {
        /// The window being moved.
        window: u64,
        /// What the pill under the pointer says: the buffer that window shows.
        title: String,
        foreground: Option<Color4f>,
        background: Option<Color4f>,
    },
    /// The editor granted a canvas, which is what an OS window is opened on.
    ///
    /// A canvas id belongs to the editor, which is what keeps a canvas after its OS window is
    /// gone, so the window layer asks for one instead of minting its own.
    CanvasGranted {
        canvas: u64,
        use_for: CanvasUse,
    },
    /// A canvas has windows but no OS window to draw them in, so one is opened for it.
    ///
    /// What a tabpage that needs a canvas back asks for: the canvas was closed when a
    /// tabpage with fewer windows had nothing to put on it, and this is the same canvas
    /// coming back to the place its window was closed in.
    ReopenCanvas {
        canvas: u64,
    },
    /// A tab dragged off its strip left the canvas the strip is on, so the compositor is
    /// asked to carry it from here on: the pill is drawn on this canvas, and the pointer is
    /// not on it any more.
    ///
    /// `title` is the tab's own, and the colours are the ones the strip draws it in, which
    /// is what the image the compositor carries is drawn of.
    StartTabDrag {
        title: String,
        foreground: Option<Color4f>,
        background: Option<Color4f>,
        /// The buffer the tab shows: the tab itself, so a drop never has to name it by the
        /// column it was picked at.
        buffer: u64,
        /// Whether the tab may be torn off into an OS window opened for it.
        ///
        /// False for a group's last tab on a canvas of one window: the tear-off would take the
        /// window itself and leave the canvas it came from with nothing to draw. The drag is
        /// still carried, and a window that already exists may still take the tab.
        may_tear_off: bool,
    },
    #[cfg(target_os = "macos")]
    CreateWindow,
    #[cfg(target_os = "macos")]
    ActivateWindow(winit::window::WindowId),
    #[cfg(target_os = "macos")]
    MacShortcut(MacShortcutCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTarget {
    View(SessionId),
    /// A tiling area of the route: the editor draws every grid onto exactly one, so a
    /// draw batch names the canvas it belongs to rather than the connection.
    Canvas(u64),
    Focused,
    All,
}

/// Identity of a route before window creation and across neovim session
/// switches. `WinitWindowWrapper` allocates it independently of a `WindowId`.
/// Registration, redraws, and exit events continue to use it if the route
/// changes servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionId(u64);

impl SessionId {
    pub fn next() -> Self {
        static NEXT_ROUTE_ID: AtomicU64 = AtomicU64::new(1);
        Self(NEXT_ROUTE_ID.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Debug, Clone)]
pub struct EventPayload {
    pub payload: UserEvent,
    pub target: EventTarget,
}

impl EventPayload {
    pub fn for_route(payload: UserEvent, session_id: SessionId) -> Self {
        Self { payload, target: EventTarget::View(session_id) }
    }

    pub fn for_canvas(payload: UserEvent, canvas: u64) -> Self {
        Self { payload, target: EventTarget::Canvas(canvas) }
    }

    pub fn all(payload: UserEvent) -> Self { Self { payload, target: EventTarget::All } }
}

impl From<Vec<DrawCommand>> for UserEvent {
    fn from(value: Vec<DrawCommand>) -> Self { UserEvent::DrawCommandBatch(value) }
}

impl From<WindowCommand> for UserEvent {
    fn from(value: WindowCommand) -> Self { UserEvent::WindowCommand(value) }
}

#[cfg(target_os = "macos")]
impl From<MacShortcutCommand> for EventPayload {
    fn from(value: MacShortcutCommand) -> Self { EventPayload::all(UserEvent::MacShortcut(value)) }
}

impl From<SettingsChanged> for UserEvent {
    fn from(value: SettingsChanged) -> Self { UserEvent::SettingsChanged(value) }
}

impl From<HotReloadConfigs> for UserEvent {
    fn from(value: HotReloadConfigs) -> Self { UserEvent::ConfigsChanged(Box::new(value)) }
}
