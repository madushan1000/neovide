//! Owns the window state for each neovim route on the winit thread. A route can
//! receive redraws before it has a window. This wrapper keeps its renderer and
//! handler in a `Session`, then moves them into a window route. Session
//! switches can occur in either phase.

use std::cell::RefCell;
use std::fmt;
use std::mem::take;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Context;
use approx::AbsDiffEq;
use log::trace;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawWindowHandle;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use skia_safe::Color4f;
use winit::dpi;
use winit::dpi::PhysicalPosition;
use winit::dpi::PhysicalSize;
use winit::event::ElementState;
use winit::event::Ime;
use winit::event::MouseButton;
use winit::event::WindowEvent;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::Cursor;
use winit::window::DragIcon;
use winit::window::Fullscreen;
use winit::window::Icon;
use winit::window::Theme;
use winit::window::Window;
use winit::window::WindowId;

use super::EventPayload;
use super::EventTarget;
use super::KeyboardManager;
use super::MessageSelectionEvent;
use super::MouseManager;
use super::OverlayEvent;
use super::ProgressBarUpdate;
use super::SessionId;
use super::UserEvent;
use super::WindowCommand;
use super::WindowSettings;
use super::WindowSettingsChanged;
use super::WindowSize;
use crate::CmdLineSettings;
use crate::bridge::NeovimHandler;
use crate::bridge::NeovimRuntime;
use crate::bridge::OpenMode;
use crate::bridge::ParallelCommand;
use crate::bridge::RedrawEvent;
use crate::bridge::SerialCommand;
use crate::bridge::SessionTarget;
use crate::bridge::SessionTransition;
use crate::bridge::StartupMessage;
use crate::bridge::TabDrag;
use crate::bridge::TransitionFailure;
use crate::bridge::send_ui;
use crate::bridge::set_active_route_handler;
use crate::bridge::unregister_route_handler;
use crate::clipboard::ClipboardHandle;
use crate::cmd_line::GeometryArgs;
use crate::cmd_line::MouseCursorIcon;
use crate::editor::DEFAULT_CANVAS;
use crate::editor::EditorCommand;
use crate::editor::EditorCommands;
use crate::profiling::tracy_frame;
use crate::profiling::tracy_gpu_collect;
use crate::profiling::tracy_gpu_zone;
use crate::profiling::tracy_plot;
use crate::profiling::tracy_zone;
use crate::renderer::DrawCommand;
use crate::renderer::DrawCommandResult;
use crate::renderer::MessageSelection;
use crate::renderer::Renderer;
use crate::renderer::RendererSettingsChanged;
use crate::renderer::SkiaRenderer;
use crate::renderer::StartupMessageFlush;
use crate::renderer::VSync;
use crate::renderer::create_skia_renderer;
use crate::running_tracker::RunningTracker;
use crate::settings::Config;
use crate::settings::DEFAULT_GRID_SIZE;
use crate::settings::MIN_GRID_SIZE;
use crate::settings::RendererHotReloadConfigs;
use crate::settings::Settings;
use crate::settings::SettingsChanged;
use crate::settings::WindowHotReloadConfigs;
use crate::settings::clamped_grid_size;
use crate::settings::font::FontSettings;
use crate::settings::load_last_window_settings;
use crate::units::GridRect;
use crate::units::GridScale;
use crate::units::GridSize;
use crate::units::PixelPos;
use crate::units::PixelRect;
use crate::units::PixelSize;
use crate::window::CanvasUse;
use crate::window::ShouldRender;
use crate::window::ThemeSettings;
use crate::window::create_window;
use crate::window::determine_grid_size;
use crate::window::determine_window_size;

#[cfg_attr(target_os = "macos", path = "macos/mod.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "windows", path = "windows/mod.rs")]
mod platform;

const GRID_TOLERANCE: f32 = 1e-3;

/// How far a window this client opens for itself is offset from the one it came from.
///
/// A window created without a position is placed by the compositor, which lands it on top of
/// the one it was opened from. Two windows of the same size in the same place read as a
/// window that failed to open, so each one steps down and to the right instead.
const CASCADE_STEP: f64 = 30.0;

impl StartupMessageFlush {
    fn into_command(self, messages: Vec<StartupMessage>) -> Option<ParallelCommand> {
        match self {
            Self::Replay if messages.is_empty() => None,
            Self::Replay => Some(ParallelCommand::ReplayStartupMessages { messages }),
            Self::RestoreMessageUi => Some(ParallelCommand::FlushStartupMessages { messages }),
        }
    }
}

fn flush_startup_messages_if_ready(result: &mut DrawCommandResult, neovim_handler: &NeovimHandler) {
    let Some(flush) = result.startup_message_flush else {
        return;
    };

    let messages = take(&mut result.startup_messages);
    if let Some(command) = flush.into_command(messages) {
        send_ui(command, neovim_handler);
    }
}

/// Asks Neovim for a full redraw, which repopulates the renderer of every view. A
/// renderer only holds what it has been drawn into, so a canvas that just appeared,
/// or one that just gained the windows of a merged canvas, is empty until this runs.
fn redraw_everything(neovim_handler: &NeovimHandler) {
    send_ui(ParallelCommand::RedrawAll, neovim_handler);
}

fn round_or_op<Op: FnOnce(f32) -> f32>(v: f32, op: Op) -> f32 {
    let rounded = v.round();
    if v.abs_diff_eq(&rounded, GRID_TOLERANCE) { rounded } else { op(v) }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct WindowPadding {
    pub top: u32,
    pub left: u32,
    pub right: u32,
    pub bottom: u32,
}

impl WindowPadding {
    fn content_size(&self, size: PixelSize<u32>) -> PixelSize<u32> {
        PixelSize::new(
            size.width.saturating_sub(self.left).saturating_sub(self.right),
            size.height.saturating_sub(self.top).saturating_sub(self.bottom),
        )
    }
}

#[derive(PartialEq, PartialOrd)]
enum UIState {
    Initing, // Running init.vim/lua
    WaitingForWindowCreate,
    FirstFrame,
    Showing, // No pending resizes
}

enum GeometryTarget {
    Maximized,
    Size(PhysicalSize<u32>),
    Grid(GridSize<u32>),
    None,
}

#[derive(Default)]
pub struct ShortcutHandling {
    overlay_consumed: bool,
    keyboard_consumed: bool,
}

/// The parts of a view that belong to its OS window.
///
/// A view is one window showing one canvas of a session. The surface, the mouse manager and
/// the renderer are the window's: a second window of the same session draws another part of
/// the layout, into its own surface and its own grid store, and is fed the draw batches of
/// its canvas only.
pub struct ViewWindow {
    pub skia_renderer: Rc<RefCell<Box<dyn SkiaRenderer>>>,
    pub winit_window: Rc<Window>,
    pub neovim_handler: NeovimHandler,
    pub mouse_manager: Rc<RefCell<Box<MouseManager>>>,
    pub renderer: Rc<RefCell<Box<Renderer>>>,
    #[cfg(target_os = "macos")]
    pub macos_feature: Option<Rc<RefCell<Box<platform::feature::MacosWindowFeature>>>>,
    pub title: String,
    #[cfg(target_os = "macos")]
    document: platform::DocumentState,
    pub last_applied_window_size: dpi::PhysicalSize<u32>,
    pub last_synced_grid_size: Option<GridSize<u32>>,
}

impl fmt::Debug for ViewWindow {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("ViewWindow")
            .field("skia_renderer", &"...")
            .field("winit_window", &self.winit_window)
            .field("neovim_handler", &self.neovim_handler)
            .finish()
    }
}

/// One OS window showing one canvas of a session.
///
/// A session describes one Neovim; a view is where part of that session's layout is drawn.
/// Neither owns the other: the session outlives its views (it is what Neovim is attached
/// to), and a view can be closed, reopened or moved to another canvas without the
/// connection noticing. Today a session has exactly one view, on canvas 0.
pub struct View {
    /// The session this window shows part of.
    pub session_id: SessionId,
    /// The canvas of the session this window shows.
    ///
    /// The id is what lets a second window of the same session show another part of the
    /// layout; every grid belongs to exactly one canvas.
    pub canvas: u64,
    pub window: ViewWindow,
    cwd: Option<PathBuf>,
    pub pending_initial_window_size: Option<WindowSize>,
    state: ViewState,
    #[cfg(target_os = "macos")]
    launch_config: platform::RouteLaunchConfig,
}

impl fmt::Debug for View {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("View").field("window", &self.window).field("state", &"...").finish()
    }
}

struct ViewState {
    font_changed_last_frame: bool,
    saved_inner_size: dpi::PhysicalSize<u32>,
    saved_grid_size: Option<GridSize<u32>>,
    requested_columns: Option<u32>,
    requested_lines: Option<u32>,
    window_padding: WindowPadding,
    is_minimized: bool,
    ime_enabled: bool,
    ime_area: (dpi::PhysicalPosition<u32>, dpi::PhysicalSize<u32>),
    inferred_theme: Option<Theme>,
    vsync: Option<VSync>,
}

impl ViewState {
    fn new() -> Self {
        Self {
            font_changed_last_frame: false,
            saved_inner_size: Default::default(),
            saved_grid_size: None,
            requested_columns: None,
            requested_lines: None,
            window_padding: WindowPadding { left: 0, right: 0, top: 0, bottom: 0 },
            is_minimized: false,
            ime_enabled: false,
            ime_area: Default::default(),
            inferred_theme: None,
            vsync: None,
        }
    }
}

/// A Neovim connection, and the state that outlives the window showing it.
///
/// The editor behind it is where the layout lives; the renderer here is where draw commands
/// land when no view exists yet, which is the startup path: Neovim attaches, the first batch
/// asks for a window to be displayed, and the view that follows takes the renderer over.
/// Closing every view of a session ends it.
///
/// `request_window_creation`
/// inserts this core after UI attachment so initial redraws have a renderer.
/// A draw batch requesting display records that fact in `should_show_observed`
/// and schedules window creation while the UI is initializing. Later,
/// `try_create_window` moves its handler and renderer into a `View`.
struct Session {
    session_id: SessionId,
    renderer: Rc<RefCell<Box<Renderer>>>,
    neovim_handler: NeovimHandler,
    /// Commands to the editor that owns the layout.
    commands: EditorCommands,
    cwd: Option<PathBuf>,
    title: String,
    #[cfg(target_os = "macos")]
    document: platform::DocumentState,
    mouse_enabled: bool,
    pending_initial_window_size: Option<WindowSize>,
    last_synced_grid_size: Option<GridSize<u32>>,
    inferred_theme: Option<Theme>,
    should_show_observed: bool,
    font_changed_last_frame: bool,
}

/// What a drag the compositor carries last reported, as the window it is over.
///
/// The pointer is the compositor's for the whole of a drag, so the drag is the only report of
/// it: the window it is over, and where inside that window. A tab and a statusline press are
/// both carried this way, and the position answers for both — the pane a tab lands in, and the
/// place a carried window is split at. Only one drag is ever in flight, so one record is
/// enough.
#[derive(Clone, Copy, Debug)]
struct DragOverAt {
    window: WindowId,
    position: PhysicalPosition<f64>,
}

/// A request held until the previous session for the route reports exit. The
/// grid size is captured when the wrapper stages the UI event and used for the
/// new attachment. The ID pairs a restart with any later abort report.
struct TransitionRequest {
    request_id: u64,
    transition: SessionTransition,
    grid_size: GridSize<u32>,
}

/// At most one pending switch per route, including views without a window. A
/// newer event replaces the request for that route. A matching aborted restart
/// is removed. Otherwise the exit handler takes the request once before
/// deciding whether to keep or remove that route.
#[derive(Default)]
struct PendingTransitions(FxHashMap<SessionId, TransitionRequest>);

impl PendingTransitions {
    fn insert(&mut self, session_id: SessionId, request: TransitionRequest) {
        self.0.insert(session_id, request);
    }

    fn cancel_aborted_restart(&mut self, session_id: SessionId, request_id: u64) {
        if self.0.get(&session_id).is_some_and(|request| {
            request.request_id == request_id
                && matches!(request.transition, SessionTransition::Restart(_))
        }) {
            self.0.remove(&session_id);
        }
    }

    fn take(&mut self, session_id: SessionId) -> Option<TransitionRequest> {
        self.0.remove(&session_id)
    }
}

/// Main-thread owner of route cores, windows and pending session switches.
/// `Application` creates it and dispatches redraw, transition, and exit events
/// here. A server switch keeps the route identity and its renderer until the
/// old session reports exit, even if the window has not been created yet.
pub struct WinitWindowWrapper {
    // Don't rearrange this, unless you have a good reason to do so
    // The destruction order has to be correct
    pub views: FxHashMap<WindowId, View>,
    /// The connection this client is attached to. One, because a session owns the
    /// layout and several OS windows are views of it.
    session: Option<Session>,
    /// The initial route whose draw batch requested display. `try_create_window`
    /// takes the ID. `None` means no initial window is waiting to be created.
    pending_window_creation: Option<SessionId>,
    pub runtime: Option<NeovimRuntime>,
    pub runtime_tracker: RunningTracker,
    pending_transition: PendingTransitions,
    keyboard_manager: KeyboardManager,
    ui_state: UIState,
    /// Views that currently report input focus. Neovim is focused while any of them is,
    /// so moving between windows of one session is not a focus transition and must not
    /// reach `nvim_ui_set_focus`.
    focused_views: FxHashSet<WindowId>,
    /// Where the drag the compositor carries — a tab, or a press on a statusline — was last
    /// over a window of this session.
    drag_over: Option<DragOverAt>,
    /// Where this client put the OS window of each canvas, by canvas.
    ///
    /// A canvas outlives its OS window: a tabpage switch can leave one with nothing of the
    /// tabpage's to draw, and the tabpage that needs it again comes back to the place its
    /// window was left in rather than somewhere the compositor picked. The place is what the
    /// client asked for when it opened the window, because a Wayland client cannot read one
    /// back: `outer_position` is not supported there.
    canvas_positions: FxHashMap<u64, dpi::LogicalPosition<f64>>,

    settings: Arc<Settings>,
    clipboard: ClipboardHandle,
    startup_error: Option<String>,

    #[cfg(target_os = "macos")]
    window_navigation: platform::WindowNavigationState,
}

impl WinitWindowWrapper {
    pub fn new(
        _initial_font_settings: Option<FontSettings>,
        settings: Arc<Settings>,
        runtime_tracker: RunningTracker,
        clipboard_handle: ClipboardHandle,
    ) -> Self {
        let (runtime, startup_error) = match NeovimRuntime::new(clipboard_handle.clone()) {
            Ok(rt) => (Some(rt), None),
            Err(e) => {
                let msg = format!("Failed to create neovim runtime: {e:?}");
                log::error!("{msg}");
                (None, Some(msg))
            }
        };

        Self {
            views: Default::default(),
            session: None,
            pending_window_creation: None,
            runtime,
            runtime_tracker,
            pending_transition: PendingTransitions::default(),
            keyboard_manager: KeyboardManager::new(settings.clone()),
            ui_state: UIState::Initing,
            focused_views: Default::default(),
            drag_over: None,
            canvas_positions: Default::default(),
            settings: settings.clone(),
            clipboard: clipboard_handle,
            startup_error,
            #[cfg(target_os = "macos")]
            window_navigation: platform::WindowNavigationState::new(settings.as_ref()),
        }
    }

    fn report_startup_error(&self, proxy: &EventLoopProxy<EventPayload>, message: String) {
        self.runtime_tracker.quit_with_code(1, &message);
        let _ = proxy.send_event(EventPayload::all(UserEvent::NeovimLaunchError { message }));
    }

    pub fn request_window_creation(&mut self, proxy: &EventLoopProxy<EventPayload>) {
        if !self.views.is_empty() || self.session.is_some() {
            return;
        }

        if let Some(error) = self.startup_error.take() {
            self.report_startup_error(proxy, error);
            return;
        }

        let persisted_window_settings = load_last_window_settings().ok();
        let desired_window_size =
            determine_window_size(persisted_window_settings.as_ref(), &self.settings.clone());
        let desired_grid_size =
            determine_grid_size(&desired_window_size, persisted_window_settings);
        let pending_initial_window_size = match desired_window_size.clone() {
            WindowSize::Grid(_) | WindowSize::NeovimGrid => Some(desired_window_size),
            WindowSize::Maximized | WindowSize::Size(_) => None,
        };
        let config = Config::init();
        let renderer = Rc::new(RefCell::new(Box::new(Renderer::new(
            1.0,
            config.clone(),
            self.settings.clone(),
        ))));

        let session_id = SessionId::next();
        let runtime = self.runtime.as_mut().expect("Neovim runtime has not been initialized");

        let editor = match runtime.launch(
            session_id,
            proxy.clone(),
            desired_grid_size,
            self.runtime_tracker.clone(),
            self.settings.clone(),
            &config,
            None,
            OpenMode::Startup,
        ) {
            Ok(editor) => editor,
            Err(err) => {
                let msg = format!("Failed to launch neovim runtime: {err:?}");
                log::error!("{msg}");
                self.report_startup_error(proxy, msg);
                return;
            }
        };

        self.session = Some(Session {
            session_id,
            renderer,
            neovim_handler: editor.handler,
            commands: editor.commands,
            cwd: None,
            title: String::from("Neovide"),
            #[cfg(target_os = "macos")]
            document: platform::DocumentState::default(),
            mouse_enabled: true,
            pending_initial_window_size,
            last_synced_grid_size: None,
            inferred_theme: None,
            should_show_observed: false,
            font_changed_last_frame: false,
        });
    }

    pub fn has_pending_window_creation(&self) -> bool { self.pending_window_creation.is_some() }

    pub fn is_empty(&self) -> bool { self.views.is_empty() && self.session.is_none() }

    pub fn exit(&mut self) {
        for route in self.views.values_mut() {
            route.state.vsync = None;
        }
    }

    pub fn set_fullscreen(&mut self, window_id: WindowId, fullscreen: bool) {
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let window = route.window.winit_window.clone();
        if fullscreen {
            let handle = window.current_monitor();
            window.set_fullscreen(Some(Fullscreen::Borderless(handle)));
        } else {
            window.set_fullscreen(None);
        }
    }

    pub fn minimize_window(&mut self) {
        let Some(route) = self.focused_route() else {
            return;
        };
        let window = route.window.winit_window.clone();
        window.set_minimized(true);
    }

    pub fn set_ime(&mut self, window_id: WindowId, ime_enabled: bool) {
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let window = route.window.winit_window.clone();
        window.set_ime_allowed(ime_enabled);
    }

    pub fn handle_window_command(&mut self, target: EventTarget, command: WindowCommand) {
        tracy_zone!("handle_window_commands", 0);
        if let EventTarget::View(session_id) = target
            && self.view_for_session(session_id).is_none()
        {
            self.handle_session_window_command(session_id, command);
            return;
        }

        let Some(target_window_id) = self.resolve_target_window_id(target) else {
            // A window that does not exist yet still has to be born with the title the server
            // has already chosen for it. Every other command here is about something that
            // window is doing, so dropping it loses nothing; a title is different, because
            // Neovim sends one only when it changes — a session with a static 'titlestring'
            // never sends a second, and the window would wear "Neovide" for good.
            if let WindowCommand::TitleChanged(title) = command
                && let Some(session) = self.session.as_mut()
            {
                session.title = title;
            }
            return;
        };

        match command {
            WindowCommand::TitleChanged(new_title) => {
                self.handle_title_changed(target_window_id, new_title)
            }
            WindowCommand::SetMouseEnabled(mouse_enabled) => {
                if let Some(route) = self.views.get(&target_window_id) {
                    let mut mouse_manager = route.window.mouse_manager.borrow_mut();
                    mouse_manager.enabled = mouse_enabled;
                }
            }
            WindowCommand::ListAvailableFonts => self.send_font_names(target_window_id),
            WindowCommand::FocusWindow => {
                if let Some(route) = &self.views.get(&target_window_id) {
                    // The compositor decides either way. Wayland needs the patched winit to
                    // present the serial of the input that asked for this (see the
                    // `[patch.crates-io]` note in `Cargo.toml`); it is still a request, and a
                    // compositor that will not raise on it leaves the window where it is.
                    route.window.winit_window.focus_window();
                }

                #[cfg(target_os = "macos")]
                if let Some(feature) = self.macos_feature_for_window(target_window_id) {
                    feature.borrow().activate_application();
                }
            }
            #[cfg(target_os = "macos")]
            WindowCommand::DocumentStateChanged { path, modified } => {
                if let Some(route) = self.views.get_mut(&target_window_id) {
                    route.window.document = platform::DocumentState { path, modified };
                }
                self.apply_document_state(target_window_id);
            }
            #[cfg(target_os = "macos")]
            WindowCommand::TouchpadPressure { col, row, entity, guifont, kind } => {
                self.handle_touchpad_pressure_command(
                    target_window_id,
                    col,
                    row,
                    entity,
                    guifont,
                    kind,
                );
            }
            #[cfg(target_os = "macos")]
            WindowCommand::HighlightMatchingPair { grid, row, column, text } => {
                self.handle_highlight_matching_pair_command(
                    target_window_id,
                    grid,
                    row,
                    column,
                    text,
                );
            }
            WindowCommand::Minimize => {
                self.minimize_window();
                if let Some(route) = self.views.get_mut(&target_window_id) {
                    route.state.is_minimized = true;
                }
            }
            WindowCommand::CloseGroup => {
                // The same two answers the window's own close button has: a window of a
                // session with others merges its canvas back, and only the last one quits.
                if self.views.len() > 1 {
                    self.close_view(target_window_id);
                } else {
                    self.handle_quit(target_window_id);
                }
            }
            WindowCommand::ThemeChanged(new_theme) => {
                if let Some(route) = self.views.get_mut(&target_window_id)
                    && route.state.inferred_theme != new_theme
                {
                    route.state.inferred_theme = new_theme;
                    let WindowSettings { theme, .. } = self.settings.get::<WindowSettings>();
                    if matches!(theme, ThemeSettings::BgColor) {
                        self.apply_theme_for_window(target_window_id);
                    }
                }
            }
            #[cfg(windows)]
            WindowCommand::RegisterRightClick => platform::register_right_click(),
            #[cfg(windows)]
            WindowCommand::UnregisterRightClick => platform::unregister_right_click(),
        }
    }

    fn handle_session_window_command(&mut self, session_id: SessionId, command: WindowCommand) {
        let Some(session) =
            self.session.as_mut().filter(|session| session.session_id == session_id)
        else {
            return;
        };

        match command {
            WindowCommand::TitleChanged(new_title) => {
                session.title = new_title;
            }
            #[cfg(target_os = "macos")]
            WindowCommand::DocumentStateChanged { path, modified } => {
                session.document = platform::DocumentState { path, modified };
            }
            WindowCommand::SetMouseEnabled(mouse_enabled) => {
                session.mouse_enabled = mouse_enabled;
            }
            WindowCommand::ThemeChanged(new_theme) => {
                session.inferred_theme = new_theme;
            }
            WindowCommand::ListAvailableFonts => {
                let renderer = session.renderer.borrow();
                let font_names = renderer.font_names();
                send_ui(
                    ParallelCommand::DisplayAvailableFonts(font_names),
                    &session.neovim_handler,
                );
            }
            _ => {}
        }
    }

    pub fn handle_window_settings_changed(
        &mut self,
        target: EventTarget,
        changed_setting: WindowSettingsChanged,
    ) {
        tracy_zone!("handle_window_settings_changed");
        let window_ids = self.window_ids_for_target(target);
        match changed_setting {
            WindowSettingsChanged::ObservedColumns(columns) => {
                log::info!("columns changed");
                for window_id in window_ids.iter() {
                    if let Some(route) = self.views.get_mut(window_id) {
                        route.state.requested_columns =
                            columns.and_then(|v| match u32::try_from(v) {
                                Ok(value) => Some(value),
                                Err(_) => {
                                    log::warn!("Invalid columns value {v}, ignoring");
                                    None
                                }
                            });
                    }
                }
            }
            WindowSettingsChanged::ObservedLines(lines) => {
                log::info!("lines changed");
                for window_id in window_ids.iter() {
                    if let Some(route) = self.views.get_mut(window_id) {
                        route.state.requested_lines = lines.and_then(|v| match u32::try_from(v) {
                            Ok(value) => Some(value),
                            Err(_) => {
                                log::warn!("Invalid lines value {v}, ignoring");
                                None
                            }
                        });
                    }
                }
            }
            WindowSettingsChanged::Fullscreen(fullscreen) => {
                for window_id in window_ids.iter() {
                    self.set_fullscreen(*window_id, fullscreen);
                }
            }
            WindowSettingsChanged::InputIme(ime_enabled) => {
                for window_id in window_ids.iter() {
                    self.set_ime(*window_id, ime_enabled);
                }
            }
            WindowSettingsChanged::ScaleFactor(user_scale_factor) => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.views.get_mut(window_id) {
                        let mut renderer = route.window.renderer.borrow_mut();
                        renderer.handle_user_scale_factor_change(user_scale_factor.into());
                        route.state.font_changed_last_frame = true;
                    }
                }
            }
            WindowSettingsChanged::WindowBlurred(blur) => {
                let WindowSettings { opacity, .. } = self.settings.get::<WindowSettings>();
                let transparent = opacity < 1.0;
                for window_id in window_ids.iter() {
                    if let Some(route) = self.views.get(window_id) {
                        let window = route.window.winit_window.clone();
                        window.set_blur(blur && transparent);
                    }
                }
            }
            WindowSettingsChanged::MessageAreaDragSelection(enabled) if !enabled => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.views.get(window_id) {
                        route.window.mouse_manager.borrow_mut().clear_message_selection();
                        route.window.renderer.borrow_mut().set_message_selection(None);
                    }
                }
            }
            WindowSettingsChanged::Opacity(..) | WindowSettingsChanged::NormalOpacity(..) => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.views.get(window_id) {
                        let mut renderer = route.window.renderer.borrow_mut();
                        renderer.prepare_lines(true);
                    }
                }
            }
            WindowSettingsChanged::Theme(..) => {
                for window_id in window_ids.iter() {
                    self.apply_theme_for_window(*window_id);
                }
            }
            _ => {}
        }
        self.handle_platform_window_settings_changed(&window_ids, changed_setting);
    }

    fn handle_render_settings_changed(
        &mut self,
        target: EventTarget,
        changed_setting: RendererSettingsChanged,
    ) {
        let window_ids = self.window_ids_for_target(target);
        match changed_setting {
            RendererSettingsChanged::TextGamma(..)
            | RendererSettingsChanged::TextContrast(..)
            | RendererSettingsChanged::PixelGeometry(..) => {
                for window_id in window_ids.iter() {
                    if let Some(route) = self.views.get_mut(window_id) {
                        let mut skia_renderer = route.window.skia_renderer.borrow_mut();
                        skia_renderer.resize();
                        route.state.font_changed_last_frame = true;
                    }
                }
            }
            _ => {}
        }
    }

    pub fn handle_title_changed(&mut self, window_id: WindowId, new_title: String) {
        if let Some(route) = self.views.get_mut(&window_id) {
            let window = route.window.winit_window.clone();
            route.window.title = new_title.clone();
            window.set_title(&new_title);
        }
    }

    fn get_theme_for(&self, inferred_theme: Option<Theme>) -> Option<Theme> {
        let WindowSettings { theme, .. } = self.settings.get::<WindowSettings>();
        match theme {
            ThemeSettings::Auto => None,
            ThemeSettings::Light => Some(Theme::Light),
            ThemeSettings::Dark => Some(Theme::Dark),
            ThemeSettings::BgColor => inferred_theme,
        }
    }

    fn apply_theme_for_window(&self, window_id: WindowId) {
        if let Some(route) = self.views.get(&window_id) {
            let window = route.window.winit_window.clone();
            let theme = self.get_theme_for(route.state.inferred_theme);
            window.set_theme(theme);
        }
    }

    pub fn send_font_names(&self, window_id: WindowId) {
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let renderer = route.window.renderer.borrow();
        let neovim_handler = &route.window.neovim_handler;
        let font_names = renderer.font_names();
        send_ui(ParallelCommand::DisplayAvailableFonts(font_names), neovim_handler);
    }

    pub fn handle_quit(&mut self, window_id: WindowId) {
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let neovim_handler = &route.window.neovim_handler;
        send_ui(ParallelCommand::Quit, neovim_handler);
    }

    pub fn handle_focus_lost(&mut self, window_id: WindowId) {
        if !self.focused_views.remove(&window_id) || !self.focused_views.is_empty() {
            return;
        }
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let neovim_handler = &route.window.neovim_handler;
        send_ui(ParallelCommand::FocusLost, neovim_handler);
    }

    pub fn handle_focus_gained(&mut self, window_id: WindowId) {
        {
            let focused_before = !self.focused_views.is_empty();
            self.focused_views.insert(window_id);
            let Some(route) = self.views.get(&window_id) else {
                return;
            };

            #[cfg(target_os = "macos")]
            route.window.with_macos_feature(|feature| feature.refresh_inline_system_tabs());

            set_active_route_handler(route.session_id);
            // The window the user is looking at decides which Neovim window is current, or
            // typing here would land in a window on the canvas they just left.
            if let Some(session) = self.session.as_ref() {
                session.commands.send(EditorCommand::FocusCanvas { canvas: route.canvas });
            }
            // Another window of this session already had focus: the session never lost it.
            if focused_before {
                return;
            }
            let neovim_handler = &route.window.neovim_handler;
            send_ui(ParallelCommand::FocusGained, neovim_handler);
            // Got focus back after being minimized previously
            if route.state.is_minimized {
                // Sending <NOP> after suspend triggers the `VimResume` AutoCmd
                send_ui(SerialCommand::Keyboard("<NOP>".into()), neovim_handler);

                if let Some(route) = self.views.get_mut(&window_id) {
                    route.state.is_minimized = false;
                }
            }
        }

        #[cfg(target_os = "macos")]
        self.handle_focus_gain_for_shortcuts(window_id);
    }

    fn preprocess_window_input(
        &mut self,
        window_id: WindowId,
        event: &WindowEvent,
    ) -> Option<OverlayEvent> {
        let shortcut_handling = self.handle_platform_shortcuts(window_id, event);
        if shortcut_handling.overlay_consumed {
            return Some(OverlayEvent::Unchanged);
        }
        self.dismiss_message_history(event);

        let route = self.views.get_mut(&window_id)?;
        let neovim_handler = &route.window.neovim_handler;

        let mouse_result = {
            let mut mouse_manager = route.window.mouse_manager.borrow_mut();
            let window = route.window.winit_window.clone();
            let renderer = route.window.renderer.borrow();
            mouse_manager.handle_event(
                event,
                &self.keyboard_manager,
                &renderer,
                &window,
                neovim_handler,
            )
        };

        if !shortcut_handling.keyboard_consumed {
            self.keyboard_manager.handle_event(event, neovim_handler);
        }

        {
            let mut renderer = route.window.renderer.borrow_mut();
            renderer.handle_event(event);
        }

        Some(mouse_result.overlay_event)
    }

    /// Tells the editor the user did something, since doing something ends `:messages`.
    ///
    /// Under `ext_messages` Neovim sends the history and moves on: no hit-enter prompt asks
    /// for the key that would dismiss it in a terminal. The client shows the history itself,
    /// so the next thing the user does is what takes it down — and that key or click is still
    /// Neovim's, because it is not the client's to eat when nothing was waiting for it.
    fn dismiss_message_history(&mut self, event: &WindowEvent) {
        if !self.settings.get::<CmdLineSettings>().ext_windows {
            return;
        }
        let user_did_something = match event {
            WindowEvent::KeyboardInput { event: key_event, is_synthetic: false, .. } => {
                key_event.state == ElementState::Pressed
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, .. } => true,
            _ => false,
        };
        if !user_did_something {
            return;
        }
        if let Some(session) = self.session.as_ref() {
            session.commands.send(EditorCommand::DismissMessages);
        }
    }

    pub fn handle_window_event(&mut self, window_id: WindowId, event: WindowEvent) -> bool {
        // A drag the compositor carries reports itself, because the pointer is the
        // compositor's for the whole of it: no other event says where a carried tab is.
        match event {
            WindowEvent::DragOver { position } => {
                self.drag_over(window_id, position);
                return true;
            }
            WindowEvent::DragLeft => {
                self.tab_drag_left(window_id);
                return true;
            }
            _ => {}
        }
        // A drag that left the window it started in is released over another one, and the
        // platform will not say which: it keeps the pointer grabbed until the release, so
        // the window underneath only hears about the pointer afterwards.
        if self.handle_dropped_tab(window_id, &event)
            || self.handle_dropped_tab_end(window_id, &event)
        {
            return true;
        }

        // Events can still arrive after the associated window has been torn down.
        let Some(overlay_event) = self.preprocess_window_input(window_id, &event) else {
            return false;
        };

        // A statusline press that leaves its OS window is moving that window to another one,
        // and the pointer events it is getting cannot say where it is: the press holds an
        // implicit grab. The drag is handed to the compositor here, which is the only thing
        // that knows which window the pointer is over.
        let dragged_out = self
            .views
            .get(&window_id)
            .and_then(|view| view.window.mouse_manager.borrow_mut().take_statusline_drag_out());
        if let Some(window) = dragged_out {
            self.send_to_editor(EditorCommand::RequestPaneDrag { window });
        }

        // Message selection via mouse drag is a *client* overlay rendered by Neovide, not a
        // Neovim draw command. It can change on mouse move/release without new draw commands,
        // so force a redraw whenever the message selection state changes.
        let message_selection_needs_render = match overlay_event {
            OverlayEvent::Unchanged => false,
            OverlayEvent::MessageSelection(action) => {
                self.apply_message_selection_event(window_id, action)
            }
        };

        let mut should_render = true;
        let mut pending_focus_event: Option<bool> = None;
        let mut canvas_resized: Option<u64> = None;
        #[cfg(target_os = "macos")]
        let mut resized = false;

        {
            let Some(route) = self.views.get_mut(&window_id) else {
                return false;
            };
            let neovim_handler = &route.window.neovim_handler;

            match event {
                WindowEvent::CloseRequested => {
                    tracy_zone!("CloseRequested");
                    // Closing a window of a session that has others merges its canvas back
                    // into a remaining one; only the last window quits Neovim.
                    if self.views.len() > 1 {
                        self.close_view(window_id);
                    } else {
                        self.handle_quit(window_id);
                    }
                }
                WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                    tracy_zone!("ScaleFactorChanged");
                    self.handle_scale_factor_update(window_id, scale_factor);
                }
                WindowEvent::Resized { .. } => {
                    let mut skia_renderer = route.window.skia_renderer.borrow_mut();
                    skia_renderer.resize();
                    #[cfg(target_os = "macos")]
                    {
                        resized = true;
                        if let Some(macos_feature) = &mut route.window.macos_feature {
                            macos_feature.borrow_mut().handle_size_changed();
                        }
                    }
                    // A canvas that is not the base grid's has no size but the one this
                    // client reports, so every resize of its window is one to report.
                    canvas_resized = Some(route.canvas);
                }
                WindowEvent::DroppedFile(path) => {
                    tracy_zone!("DroppedFile");
                    let file_path = match path.into_os_string().into_string() {
                        Ok(path) => path,
                        Err(path) => {
                            log::warn!(
                                "Dropped file path is not valid UTF-8; skipping to avoid path corruption: {:?}",
                                path
                            );
                            return false;
                        }
                    };
                    send_ui(
                        ParallelCommand::FileDrop { path: file_path, tabs: None },
                        neovim_handler,
                    );
                }
                WindowEvent::Focused(focus) => {
                    tracy_zone!("Focused");
                    pending_focus_event = Some(focus);
                }
                WindowEvent::Occluded(occluded) if !occluded => {
                    tracy_zone!("Occluded");
                    // The compositor says this window can draw again. Whatever frame it asked
                    // for while it could not was dropped, and a dropped frame is what leaves
                    // the draw commands behind it buffered, so ask for one now instead of
                    // waiting for the stall timer to notice (`STALLED_RENDER`).
                    route.window.winit_window.request_redraw();
                }
                WindowEvent::Occluded(_) => {
                    tracy_zone!("Occluded");
                }
                WindowEvent::Moved(_) => {
                    tracy_zone!("Moved");
                    let window = route.window.winit_window.clone();
                    if let Some(vsync) = route.state.vsync.as_mut() {
                        vsync.update(&window);
                    }
                }
                WindowEvent::ThemeChanged(_) => {
                    tracy_zone!("ThemeChanged");
                    #[cfg(target_os = "macos")]
                    route.window.with_macos_feature(|feature| {
                        feature.refresh_scrollbar_appearance();
                        feature.refresh_inline_system_tabs();
                    });
                }
                #[cfg(target_os = "macos")]
                WindowEvent::TouchpadPressure { stage, .. } => {
                    tracy_zone!("TouchpadPressure");
                    route.window.handle_touchpad_pressure(stage);
                }
                WindowEvent::Ime(Ime::Enabled) => {
                    log::info!("Ime enabled");
                    route.state.ime_enabled = true;
                    self.update_ime_position(window_id, true);
                }
                WindowEvent::Ime(Ime::Disabled) => {
                    log::info!("Ime disabled");
                    route.state.ime_enabled = false;
                }
                _ => {
                    tracy_zone!("Unknown WindowEvent");
                    should_render = false;
                }
            }
        }

        #[cfg(target_os = "macos")]
        if resized {
            self.update_scrollbar_layout_from_window(window_id);
            self.sync_native_tabs_resize(window_id);
        }

        if let Some(canvas) = canvas_resized {
            self.report_canvas_size(canvas, window_id);
        }

        should_render |= message_selection_needs_render;

        if let Some(focus) = pending_focus_event {
            if focus {
                self.handle_focus_gained(window_id);
            } else {
                self.handle_focus_lost(window_id);
            }
        }

        self.ui_state >= UIState::FirstFrame && should_render
    }

    fn apply_message_selection_event(
        &mut self,
        window_id: WindowId,
        action: MessageSelectionEvent,
    ) -> bool {
        let Some(route) = self.views.get(&window_id) else {
            return false;
        };

        match action {
            MessageSelectionEvent::Outside => false,
            MessageSelectionEvent::Clear => {
                route.window.renderer.borrow_mut().set_message_selection(None);
                true
            }
            MessageSelectionEvent::Update(selection) => {
                route.window.renderer.borrow_mut().set_message_selection(Some(selection));
                true
            }
            MessageSelectionEvent::Finish(selection) => {
                self.copy_message_selection(window_id, selection);
                route.window.renderer.borrow_mut().set_message_selection(None);
                true
            }
        }
    }

    fn copy_message_selection(&self, window_id: WindowId, selection: MessageSelection) {
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let renderer = route.window.renderer.borrow();
        let Some(window) = renderer.rendered_windows.get(&selection.grid_id) else {
            return;
        };

        let height = window.grid_size.height;
        let width = window.grid_size.width;
        if height == 0 || width == 0 {
            return;
        }

        let max_row = height - 1;
        let max_col = width - 1;
        let start_row = selection.start.y.min(max_row);
        let end_row = selection.end.y.min(max_row);
        let (row_start, row_end) =
            if start_row <= end_row { (start_row, end_row) } else { (end_row, start_row) };

        let start_col = selection.start.x.min(max_col);
        let end_col = selection.end.x.min(max_col);
        let (col_start, col_end) =
            if start_col <= end_col { (start_col, end_col) } else { (end_col, start_col) };

        let mut lines = Vec::new();
        for row in row_start..=row_end {
            let row_start_col = if row == row_start { col_start } else { 0 };
            let row_end_col = if row == row_end { col_end } else { max_col };
            if let Some(line) = window.line_text_range(row, row_start_col, row_end_col) {
                lines.push(line);
            }
        }

        if lines.is_empty() || lines.iter().all(|line| line.is_empty()) {
            return;
        }

        let text = lines.join("\n");

        if let Some(clipboard) = self.clipboard.upgrade()
            && let Ok(mut clipboard) = clipboard.lock()
        {
            #[cfg(target_os = "linux")]
            let _ = clipboard.set_contents(text.clone(), "*");
            let _ = clipboard.set_contents(text, "+");
        }
    }

    pub fn handle_user_event(&mut self, event: EventPayload) {
        let EventPayload { payload, target } = event;
        let needs_window = matches!(payload, UserEvent::SettingsChanged(_));

        if needs_window && !self.has_routes_for_target(target) {
            return;
        }

        match payload {
            UserEvent::DrawCommandBatch(batch) => match target {
                EventTarget::View(session_id) => {
                    self.handle_draw_commands_for_session(session_id, batch)
                }
                EventTarget::Canvas(canvas) => self.handle_draw_commands_for_canvas(canvas, batch),
                _ => log::warn!("DrawCommandBatch event missing window/route target"),
            },
            UserEvent::WindowCommand(e) => {
                self.handle_window_command(target, e);
            }
            UserEvent::SettingsChanged(SettingsChanged::Window(e)) => {
                self.handle_window_settings_changed(target, e);
            }
            UserEvent::SettingsChanged(SettingsChanged::Renderer(e)) => {
                self.handle_render_settings_changed(target, e);
            }
            #[cfg(target_os = "macos")]
            UserEvent::MacShortcut(command) => {
                self.handle_mac_shortcut(command);
            }
            UserEvent::ShowProgressBar { update } => {
                self.handle_progress_bar(target, update);
            }
            UserEvent::StartTabDrag { title, foreground, background, buffer, may_tear_off } => {
                self.start_tab_drag(target, title, foreground, background, buffer, may_tear_off);
            }
            UserEvent::StartPaneDrag { window, title, foreground, background } => {
                self.start_pane_drag(target, window, title, foreground, background);
            }
            _ => {}
        }
    }

    /// Hands a dragged tab to the compositor, which carries it under the pointer from then
    /// on.
    ///
    /// The pill is a grid on the canvas the strip is on, so it cannot be drawn past the edge
    /// of that canvas. The compositor's own drag can: it draws an image of the tab over
    /// whatever is under the pointer, and it keeps the pointer for itself until the button is
    /// released, which the window hears about as `WindowEvent::OutgoingDragEnded`.
    fn start_tab_drag(
        &mut self,
        target: EventTarget,
        title: String,
        foreground: Option<Color4f>,
        background: Option<Color4f>,
        buffer: u64,
        may_tear_off: bool,
    ) {
        // The strip is drawn on a canvas of a view, which is the one the drag starts in.
        let EventTarget::Canvas(canvas) = target else {
            return;
        };
        let Some(window_id) = self.window_for_canvas(canvas) else {
            return;
        };
        let Some(view) = self.views.get(&window_id) else {
            return;
        };
        // Which tab is carried, and whether it may be torn off, is the editor's to say, and it
        // said both at the press. They are recorded before the drag is offered, because a
        // compositor that takes it holds the pointer, and one that cannot still has to know
        // when the tab leaves by hand.
        view.window.mouse_manager.borrow_mut().hold_tab_tear_off(may_tear_off, buffer);
        let winit_window = view.window.winit_window.clone();
        let (image, scale_factor) = {
            let mut renderer = view.window.renderer.borrow_mut();
            let scale_factor = renderer.os_scale_factor;
            (renderer.tab_drag_icon(&title, foreground, background), scale_factor)
        };
        let icon = image.and_then(|(size, rgba)| {
            let icon = Icon::from_rgba(rgba, size.width, size.height).ok()?;
            // The pointer holds the tab by its middle, as it holds the pill.
            let offset =
                dpi::PhysicalPosition::new(-((size.width / 2) as i32), -((size.height / 2) as i32));
            Some(DragIcon { icon, offset, scale_factor })
        });
        if !self.start_pill_drag(&winit_window, title, icon) {
            return;
        }
        // The compositor holds the pointer from here on, so the press the tab was picked with
        // is the last pointer event this window sees: the press is kept until the drag ends,
        // and that end is what drops the tab.
        if let Some(view) = self.views.get(&window_id) {
            view.window.mouse_manager.borrow_mut().carry_tab_with_compositor();
        }
    }

    /// Hands the window a statusline press is dragging to the compositor, as a tab is handed.
    ///
    /// A pane cannot be moved out of its OS window by the pointer events the press gets: the
    /// press holds an implicit grab, so every one of them is reported against the window it
    /// started in. The compositor's own drag is not grabbed that way — it names the window the
    /// pointer is over, and it names the one the drop happened over — so the gesture is handed
    /// over here, the moment the press leaves the window it belongs to.
    fn start_pane_drag(
        &mut self,
        target: EventTarget,
        window: u64,
        title: String,
        foreground: Option<Color4f>,
        background: Option<Color4f>,
    ) {
        let EventTarget::Canvas(canvas) = target else {
            return;
        };
        let Some(window_id) = self.window_for_canvas(canvas) else {
            return;
        };
        let Some(view) = self.views.get(&window_id) else {
            return;
        };
        let winit_window = view.window.winit_window.clone();
        let icon = {
            let mut renderer = view.window.renderer.borrow_mut();
            let scale_factor = renderer.os_scale_factor;
            renderer.tab_drag_icon(&title, foreground, background).and_then(|(size, rgba)| {
                let icon = Icon::from_rgba(rgba, size.width, size.height).ok()?;
                // The pointer holds the pill by its middle, as it holds a tab's.
                let offset = dpi::PhysicalPosition::new(
                    -((size.width / 2) as i32),
                    -((size.height / 2) as i32),
                );
                Some(DragIcon { icon, offset, scale_factor })
            })
        };
        if !self.start_pill_drag(&winit_window, title, icon) {
            return;
        }
        if let Some(view) = self.views.get(&window_id) {
            view.window.mouse_manager.borrow_mut().carry_pane_with_compositor(window);
        }
    }

    /// Hands a pill under the pointer to the compositor, which carries it from then on.
    ///
    /// Nothing reads what the drag carries: it exists for the image the compositor draws, and
    /// it ends with the release whichever window it is over. A window of this one still takes
    /// the offer, which is the only way a release over it arrives as a drop rather than as the
    /// same `leave` a drag that moved on sends. @return whether it started
    fn start_pill_drag(
        &mut self,
        winit_window: &winit::window::Window,
        title: String,
        icon: Option<DragIcon>,
    ) -> bool {
        match winit_window.start_drag(&["application/x-neovide-tab"], icon) {
            Ok(()) => {
                trace!("carrying the pill {title:?} with the compositor's drag");
                // Where the last drag was over is history: this one has not reported itself
                // anywhere yet, and a drop reads the record as its own position.
                self.drag_over = None;
                true
            }
            Err(error) => {
                trace!("no drag for the pill {title:?}: {error:?}");
                false
            }
        }
    }

    pub fn clear_renderer(&mut self, window_id: WindowId) {
        if let Some(route) = self.views.get(&window_id) {
            let mut renderer = route.window.renderer.borrow_mut();
            renderer.clear();
            #[cfg(target_os = "macos")]
            route.window.with_macos_feature_mut(|feature| {
                feature.apply_scrollbar_snapshot(&renderer);
            });
        }
    }

    pub fn draw_frame(&mut self, window_id: WindowId, dt: f32) {
        tracy_zone!("draw_frame");

        let content_rect = self.get_content_pixel_rect_from_window(window_id);
        let Some(route) = self.views.get_mut(&window_id) else {
            return;
        };
        let window = route.window.winit_window.clone();
        let Some(vsync) = route.state.vsync.as_mut() else {
            return;
        };

        {
            let mut renderer = route.window.renderer.borrow_mut();
            let mut skia_renderer = route.window.skia_renderer.borrow_mut();
            renderer.draw_frame(skia_renderer.canvas(), &content_rect, dt);

            if let Err(error) = skia_renderer.flush() {
                log::error!("Failed to flush frame: {error}");
                return;
            }

            {
                tracy_gpu_zone!("wait for vsync");
                vsync.wait_for_vsync();
            }

            skia_renderer.swap_buffers();
        }
        if self.ui_state == UIState::FirstFrame {
            window.set_visible(true);
            self.ui_state = UIState::Showing;
        }

        #[cfg(target_os = "macos")]
        route.window.with_macos_feature_mut(|feature| {
            let renderer = route.window.renderer.borrow();
            feature.update_scrollbar_from_renderer(&renderer, dt);
        });
        tracy_frame();
        tracy_gpu_collect();
    }

    pub fn refresh_rate_for_window(&self, window_id: WindowId, settings: &Settings) -> Option<f32> {
        let route = self.views.get(&window_id)?;
        let vsync = route.state.vsync.as_ref()?;
        Some(vsync.get_refresh_rate(&route.window.winit_window, settings))
    }

    pub fn request_redraw_for_window(&mut self, window_id: WindowId) -> Option<bool> {
        let route = self.views.get_mut(&window_id)?;
        let vsync = route.state.vsync.as_mut()?;
        if vsync.uses_winit_throttling() {
            vsync.request_redraw(&route.window.winit_window);
            Some(true)
        } else {
            Some(false)
        }
    }

    pub fn animate_frame(&mut self, window_id: WindowId, dt: f32) -> bool {
        tracy_zone!("animate_frame", 0);
        let route = match self.views.get(&window_id) {
            Some(route) => route,
            None => return false,
        };
        let mut renderer = route.window.renderer.borrow_mut();

        let grid_scale = renderer.grid_renderer.grid_scale;

        let res = renderer.animate_frame(
            &self.get_grid_rect_from_window(window_id, grid_scale, GridSize::default()),
            dt,
        );
        tracy_plot!("animate_frame", res as u8 as f64);
        renderer.prepare_lines(false);
        #[allow(clippy::let_and_return)]
        res
    }

    /// Opens the OS window that shows the session that asked for one.
    ///
    /// There is one connection, and it is what requests its window: Neovim attaches, the
    /// first draw batch says the screen should be shown, and this creates the view. Another
    /// window is another view of the same session, created by [`Self::create_view`].
    pub fn try_create_window(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: &EventLoopProxy<EventPayload>,
    ) {
        if self.ui_state != UIState::WaitingForWindowCreate {
            return;
        }

        let Some(session_id) = self.pending_window_creation.take() else {
            return;
        };

        self.create_view(event_loop, proxy, session_id, crate::editor::DEFAULT_CANVAS, None);
    }

    /// Opens an OS window showing `canvas` of the session. Launches nothing: the session is
    /// the connection, and this is one more place its layout is drawn.
    ///
    /// `position` is where the compositor should put it, for the windows this client opens on
    /// a gesture rather than the first one of a session.
    pub fn create_view(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: &EventLoopProxy<EventPayload>,
        session_id: SessionId,
        canvas: u64,
        position: Option<dpi::LogicalPosition<f64>>,
    ) -> Option<WindowId> {
        tracy_zone!("try_create_window");
        if let Some(position) = position {
            self.canvas_positions.insert(canvas, position);
        }

        let persisted_window_settings = load_last_window_settings().ok();
        let desired_window_size =
            determine_window_size(persisted_window_settings.as_ref(), &self.settings.clone());

        #[cfg(target_os = "macos")]
        let mut host_window_position: Option<winit::dpi::PhysicalPosition<i32>> = None;
        #[cfg(target_os = "macos")]
        let mut host_tab: Option<platform::HostTab> = None;

        let initial_inferred_theme = self
            .session
            .as_ref()
            .filter(|session| session.session_id == session_id)
            .and_then(|session| session.inferred_theme);
        let theme = self.get_theme_for(initial_inferred_theme);
        let maximized = matches!(desired_window_size, WindowSize::Maximized);
        let window_config = create_window(event_loop, maximized, "Neovide", &self.settings, theme);
        let window = Rc::new(window_config.window.clone());
        // Everything the view inherits from its session is read below, where the session is
        // taken; nothing is guessed here.

        let WindowSettings {
            input_ime,
            opacity,
            normal_opacity,
            window_blurred,
            fullscreen,
            #[cfg(target_os = "macos")]
            input_macos_option_key_is_meta,
            #[cfg(target_os = "macos")]
            macos_simple_fullscreen,

            #[cfg(target_os = "windows")]
            corner_preference,
            #[cfg(target_os = "windows")]
            title_background_color,
            #[cfg(target_os = "windows")]
            title_text_color,
            ..
        } = self.settings.get::<WindowSettings>();

        #[cfg(target_os = "macos")]
        let fullscreen = self.fullscreen_for_new_window(creating_initial_window, fullscreen);

        #[cfg(target_os = "macos")]
        let host_tab = host_tab.filter(|_| !fullscreen);

        // Capture per-route launch config before args is consumed into OpenMode.
        // For the initial window (args is None, uses OpenMode::Startup), pull from
        // CmdLineSettings so "New Window" can clone the initial invocation's config.
        #[cfg(target_os = "macos")]
        let route_launch_config =
            self.route_launch_config_for_window_creation(args.as_ref(), creating_initial_window);

        // The view takes a handle on the session's renderer and handler; the session keeps
        // them, because it outlives the window. It also has to exist by now: it is what
        // Neovim is attached to, and what asked for this window in the first place.
        let first_view = self.views.is_empty();
        let Some(session) =
            self.session.as_mut().filter(|session| session.session_id == session_id)
        else {
            log::warn!("No session for window {session_id:?}");
            return None;
        };
        let view_title = session.title.clone();
        let view_last_synced_grid_size = session.last_synced_grid_size;
        let view_inferred_theme = session.inferred_theme;
        let view_mouse_enabled = session.mouse_enabled;
        let should_apply_initial_window_size = session.should_show_observed;
        let view_font_changed_last_frame = session.font_changed_last_frame;
        let renderer = if first_view {
            // The first window shows what was drawn before it existed: the session's
            // renderer is where that content collected, and the two share it.
            session.renderer.clone()
        } else {
            // A canvas that appears later starts empty. The session's renderer holds the
            // content of the first canvas, which is not this window's to show.
            Rc::new(RefCell::new(Box::new(Renderer::new(
                1.0,
                Config::init(),
                self.settings.clone(),
            ))))
        };
        let neovim_handler = session.neovim_handler.clone();
        let view_pending_initial_window_size = session.pending_initial_window_size.clone();
        let view_cwd = session.cwd.clone();

        window.set_ime_allowed(input_ime);

        let scale_factor = window.scale_factor();
        {
            let mut renderer_ref = renderer.borrow_mut();
            renderer_ref.sync_scale_factor();
            renderer_ref.handle_os_scale_factor_change(scale_factor);
            if !first_view {
                // The font was reported before this renderer existed, and only the draw
                // stream carries it, so start from the session's rather than from none.
                let session_renderer = session.renderer.borrow();
                renderer_ref.inherit_font(&session_renderer);
            }
        }

        let mut pending_initial_window_size = None;
        let mut initial_pixel_size: Option<PhysicalSize<u32>> = None;
        match desired_window_size.clone() {
            WindowSize::Maximized => {}
            WindowSize::Grid(_) | WindowSize::NeovimGrid => {
                pending_initial_window_size = Some(desired_window_size.clone());
            }
            WindowSize::Size(window_size) => {
                initial_pixel_size = Some(window_size);
            }
        };
        if pending_initial_window_size.is_none() {
            pending_initial_window_size = view_pending_initial_window_size;
        }
        if !maximized && let Some(size) = initial_pixel_size {
            tracy_zone!("request_inner_size");
            let _ = window.request_inner_size(size);
        }

        #[cfg(target_os = "macos")]
        if let Some(position) = host_window_position {
            window.set_outer_position(position);
        }

        // A window opened on a gesture goes where that gesture left room for it, rather than
        // wherever the compositor decides to stack it.
        if let Some(position) = position {
            window.set_outer_position(position);
        }

        // Check that window is visible in some monitor, and reposition it if not.
        if let Ok(previous_position) = window.outer_position()
            && let Some(current_monitor) = window.current_monitor()
        {
            let monitor_position = current_monitor.position();
            let monitor_size = current_monitor.size();
            let monitor_width = monitor_size.width as i32;
            let monitor_height = monitor_size.height as i32;

            let window_position = previous_position;

            let window_size = window.outer_size();
            let window_width = window_size.width as i32;
            let window_height = window_size.height as i32;

            if window_position.x + window_width < monitor_position.x
                || window_position.y + window_height < monitor_position.y
                || window_position.x > monitor_position.x + monitor_width
                || window_position.y > monitor_position.y + monitor_height
            {
                window.set_outer_position(monitor_position);
            };
        }
        let logged_size = initial_pixel_size.unwrap_or_default();
        log::info!("Showing window size: {logged_size:#?}, maximized: {maximized}");
        let is_wayland = match window.window_handle() {
            Ok(handle) => matches!(handle.as_raw(), RawWindowHandle::Wayland(_)),
            Err(err) => {
                log::warn!("Failed to read window handle: {err}");
                false
            }
        };
        // On Wayland we can show the window now, since internally it's only shown after the first rendering
        // On the other platforms the window is shown after rendering to avoid flickering
        if is_wayland {
            window.set_visible(true);
        }

        let cmd_line_settings = self.settings.get::<CmdLineSettings>();
        let srgb = cmd_line_settings.srgb;
        let vsync_enabled = cmd_line_settings.vsync;
        let skia_renderer: Rc<RefCell<Box<dyn SkiaRenderer>>> = Rc::new(RefCell::new(
            create_skia_renderer(&window_config, srgb, vsync_enabled, self.settings.clone()),
        ));

        // Create a separate binding for the mutable borrow
        let window = skia_renderer.borrow_mut().window();
        window.set_title(&view_title);

        #[cfg(target_os = "windows")]
        platform::set_initial_window_appearance(
            &window,
            corner_preference,
            &title_background_color,
            &title_text_color,
        );

        let saved_inner_size = window.inner_size();

        log::info!(
            "window created (scale_factor: {:.4}, font_dimensions: {:?})",
            scale_factor,
            renderer.borrow().grid_renderer.grid_scale
        );

        window.set_blur(window_blurred && opacity.min(normal_opacity) < 1.0);

        #[cfg(target_os = "windows")]
        platform::set_window_backdrop(&window, window_blurred);

        if fullscreen {
            let handle = window.current_monitor();
            window.set_fullscreen(Some(Fullscreen::Borderless(handle)));
        }

        #[cfg(target_os = "windows")]
        platform::set_title_colors(&window, &title_background_color, &title_text_color);

        let skia_renderer_ref: &dyn SkiaRenderer = &**skia_renderer.borrow();
        let vsync =
            VSync::new(vsync_enabled, skia_renderer_ref, proxy.clone(), self.settings.clone());

        // It's important that this is created before the window is resized, since it can change the padding and affect the size
        self.ui_state =
            if should_apply_initial_window_size { UIState::FirstFrame } else { UIState::Initing };

        let mouse_manager = MouseManager::new(self.settings.clone());
        let mut mouse_manager = mouse_manager;
        mouse_manager.enabled = view_mouse_enabled;
        let mut state = ViewState::new();
        state.saved_inner_size = saved_inner_size;
        state.vsync = Some(vsync);
        state.inferred_theme = view_inferred_theme;
        state.font_changed_last_frame = view_font_changed_last_frame;
        let route = View {
            session_id,
            canvas,
            window: ViewWindow {
                renderer,
                skia_renderer: skia_renderer.clone(),
                winit_window: window.clone(),
                neovim_handler,
                mouse_manager: Rc::new(RefCell::new(Box::new(mouse_manager))),
                #[cfg(target_os = "macos")]
                macos_feature: Some(Rc::new(RefCell::new(Box::new(macos_feature)))),
                title: view_title,
                #[cfg(target_os = "macos")]
                document: view_document,
                last_applied_window_size: saved_inner_size,
                last_synced_grid_size: view_last_synced_grid_size,
            },
            cwd: view_cwd,
            pending_initial_window_size,
            state,
            #[cfg(target_os = "macos")]
            launch_config: route_launch_config,
        };
        self.views.insert(window.id(), route);
        #[cfg(target_os = "macos")]
        self.apply_document_state(window.id());
        self.apply_theme_for_window(window.id());
        set_active_route_handler(session_id);
        #[cfg(target_os = "macos")]
        {
            self.record_window_usage(window.id());
            self.set_macos_option_as_meta(window.id(), input_macos_option_key_is_meta);
            self.set_simple_fullscreen(window.id(), macos_simple_fullscreen);
        }

        if should_apply_initial_window_size {
            self.apply_pending_initial_window_size(window.id());
        }

        {
            tracy_zone!("request_redraw");
            window.request_redraw();
        }

        Some(window.id())
    }

    /// Where a window this client opens for itself goes, offset from the one it came from.
    ///
    /// Left to the compositor, a window lands on top of the one it was opened from: two
    /// windows of the same size in the same place read as one window that never opened.
    /// Stepping down and to the right keeps both in view, and each further window steps once
    /// more, so a stack of them walks that way. Nothing here knows where a dragged pointer was
    /// let go — winit reports no position outside a window — so the release point is
    /// approximated by the window it came from.
    ///
    /// Only a client that may place its own windows can use this. Wayland does not: winit's
    /// `set_outer_position` is a documented no-op there, and the one placement the protocol
    /// offers, `xdg_toplevel.move`, needs a button serial from the moving surface, which a
    /// window created this instant does not have. Under Wayland the compositor decides, and
    /// asks no one.
    fn cascade_position(&self, source: Option<WindowId>) -> Option<dpi::LogicalPosition<f64>> {
        let source = source
            .or_else(|| self.focused_views.iter().copied().next())
            .or_else(|| self.views.keys().copied().next())?;
        let window = &self.views.get(&source)?.window.winit_window;
        let scale = window.scale_factor();
        let origin = window.outer_position().ok()?.to_logical::<f64>(scale);
        let step = CASCADE_STEP * self.views.len() as f64;
        let mut position = dpi::LogicalPosition::new(origin.x + step, origin.y + step);
        // Stay on the monitor the source is on: a step off its corner would put the window
        // where the user cannot drag it back from.
        if let Some(monitor) = window.current_monitor() {
            let monitor_origin = monitor.position().to_logical::<f64>(scale);
            let monitor_size = monitor.size().to_logical::<f64>(scale);
            let size = window.outer_size().to_logical::<f64>(scale);
            let past_right = position.x + size.width > monitor_origin.x + monitor_size.width;
            let past_bottom = position.y + size.height > monitor_origin.y + monitor_size.height;
            if past_right || past_bottom {
                position = dpi::LogicalPosition::new(
                    monitor_origin.x + CASCADE_STEP,
                    monitor_origin.y + CASCADE_STEP,
                );
            }
        }
        Some(position)
    }

    /// The lowest canvas no window shows. Canvas 0 is the first window's.
    fn request_canvas(&self, use_for: CanvasUse) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        session.commands.send(EditorCommand::RequestCanvas(use_for));
    }

    /// Whether `window_id` shows the canvas Neovim's base grid is drawn on.
    ///
    /// Neovim has one UI, so it only ever resizes one grid: the canvas showing it is sized
    /// by Neovim, and every other canvas is sized by this client.
    fn shows_base_canvas(&self, window_id: WindowId) -> bool {
        self.views.get(&window_id).is_some_and(|route| route.canvas == DEFAULT_CANVAS)
    }

    /// Tells the editor how much grid space `canvas` has, as `window_id` shows it.
    ///
    /// A canvas other than the base grid's has no size of Neovim's: it is the cells that fit
    /// in the OS window, which are the view's to measure and the editor's to tile. The base
    /// grid's canvas is Neovim's to size — it reports it with `Resize` — and measuring it
    /// here would disagree by a row whenever the two round differently, which puts the
    /// layout on rows Neovim never draws.
    fn report_canvas_size(&self, canvas: u64, window_id: WindowId) {
        if canvas == DEFAULT_CANVAS {
            return;
        }
        self.send_canvas_size(canvas, window_id);
    }

    /// Reports how much grid space `canvas` has in `window_id`.
    ///
    /// The base canvas is left out by [`Self::report_canvas_size`] because Neovim sizes that
    /// one itself. A base canvas whose OS window was closed and opened again is the exception:
    /// nothing else says it is back, and the windows waiting to be drawn on it would wait for
    /// a canvas the editor never hears about.
    fn send_canvas_size(&self, canvas: u64, window_id: WindowId) {
        let Some(session) = self.session.as_ref() else {
            return;
        };
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let grid_scale = route.window.renderer.borrow().grid_renderer.grid_scale;
        let grid_size = self.get_grid_size_from_window(window_id, grid_scale, MIN_GRID_SIZE);
        log::trace!(
            "canvas {canvas} on {window_id:?}: {grid_size:?} inner {:?} cell {}x{}",
            route.state.saved_inner_size,
            grid_scale.width(),
            grid_scale.height()
        );
        session.commands.send(EditorCommand::SetCanvasSize {
            canvas,
            size: crate::editor::Size::new(grid_size.width as u64, grid_size.height as u64),
        });
    }

    /// Opens an OS window again for a canvas whose own was closed, where that one was.
    ///
    /// The canvas keeps its windows while it has nothing to draw them in, so this gives it the
    /// place back rather than the contents: the size report is what tells the editor that the
    /// canvas has a window again, and the windows that were waiting for one are laid out on it.
    pub fn reopen_canvas_view(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: &EventLoopProxy<EventPayload>,
        canvas: u64,
    ) {
        if self.views.values().any(|view| view.canvas == canvas) {
            return;
        }
        let Some(session_id) = self.session.as_ref().map(|session| session.session_id) else {
            return;
        };
        let position = match self.canvas_positions.get(&canvas).copied() {
            Some(position) => Some(position),
            None => self.cascade_position(None),
        };
        let Some(window_id) = self.create_view(event_loop, proxy, session_id, canvas, position)
        else {
            log::warn!("canvas {canvas} asked for its OS window back and got none");
            return;
        };
        self.send_canvas_size(canvas, window_id);
        if let Some(session) = self.session.as_ref() {
            redraw_everything(&session.neovim_handler);
        }
        // As with a popout and a tear-off, the session already passed its first frame: nothing
        // has been drawn into this window yet, so it is shown and asked to draw itself.
        if let Some(view) = self.views.get(&window_id) {
            view.window.winit_window.set_visible(true);
            view.window.winit_window.request_redraw();
        }
    }

    /// Asks for an OS window of its own for the window the cursor is in, or for `window`.
    ///
    /// The canvas is the editor's to name, and the window is opened when it answers: see
    /// [`Self::grant_canvas`].
    pub fn popout_window(&mut self, window: Option<u64>) {
        self.request_canvas(CanvasUse::Popout { window });
    }

    /// Opens an OS window on a canvas the editor granted, and tells the editor what it is for.
    ///
    /// A canvas id is the editor's to give: a canvas keeps its memory after its OS window is
    /// closed, so the window layer asking for one by name is what keeps a new canvas from
    /// being handed an id another one is still remembered under.
    pub fn grant_canvas(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: &EventLoopProxy<EventPayload>,
        canvas: u64,
        use_for: CanvasUse,
    ) {
        let Some(session_id) = self.session.as_ref().map(|session| session.session_id) else {
            return;
        };
        let position = self.cascade_position(None);
        let Some(window_id) = self.create_view(event_loop, proxy, session_id, canvas, position)
        else {
            log::warn!("canvas {canvas} was granted and no OS window was made for it");
            return;
        };
        self.report_canvas_size(canvas, window_id);
        let Some(session) = self.session.as_ref() else {
            return;
        };
        match use_for {
            CanvasUse::TearOff { window, buffer } => {
                session.commands.send(EditorCommand::TearOffTab { window, buffer, canvas });
            }
            CanvasUse::Popout { window: Some(window) } => {
                // A canvas opened for the drag has no panes yet: the window it was opened
                // for takes the whole of it, which is the place it was dropped on.
                session.commands.send(EditorCommand::MoveWindowToCanvas {
                    window,
                    canvas,
                    at: None,
                });
            }
            CanvasUse::Popout { window: None } => {
                session.commands.send(EditorCommand::MoveCurrentWindowToCanvas(canvas));
            }
        }
        // The session passed `UIState::FirstFrame` with its first window, so the draw path does
        // not show this one: nothing has been drawn into it, and Neovim holds none of its cells.
        redraw_everything(&session.neovim_handler);
        if let Some(view) = self.views.get(&window_id) {
            view.window.winit_window.set_visible(true);
            view.window.winit_window.request_redraw();
        }
    }

    /// Opens an OS window of its own for a tab dragged out of its group.
    ///
    /// The new OS window starts with an empty canvas: a canvas only gains windows by taking
    /// them from another one, so the editor is asked to move the tab there, which for a
    /// group's last tab means moving the window itself.
    ///
    /// `source` is the view the drag started in. It is where the compositor puts the new
    /// window if nothing else does, and it is the one window the tab did not land on.
    pub fn tear_off_tab(&mut self, window: u64, buffer: u64) {
        self.request_canvas(CanvasUse::TearOff { window, buffer });
    }

    /// Reports a tab dragged out of its window as let go of, over `window_id`.
    ///
    /// The release reached that window, so it is the one the tab was let go over: which
    /// window that is only has to be worked out for a drag the compositor carried, where the
    /// release reaches no window at all.
    /// @return whether this release was the end of such a drag
    fn handle_dropped_tab(&mut self, window_id: WindowId, event: &WindowEvent) -> bool {
        let WindowEvent::MouseInput {
            button: MouseButton::Left,
            state: ElementState::Released,
            ..
        } = event
        else {
            return false;
        };
        self.begin_tab_drop(window_id, Some(window_id))
    }

    /// Has the window a drag left report the tab it carried as let go of.
    ///
    /// The release does not reach a window the drag left, so it hears about the end of it
    /// from the platform, together with the window the drop happened over — the target said
    /// so when the drop was performed. That is the whole answer, so the tab is placed here
    /// rather than waiting to be claimed.
    /// @return whether this event ended such a drag
    fn handle_dropped_tab_end(&mut self, window_id: WindowId, event: &WindowEvent) -> bool {
        let WindowEvent::OutgoingDragEnded { over } = event else {
            return false;
        };
        // Whichever the press picked: a tab, or the window the statusline belongs to.
        self.begin_pane_drop(window_id, *over) || self.begin_tab_drop(window_id, *over)
    }

    /// A drag the compositor carries is over `window_id`, at `position` inside it.
    ///
    /// Only a gesture of this client's is worth remembering: the drag events arrive for any
    /// drag over a window, from any application. A tab's pane is the pane it would land in, so
    /// the editor is told to say which one that is, and the hint follows the pointer — but only
    /// over another OS window. Over the one the drag started in there is nothing to be said:
    /// its strip is on screen and is what the tab goes back on, and the hint would be drawn over
    /// exactly that strip. A window carried by a statusline press has no hint at all, but the
    /// position is still where it would be split, so it is recorded either way.
    fn drag_over(&mut self, window_id: WindowId, position: PhysicalPosition<f64>) {
        let tab = self.tab_drag_in_flight();
        if !tab && !self.pane_drag_in_flight() {
            return;
        }
        self.drag_over = Some(DragOverAt { window: window_id, position });
        if !tab {
            return;
        }
        // A tab drag that has left its own window — over the title bar and back, say — is
        // still that window's tab, and it goes back on its strip rather than asking where in
        // that window it would land.
        if self.tab_drag_source() == Some(window_id) {
            self.send_to_editor(EditorCommand::HideTabDrop);
            return;
        }
        let Some(view) = self.views.get(&window_id) else {
            return;
        };
        let canvas = view.canvas;
        let scale = view.window.renderer.borrow().grid_renderer.grid_scale;
        let at = (position.x as f32 / scale.width(), position.y as f32 / scale.height());
        self.send_to_editor(EditorCommand::ShowTabDrop { canvas, at });
    }

    /// The drag that was over `window_id` left it, or was let go of over it.
    ///
    /// Where the drag was is kept: the drop that ends the gesture reads it, and a compositor
    /// that performs the drop sends this leave before the source hears the drag is over, so
    /// clearing it here would be clearing the answer the drop needs. The record is emptied
    /// when the next drag starts and when a drop has read it. The hint is not kept, because
    /// it is about the pointer being there now.
    fn tab_drag_left(&mut self, window_id: WindowId) {
        if self.drag_over.is_none_or(|over| over.window == window_id) {
            self.send_to_editor(EditorCommand::HideTabDrop);
        }
    }

    /// Whether a window of this session is carrying a tab the compositor drew.
    ///
    /// The drag events arrive for any drag over a window, from any application: only one of
    /// ours is a tab that would land in a pane.
    fn tab_drag_in_flight(&self) -> bool { self.tab_drag_source().is_some() }

    /// The window whose strip the tab the compositor carries was lifted from.
    fn tab_drag_source(&self) -> Option<WindowId> {
        self.views
            .iter()
            .find(|(_, view)| view.window.mouse_manager.borrow().carries_tab())
            .map(|(window_id, _)| *window_id)
    }

    /// Whether a window of this session is carrying a pane the compositor drew.
    ///
    /// A statusline press that left its window moves that window, and the drag the compositor
    /// carries is the only report of where the pointer — and so the drop — is.
    fn pane_drag_in_flight(&self) -> bool {
        self.views.values().any(|view| view.window.mouse_manager.borrow().carries_pane())
    }

    /// Hands a command to the editor, when there is one to hand it to.
    fn send_to_editor(&self, command: EditorCommand) {
        if let Some(session) = self.session.as_ref() {
            session.commands.send(command);
        }
    }

    /// Places the tab a drag carried where it was let go of.
    ///
    /// `over` is the window the drop happened on, from the platform: with it the tab is
    /// placed here, at the last position the drag reported inside that window. A drop over no
    /// window of this one is a tear-off, and that is the gesture's other answer rather than a
    /// failure, so it happens now too.
    ///
    /// A drop over the window the press started in puts the tab back on its strip, at the cell
    /// it was let go of: that is a drag that left the window — over the title bar, say — and
    /// came back, and the tab is still that window's.
    /// @return whether this ended a drag of a tab
    fn begin_tab_drop(&mut self, window_id: WindowId, over: Option<WindowId>) -> bool {
        let dropped = self
            .views
            .get(&window_id)
            .and_then(|view| view.window.mouse_manager.borrow_mut().take_dropped_tab());
        let Some(dropped) = dropped else {
            return false;
        };
        // The tab is let go of outside its window, so the release never reaches the mouse
        // manager: the pill it was carried in ends here.
        if let Some(session) = self.session.as_ref() {
            session.neovim_handler.send_redraw_event(RedrawEvent::TabDrag(TabDrag::End));
        }
        match over {
            // Let go of over a window of this session: that is the window it lands on, and it
            // is where the drag was last reported inside it.
            Some(over) => {
                // Where inside that window the drag was last reported, read before the state
                // the report set is cleared.
                let at =
                    self.drag_over.filter(|over_at| over_at.window == over).map(|at| at.position);
                self.drag_over = None;
                self.send_to_editor(EditorCommand::HideTabDrop);
                if over == window_id {
                    // Back over the window the press was in. The compositor carried this drag
                    // from the moment the pill left the window, so there is no strip under the
                    // pointer to read: the cell the drag last reported inside this window is
                    // where the tab goes, which is where it would have gone for a release.
                    trace!("tab {} let go of over its own window", dropped.buffer);
                    if let (Some(at), Some(view)) = (at, self.views.get(&window_id)) {
                        let canvas = view.canvas;
                        let scale = view.window.renderer.borrow().grid_renderer.grid_scale;
                        let at = (at.x as f32 / scale.width(), at.y as f32 / scale.height());
                        self.send_to_editor(EditorCommand::TabDropOnWindow {
                            window: dropped.window,
                            buffer: dropped.buffer,
                            canvas,
                            at,
                        });
                    }
                    return true;
                }
                self.move_tab_to_view(over, dropped.window, dropped.buffer, at);
                true
            }
            // Let go of over nothing at all: the gesture is a tear-off, which is what an OS
            // window is opened for.
            None => {
                self.drag_over = None;
                self.send_to_editor(EditorCommand::HideTabDrop);
                if !dropped.may_tear_off {
                    // A tear-off would take the window itself, and the canvas it came from
                    // has nothing else to draw: the tab goes back on its strip.
                    trace!(
                        "the tab of window {} stays: nothing would be left on its canvas",
                        dropped.window
                    );
                    return true;
                }
                self.tear_off_tab(dropped.window, dropped.buffer);
                true
            }
        }
    }

    /// Moves a tab into the pane of `over` it was let go of over, at `at` inside it.
    ///
    /// `at` is the last position the drag stream reported inside that window, which is where
    /// the pointer was when the drop happened: no window has to be asked for it.
    fn move_tab_to_view(
        &mut self,
        over: WindowId,
        window: u64,
        buffer: u64,
        at: Option<PhysicalPosition<f64>>,
    ) {
        let Some(view) = self.views.get(&over) else {
            return;
        };
        let canvas = view.canvas;
        let scale = view.window.renderer.borrow().grid_renderer.grid_scale;
        let at = at.map(|at| (at.x as f32 / scale.width(), at.y as f32 / scale.height()));
        trace!("tab {buffer} of window {window} let go of on canvas {canvas} at {at:?}");
        self.send_to_editor(EditorCommand::MoveTabToCanvas { window, buffer, canvas, at });
        if let Some(session) = self.session.as_ref() {
            redraw_everything(&session.neovim_handler);
        }
        if let Some(view) = self.views.get(&over) {
            view.window.winit_window.request_redraw();
        }
    }

    /// Moves the window a statusline press was carrying to the canvas it was let go of over.
    ///
    /// The compositor carried the drag, so the release never reached this window: it ends with
    /// the report that names the window the drop happened over, which is the answer the press
    /// could not give. Over its own window, or over nothing, the window stays where it is.
    ///
    /// Where inside that window it was let go of comes from the same drag, and it is what
    /// decides the place the window takes there — the side of the pane the pointer was nearest.
    /// @return whether this ended such a drag
    fn begin_pane_drop(&mut self, window_id: WindowId, over: Option<WindowId>) -> bool {
        let dropped = self
            .views
            .get(&window_id)
            .and_then(|view| view.window.mouse_manager.borrow_mut().take_dropped_pane());
        let Some(window) = dropped else {
            return false;
        };
        let Some(over) = over else {
            trace!("window {window} let go of over no window of this one");
            return true;
        };
        if over == window_id {
            trace!("window {window} let go of where it was");
            return true;
        }
        let Some(view) = self.views.get(&over) else {
            return true;
        };
        let canvas = view.canvas;
        // Where the drag last reported itself inside that window: the release is the
        // compositor's, so the position it stopped at is the drop's own answer.
        let scale = view.window.renderer.borrow().grid_renderer.grid_scale;
        let at = self.drag_over.filter(|over_at| over_at.window == over).map(|at| {
            (at.position.x as f32 / scale.width(), at.position.y as f32 / scale.height())
        });
        self.drag_over = None;
        trace!("window {window} dropped on canvas {canvas} at {at:?}");
        if let Some(session) = self.session.as_ref() {
            session.commands.send(EditorCommand::MoveWindowToCanvas { window, canvas, at });
            redraw_everything(&session.neovim_handler);
        }
        if let Some(view) = self.views.get(&over) {
            view.window.winit_window.request_redraw();
        }
        true
    }

    /// Closes the OS window that showed a canvas no window is left on.
    ///
    /// There is nothing to merge back: the view lost its last window, so it has nothing to
    /// draw. The last view is kept, because the session needs a window to draw on.
    pub fn close_canvas(&mut self, canvas: u64) {
        if self.views.len() <= 1 {
            self.reopen_canvas(canvas);
            return;
        }
        let Some(window_id) = self.window_for_canvas(canvas) else {
            return;
        };
        if let Some(view) = self.views.remove(&window_id) {
            self.focused_views.remove(&window_id);
            // The window goes away with the view; its GL context dies with it, which is
            // safe because every window shares one display and no window owns it.
            drop(view);
        }
    }

    /// Gives the canvas of the last view something to draw again.
    ///
    /// The window that showed it went away with the canvas, and the session needs one, so
    /// the OS window is kept and Neovim is asked for an empty buffer. The window that takes
    /// it is left to the frame check: a window the server tiles that no tree holds is what
    /// it puts back, on the canvas that is left. The size is reported here because the
    /// report is what makes a canvas — without it the window has nowhere to be placed and
    /// the OS window keeps whatever it last drew.
    fn reopen_canvas(&mut self, canvas: u64) {
        let Some(window_id) = self.window_for_canvas(canvas) else {
            return;
        };
        let grid_scale = {
            let Some(route) = self.views.get(&window_id) else {
                return;
            };
            route.window.renderer.borrow().grid_renderer.grid_scale
        };
        let grid_size = self.get_grid_size_from_window(window_id, grid_scale, MIN_GRID_SIZE);
        let Some(session) = self.session.as_ref() else {
            return;
        };
        session.commands.send(EditorCommand::SetCanvasSize {
            canvas,
            size: crate::editor::Size::new(grid_size.width as u64, grid_size.height as u64),
        });
        send_ui(ParallelCommand::FreshBuffer, &session.neovim_handler);
    }

    /// Closes a window of a session that has others: its canvas merges back into one.
    fn close_view(&mut self, window_id: WindowId) {
        let Some(view) = self.views.remove(&window_id) else {
            return;
        };
        self.focused_views.remove(&window_id);
        let canvas = view.canvas;
        let into = self
            .views
            .values()
            .map(|view| view.canvas)
            .min()
            .unwrap_or(crate::editor::DEFAULT_CANVAS);
        // The window goes away with the view. Its GL context dies with it, which is safe
        // because every window shares one display and no window owns it.
        drop(view);
        if let Some(session) = self.session.as_ref() {
            session.commands.send(EditorCommand::MergeTabsIntoCanvas { from: canvas, into });
            redraw_everything(&session.neovim_handler);
        }
    }

    pub fn handle_draw_commands(&mut self, window_id: WindowId, batch: Vec<DrawCommand>) {
        tracy_zone!("handle_draw_commands");
        let Some(route) = self.views.get(&window_id) else {
            return;
        };

        let mut handle_draw_commands_result = {
            let mut renderer = route.window.renderer.borrow_mut();
            let result = renderer.handle_draw_commands(batch);
            #[cfg(target_os = "macos")]
            route.window.apply_draw_command_result(&renderer, &result);

            result
        };

        flush_startup_messages_if_ready(
            &mut handle_draw_commands_result,
            &route.window.neovim_handler,
        );

        if let Some(route) = self.views.get_mut(&window_id) {
            route.state.font_changed_last_frame |= handle_draw_commands_result.font_changed;
        }

        if self.ui_state == UIState::Initing && handle_draw_commands_result.should_show {
            log::info!("Showing the Window");
            self.ui_state = UIState::FirstFrame;
        }

        if handle_draw_commands_result.should_show {
            self.apply_pending_initial_window_size(window_id);
        }
    }

    pub fn handle_draw_commands_for_session(
        &mut self,
        session_id: SessionId,
        batch: Vec<DrawCommand>,
    ) {
        if let Some(window_id) = self.view_for_session(session_id) {
            self.handle_draw_commands(window_id, batch);
            return;
        }

        let Some(session) =
            self.session.as_mut().filter(|session| session.session_id == session_id)
        else {
            return;
        };

        let mut handle_draw_commands_result = {
            let mut renderer = session.renderer.borrow_mut();
            renderer.handle_draw_commands(batch)
        };

        session.font_changed_last_frame |= handle_draw_commands_result.font_changed;
        flush_startup_messages_if_ready(&mut handle_draw_commands_result, &session.neovim_handler);

        if handle_draw_commands_result.should_show {
            session.should_show_observed = true;
            if self.ui_state == UIState::Initing {
                log::info!("View ready for initial window creation");
                self.pending_window_creation = Some(session_id);
                self.ui_state = UIState::WaitingForWindowCreate;
            }
        }
    }

    fn apply_pending_initial_window_size(&mut self, window_id: WindowId) {
        let pending = match self.views.get(&window_id) {
            Some(route) => match &route.pending_initial_window_size {
                Some(value) => value.clone(),
                None => return,
            },
            None => return,
        };

        let window = match self.views.get(&window_id) {
            Some(route) => route.window.winit_window.clone(),
            None => return,
        };

        match pending {
            WindowSize::Grid(grid_size) => {
                let window_size = self.get_window_size_from_grid(window_id, &grid_size);
                let _ = window
                    .request_inner_size(PhysicalSize::new(window_size.width, window_size.height));
            }
            WindowSize::NeovimGrid => {
                let grid_size = match self.views.get(&window_id) {
                    Some(route) => {
                        let renderer = route.window.renderer.borrow();
                        renderer.get_grid_size()
                    }
                    None => return,
                };
                let window_size = self.get_window_size_from_grid(window_id, &grid_size);
                let _ = window
                    .request_inner_size(PhysicalSize::new(window_size.width, window_size.height));
            }
            WindowSize::Size(size) => {
                let _ = window.request_inner_size(size);
            }
            WindowSize::Maximized => {
                window.set_maximized(true);
            }
        }

        if let Some(route) = self.views.get_mut(&window_id) {
            route.pending_initial_window_size = None;
        }
    }

    /// Stage a neovim-requested switch until `NeovimExited` for this route. The
    /// route may still be a `Session` with no window. Keep its renderer and
    /// grid intact while waiting. A restart can fail to quit the old server.
    pub fn queue_session_transition(
        &mut self,
        session_id: SessionId,
        request_id: u64,
        transition: SessionTransition,
    ) {
        let grid_size = if let Some(window_id) = self.view_for_session(session_id) {
            match self.views.get(&window_id) {
                Some(route) => route.window.renderer.borrow().get_grid_size(),
                None => return,
            }
        } else {
            let Some(session) =
                self.session.as_ref().filter(|session| session.session_id == session_id)
            else {
                return;
            };
            session.renderer.borrow().get_grid_size()
        };

        self.pending_transition
            .insert(session_id, TransitionRequest { request_id, transition, grid_size });
    }

    /// Discard only the pending restart whose ID matches a probe response from
    /// the surviving old server. A later transition on the same route keeps its
    /// place in the queue.
    pub fn cancel_aborted_restart(&mut self, session_id: SessionId, request_id: u64) {
        self.pending_transition.cancel_aborted_restart(session_id, request_id);
    }

    /// Clear the old renderer after a replacement session attaches. A failed
    /// connection can still return to the previous server, whose redraw may
    /// contain only cells changed since the UI detached. Resetting the attr
    /// `last_synced_grid_size` makes the next window update resize a new server
    /// even when the dimensions are unchanged.
    fn prepare_route_for_transition(&mut self, session_id: SessionId) {
        if let Some(window_id) = self.view_for_session(session_id) {
            self.clear_renderer(window_id);
            if let Some(route) = self.views.get_mut(&window_id) {
                route.window.last_synced_grid_size = None;
            }
        } else if let Some(session) =
            self.session.as_mut().filter(|session| session.session_id == session_id)
        {
            session.renderer.borrow_mut().clear();
            session.last_synced_grid_size = None;
        }
    }

    fn attach_neovim_route(
        &mut self,
        session_id: SessionId,
        grid_size: GridSize<u32>,
        target: SessionTarget<'_>,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> anyhow::Result<()> {
        let handler =
            self.neovim_handler_for_route(session_id).context("Missing neovim handler")?;
        let cwd = self.view_cwd(session_id);
        // A missing runtime cannot attach the replacement. Leave the old
        // renderer untouched until the exit handler removes this route.
        if self.runtime.is_none() {
            anyhow::bail!("Missing neovim runtime");
        }

        self.runtime.as_mut().expect("runtime checked above").replace_session(
            session_id,
            proxy.clone(),
            handler,
            grid_size,
            self.settings.clone(),
            target,
            cwd.as_deref(),
        )
    }

    fn view_cwd(&self, session_id: SessionId) -> Option<PathBuf> {
        if let Some(window_id) = self.view_for_session(session_id) {
            return self.views.get(&window_id).and_then(|route| route.cwd.clone());
        }

        self.session
            .as_ref()
            .filter(|session| session.session_id == session_id)
            .and_then(|session| session.cwd.clone())
    }

    /// Reattach to the previous server when a requested connection fails. Neovim
    /// closes the old RPC channel before checking the destination. The previous
    /// address is only a retry hint. Ordinary `:connect` keeps that server
    /// running, while `:connect!` may stop it. A request without a distinct
    /// previous address returns the initial connection error.
    fn retry_previous_server(
        &mut self,
        session_id: SessionId,
        request: &TransitionRequest,
        connect_error: anyhow::Error,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> anyhow::Result<()> {
        let Some((address, previous_address)) = request.transition.connect_retry_addresses() else {
            return Err(connect_error);
        };

        let fallback = SessionTransition::Connect {
            address: previous_address.to_owned(),
            previous_address: None,
        };

        let recovery = self.attach_neovim_route(
            session_id,
            request.grid_size,
            SessionTarget::Transition(&fallback),
            proxy,
        );

        if let Err(recovery_error) = recovery {
            return Err(connect_error.context(format!(
                "Could not reconnect to previous server {previous_address:?}: {recovery_error:#}"
            )));
        }

        // The previous server may send only incremental redraws on reattach.
        // Then we keep its last rendered frame so unchanged cells stay visible.
        let message = format!(
            "Could not connect to {address:?}: {connect_error:#}. \
             Reconnected to {previous_address:?}."
        );

        self.report_recovered_connect(
            session_id,
            message,
            "Could not connect. Reconnected to previous server.",
            proxy,
        );

        Ok(())
    }

    /// Start a blank embedded session after failed connect recovery. `:connect!`
    /// may stop the previous server before we check out the new address. This
    /// fallback keeps the route usable when the requested server and any known
    /// previous server cannot be reached. It cannot restore buffers from the
    /// server that exited. Restart does not take this path.
    fn start_fresh_session_after_connect(
        &mut self,
        session_id: SessionId,
        request: &TransitionRequest,
        connect_error: anyhow::Error,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> anyhow::Result<()> {
        if !matches!(request.transition, SessionTransition::Connect { .. }) {
            return Err(connect_error);
        }

        let recovery = self.attach_neovim_route(
            session_id,
            request.grid_size,
            SessionTarget::FreshEmbedded,
            proxy,
        );

        if let Err(recovery_error) = recovery {
            return Err(connect_error
                .context(format!("Could not start a new neovim session: {recovery_error:#}")));
        }

        // A new embedded process cannot use the old frame so we clear after
        // attachment succeeds before its redraws reach the renderer.
        self.prepare_route_for_transition(session_id);

        let address = request.transition.address();
        let message = format!(
            "Could not connect to {address:?}: {connect_error:#}. \
             Started a new local neovim session."
        );

        self.report_recovered_connect(
            session_id,
            message,
            "Could not connect. Started a new local session.",
            proxy,
        );

        Ok(())
    }

    fn report_recovered_connect(
        &self,
        session_id: SessionId,
        message: String,
        summary: &str,
        proxy: &EventLoopProxy<EventPayload>,
    ) {
        log::error!("{message}");
        if cfg!(target_os = "linux")
            && let Some(handler) = self.neovim_handler_for_route(session_id)
        {
            // The recovered session can show its own error. A separate OpenGL
            // window can crash the active renderer on Wayland.
            send_ui(ParallelCommand::ShowErrorStatus { message: summary.to_owned() }, &handler);
            return;
        }

        let notice = UserEvent::NeovimTransitionRecovered { message };
        let event = EventPayload::for_route(notice, session_id);
        let _ = proxy.send_event(event);
    }

    /// Consume the pending transition after the old session exits. A failed
    /// connect tries the previous server if its address is distinct. If that
    /// fails or no address is known, a new embedded session keeps the route
    /// usable. Restart only tries its requested server. The route is removed
    /// after every applicable recovery attempt fails.
    fn finish_pending_transition(
        &mut self,
        session_id: SessionId,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> Option<Result<(), TransitionFailure>> {
        let request = self.pending_transition.take(session_id)?;
        let result = self.attach_neovim_route(
            session_id,
            request.grid_size,
            SessionTarget::Transition(&request.transition),
            proxy,
        );

        // A failed attach may still recover the old screen. Reattaching to
        // the previous address may redraw only changed cells.
        if result.is_ok() && !request.transition.reuses_previous_address() {
            self.prepare_route_for_transition(session_id);
        }

        let result = result.or_else(|connect_error| {
            self.retry_previous_server(session_id, &request, connect_error, proxy)
        });

        let result = result.or_else(|connect_error| {
            self.start_fresh_session_after_connect(session_id, &request, connect_error, proxy)
        });

        Some(result.map_err(|cause| TransitionFailure { transition: request.transition, cause }))
    }

    /// Finish a switch for a route with a window, or hide and remove the window
    /// after the old session reports exit without a usable replacement.
    pub fn handle_neovim_exit(
        &mut self,
        window_id: WindowId,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> Option<TransitionFailure> {
        let transition = self
            .session_for_view(window_id)
            .and_then(|session_id| self.finish_pending_transition(session_id, proxy));

        let transition_error = match transition {
            Some(Ok(())) => return None,
            Some(Err(error)) => Some(error),
            None => None,
        };

        let session_id = self.session_for_view(window_id);
        // What ended is the connection, not one of its windows: a session can be shown by
        // several OS windows, and every one of them has nothing left to draw. A view left
        // behind would go on taking input for a connection that is gone, and answer it with
        // an error instead of closing.
        let ended: Vec<WindowId> = match session_id {
            Some(session_id) => self
                .views
                .iter()
                .filter(|(_, view)| view.session_id == session_id)
                .map(|(window_id, _)| *window_id)
                .collect(),
            None => vec![window_id],
        };
        for window_id in ended {
            let Some(route) = self.views.remove(&window_id) else {
                continue;
            };
            let window = route.window.winit_window.clone();
            window.set_visible(false);
            self.focused_views.remove(&window_id);

            #[cfg(target_os = "macos")]
            {
                self.window_navigation.window_mru.retain(|id| *id != window_id);
                if self.window_navigation.focus_return_target == Some(window_id) {
                    self.window_navigation.focus_return_target = None;
                }
            }

            drop(route);
        }

        if self.views.is_empty() {
            self.ui_state = UIState::Initing;
        }

        // What ended is the connection, not one of its windows: a session with no view
        // left is not a state that persists, so it goes with the last one.
        if let Some(session_id) = session_id
            && self.view_for_session(session_id).is_none()
        {
            self.session.take().filter(|session| session.session_id == session_id);
            unregister_route_handler(session_id);
            if self.pending_window_creation == Some(session_id) {
                self.pending_window_creation = None;
            }
        }

        transition_error
    }

    /// Apply the session-exit decision even before a route has a window. Window
    /// views use `handle_neovim_exit`. A still-pending `Session` is kept on
    /// successful attachment or removed when no replacement exists.
    pub fn handle_neovim_exit_route(
        &mut self,
        session_id: SessionId,
        proxy: &EventLoopProxy<EventPayload>,
    ) -> Option<TransitionFailure> {
        if let Some(window_id) = self.view_for_session(session_id) {
            let error = self.handle_neovim_exit(window_id, proxy);
            if self.view_for_session(session_id).is_none() {
                unregister_route_handler(session_id);
            }
            return error;
        }

        let transition_error = match self.finish_pending_transition(session_id, proxy) {
            Some(Ok(())) => return None,
            Some(Err(error)) => Some(error),
            None => None,
        };

        self.session.take().filter(|session| session.session_id == session_id);
        unregister_route_handler(session_id);

        if self.pending_window_creation == Some(session_id) {
            self.pending_window_creation = None;
        }

        if self.views.is_empty() && self.session.is_none() {
            self.ui_state = UIState::Initing;
        }

        transition_error
    }

    pub fn handle_window_config_changed(&mut self, config: WindowHotReloadConfigs) {
        match config {
            WindowHotReloadConfigs::TitleHidden(title_hidden) => {
                self.handle_config_title_hidden_changed(title_hidden);
            }
            WindowHotReloadConfigs::MouseCursorIcon(mouse_cursor_icon) => {
                self.handle_config_mouse_cursor_icon_changed(mouse_cursor_icon);
            }
            WindowHotReloadConfigs::Geometry(geometry) => {
                self.handle_config_geometry_changed(geometry);
            }
        }
    }

    pub fn handle_renderer_config_changed(&mut self, config: RendererHotReloadConfigs) {
        let Some(route) = self.focused_route_mut() else {
            return;
        };

        let mut renderer = route.window.renderer.borrow_mut();
        renderer.handle_config_changed(config);
        route.state.font_changed_last_frame = true;
    }

    fn handle_config_title_hidden_changed(&mut self, title_hidden: Option<bool>) {
        let title_hidden = title_hidden.unwrap_or(false);
        let mut cmd_line_settings = self.settings.get::<CmdLineSettings>();
        if cmd_line_settings.title_hidden == title_hidden {
            return;
        }

        cmd_line_settings.title_hidden = title_hidden;
        self.settings.set(&cmd_line_settings);

        #[cfg(target_os = "macos")]
        {
            let window_ids: Vec<WindowId> = self.views.keys().copied().collect();
            for window_id in window_ids {
                if let Some(macos_feature) = self.macos_feature_for_window(window_id) {
                    macos_feature.borrow_mut().set_title_hidden(title_hidden);
                }
            }
        }
    }

    fn handle_config_mouse_cursor_icon_changed(&mut self, mouse_cursor_icon: MouseCursorIcon) {
        let mut cmd_line_settings = self.settings.get::<CmdLineSettings>();
        if cmd_line_settings.mouse_cursor_icon == mouse_cursor_icon {
            return;
        }

        cmd_line_settings.mouse_cursor_icon = mouse_cursor_icon.clone();
        self.settings.set(&cmd_line_settings);

        let cursor = Cursor::Icon(mouse_cursor_icon.parse());
        for route in self.views.values() {
            route.window.winit_window.set_cursor(cursor.clone());
        }
    }

    fn handle_config_geometry_changed(&mut self, geometry: GeometryArgs) {
        let Some(previous_geometry) = self.update_shared_geometry(&geometry) else {
            return;
        };

        let window_ids: Vec<WindowId> = self.views.keys().copied().collect();
        if Self::should_exit_maximized_state(&previous_geometry, &geometry) {
            self.set_windows_maximized(&window_ids, false);
        }

        match Self::geometry_target(geometry) {
            GeometryTarget::Maximized => self.set_windows_maximized(&window_ids, true),
            GeometryTarget::Size(size) => self.request_window_size_for(&window_ids, size),
            GeometryTarget::Grid(grid_size) => self.request_grid_size_for(&window_ids, grid_size),
            GeometryTarget::None => {}
        }
    }

    fn update_shared_geometry(&self, geometry: &GeometryArgs) -> Option<GeometryArgs> {
        let mut cmd_line_settings = self.settings.get::<CmdLineSettings>();
        if cmd_line_settings.geometry == *geometry {
            return None;
        }

        let previous_geometry = cmd_line_settings.geometry.clone();
        cmd_line_settings.geometry = geometry.clone();
        self.settings.set(&cmd_line_settings);

        Some(previous_geometry)
    }

    fn should_exit_maximized_state(
        previous_geometry: &GeometryArgs,
        geometry: &GeometryArgs,
    ) -> bool {
        !geometry.maximized
            && (previous_geometry.maximized
                || geometry.size.is_some()
                || matches!(geometry.grid, Some(Some(_))))
    }

    fn geometry_target(geometry: GeometryArgs) -> GeometryTarget {
        if geometry.maximized {
            return GeometryTarget::Maximized;
        }

        if let Some(size) = geometry.size {
            return GeometryTarget::Size(PhysicalSize::from(size));
        }

        let Some(Some(dimensions)) = geometry.grid else {
            return GeometryTarget::None;
        };

        GeometryTarget::Grid(clamped_grid_size(&GridSize::new(
            dimensions.width.try_into().unwrap(),
            dimensions.height.try_into().unwrap(),
        )))
    }

    fn set_windows_maximized(&self, window_ids: &[WindowId], maximized: bool) {
        for window_id in window_ids {
            if let Some(route) = self.views.get(window_id) {
                route.window.winit_window.set_maximized(maximized);
            }
        }
    }

    fn request_window_size_for(&self, window_ids: &[WindowId], size: PhysicalSize<u32>) {
        for window_id in window_ids {
            if let Some(route) = self.views.get(window_id) {
                let _ = route.window.winit_window.request_inner_size(size);
            }
        }
    }

    fn request_grid_size_for(&mut self, window_ids: &[WindowId], grid_size: GridSize<u32>) {
        for &window_id in window_ids {
            if let Some(route) = self.views.get_mut(&window_id) {
                route.state.requested_columns = Some(grid_size.width);
                route.state.requested_lines = Some(grid_size.height);
            }
            self.update_window_size_from_grid(window_id);
        }
    }

    fn handle_progress_bar(&mut self, target: EventTarget, update: ProgressBarUpdate) {
        tracy_zone!("handle_progress_bar");
        if update.is_neovim_bufwrite() {
            return;
        }

        let window_ids = self.window_ids_for_target(target);
        for window_id in window_ids {
            if let Some(route) = self.views.get(&window_id) {
                let mut renderer = route.window.renderer.borrow_mut();
                match update.percent {
                    Some(percent) if percent >= 100.0 => {
                        renderer.progress_bar.finish(update.id.as_deref());
                    }
                    Some(percent) => renderer.progress_bar.start(update.id.as_deref(), percent),
                    None => renderer.progress_bar.finish(update.id.as_deref()),
                }
            }
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    fn calculate_window_padding(&self, window_id: WindowId) -> WindowPadding {
        let window_settings = self.settings.get::<WindowSettings>();

        #[cfg(not(target_os = "macos"))]
        let (window_padding_top, window_padding_right, window_padding_left) = (
            window_settings.padding_top,
            window_settings.padding_right,
            window_settings.padding_left,
        );

        #[cfg(target_os = "macos")]
        let (window_padding_top, window_padding_right, window_padding_left) = {
            let mut padding_top = window_settings.padding_top;
            let mut padding_right = window_settings.padding_right;
            let mut padding_left = window_settings.padding_left;
            if let Some(macos_feature) = self.macos_feature_for_window(window_id) {
                let macos_feature = macos_feature.borrow();
                padding_top += macos_feature.extra_titlebar_height_in_pixels();
                padding_right += macos_feature.scrollbar_reserved_width_in_pixels();
                padding_left += macos_feature.scrollbar_left_reserved_width_in_pixels();
            }
            (padding_top, padding_right, padding_left)
        };

        WindowPadding {
            top: window_padding_top,
            left: window_padding_left,
            right: window_padding_right,
            bottom: window_settings.padding_bottom,
        }
    }

    /// The OS window the user is typing in.
    ///
    /// `focused_views` is the set `nvim_ui_set_focus` is driven from, so it is the answer the
    /// editor has rather than a second opinion asked of winit: a window the client thinks has
    /// the focus and one winit says has it cannot disagree then. A single view is that view
    /// even while it has no focus, because nothing else could be. Winit is asked last, for the
    /// frame between a window appearing and its focus event arriving.
    pub fn get_focused_route(&self) -> Option<WindowId> {
        if let Some(id) = self.focused_views.iter().copied().find(|id| self.views.contains_key(id))
        {
            return Some(id);
        }
        if self.views.len() == 1 {
            return self.views.keys().next().copied();
        }
        self.views
            .iter()
            .find_map(|(id, view)| view.window.winit_window.has_focus().then_some(*id))
            .or_else(|| self.views.keys().next().copied())
    }

    /// The window that shows `canvas`, if one does.
    pub fn window_for_canvas(&self, canvas: u64) -> Option<WindowId> {
        self.views
            .iter()
            .find_map(|(window_id, route)| (route.canvas == canvas).then_some(*window_id))
    }

    /// Hands a canvas's draw batch to the window showing it.
    ///
    /// A batch can arrive before any window shows the canvas: the first one is sent as soon
    /// as Neovim attaches, and the window follows. Then it goes to the session's renderer,
    /// which is where the window takes it from when it appears — and it is what asks for
    /// that window to be created, so dropping the batch here would leave the client with a
    /// connection and no window.
    pub fn handle_draw_commands_for_canvas(&mut self, canvas: u64, batch: Vec<DrawCommand>) {
        if let Some(window_id) = self.window_for_canvas(canvas) {
            self.handle_draw_commands(window_id, batch);
            return;
        }
        let Some(session_id) = self.session.as_ref().map(|session| session.session_id) else {
            return;
        };
        if self.view_for_session(session_id).is_some() {
            // The session is on screen elsewhere and this canvas has no OS window of its own:
            // its cells have nowhere to go. Drawing them in another window would put them on
            // screen where they do not belong, and a canvas that gets its window back is sent
            // a redraw, which is what fills the renderer it then has.
            trace!("{} draw commands for canvas {canvas}, which no OS window shows", batch.len());
            return;
        }
        // Nothing of the session is on screen yet, and the session renderer is what holds the
        // batch until there is: it is what asks for the first window.
        self.handle_draw_commands_for_session(session_id, batch);
    }

    pub fn view_for_session(&self, session_id: SessionId) -> Option<WindowId> {
        self.views
            .iter()
            .find_map(|(window_id, route)| (route.session_id == session_id).then_some(*window_id))
    }

    pub fn session_for_view(&self, window_id: WindowId) -> Option<SessionId> {
        self.views.get(&window_id).map(|route| route.session_id)
    }

    fn neovim_handler_for_route(&self, session_id: SessionId) -> Option<NeovimHandler> {
        self.view_for_session(session_id)
            .and_then(|window_id| {
                self.views.get(&window_id).map(|route| route.window.neovim_handler.clone())
            })
            .or_else(|| {
                self.session
                    .as_ref()
                    .filter(|session| session.session_id == session_id)
                    .map(|session| session.neovim_handler.clone())
            })
    }

    fn resolve_target_window_id(&self, target: EventTarget) -> Option<WindowId> {
        match target {
            EventTarget::Focused | EventTarget::All => self.get_focused_route(),
            EventTarget::View(session_id) => self.view_for_session(session_id),
            EventTarget::Canvas(canvas) => self.window_for_canvas(canvas),
        }
    }

    fn window_ids_for_target(&self, target: EventTarget) -> Vec<WindowId> {
        match target {
            EventTarget::All => self.views.keys().copied().collect(),
            EventTarget::Focused => self.get_focused_route().into_iter().collect(),
            EventTarget::View(session_id) => {
                self.view_for_session(session_id).into_iter().collect()
            }
            EventTarget::Canvas(canvas) => self.window_for_canvas(canvas).into_iter().collect(),
        }
    }

    fn focused_route(&self) -> Option<&View> {
        self.resolve_target_window_id(EventTarget::Focused).and_then(|id| self.views.get(&id))
    }

    fn focused_route_mut(&mut self) -> Option<&mut View> {
        let id = self.resolve_target_window_id(EventTarget::Focused)?;
        self.views.get_mut(&id)
    }

    fn has_routes_for_target(&self, target: EventTarget) -> bool {
        self.resolve_target_window_id(target).is_some()
    }

    pub fn prepare_frame(&mut self, window_id: WindowId) -> ShouldRender {
        tracy_zone!("prepare_frame", 0);
        if !self.views.contains_key(&window_id) {
            return ShouldRender::Wait;
        }

        let mut should_render = ShouldRender::Wait;

        let window_padding = self.calculate_window_padding(window_id);
        let padding_changed = self
            .views
            .get(&window_id)
            .map(|route| route.state.window_padding != window_padding)
            .unwrap_or(false);

        // Don't render until the UI is fully entered and the window is shown
        if self.ui_state < UIState::FirstFrame {
            return ShouldRender::Wait;
        } else if self.ui_state == UIState::FirstFrame {
            should_render = ShouldRender::Immediately;
        }

        let is_minimized = self
            .views
            .get(&window_id)
            .map(|route| route.window.winit_window.is_minimized() == Some(true))
            .unwrap_or(false);

        let resize_requested = self
            .views
            .get(&window_id)
            .map(|route| {
                route.state.requested_columns.is_some() || route.state.requested_lines.is_some()
            })
            .unwrap_or(false);
        if resize_requested {
            // Resize requests (columns/lines) have priority over normal window sizing.
            // So, deal with them first and resize the window programmatically.
            // The new window size will then be processed in the following frame.
            self.update_window_size_from_grid(window_id);
        } else if !is_minimized {
            // NOTE: Only actually resize the grid when the window is not minimized
            // Some platforms return a zero size when that is the case, so we should not try to resize to that.
            let new_window_size = match self.views.get(&window_id) {
                Some(route) => route.window.winit_window.inner_size(),
                None => return should_render,
            };

            let live_grid_size = self.views.get(&window_id).map(|route| {
                let grid_scale = route.window.renderer.borrow().grid_renderer.grid_scale;
                self.get_grid_size_from_window(window_id, grid_scale, MIN_GRID_SIZE)
            });

            let mut needs_window_update = false;
            if let Some(route) = self.views.get(&window_id)
                && (route.state.saved_inner_size != new_window_size
                    || route.state.font_changed_last_frame
                    || padding_changed
                    || route.window.last_applied_window_size != route.state.saved_inner_size
                    || live_grid_size != route.window.last_synced_grid_size)
            {
                needs_window_update = true;
            }

            if needs_window_update {
                if let Some(route) = self.views.get_mut(&window_id) {
                    route.state.window_padding = window_padding;
                    route.state.saved_inner_size = new_window_size;
                }
                self.update_grid_size_from_window(window_id);
                if let Some(route) = self.views.get_mut(&window_id) {
                    route.window.last_applied_window_size = route.state.saved_inner_size;
                }
                should_render = ShouldRender::Immediately;
            }
        }

        #[cfg(target_os = "macos")]
        // A flushed layout can acknowledge a resize without changing the desired
        // dimensions. Refresh frames independently of the resize-request cache.
        self.update_scrollbar_layout_from_window(window_id);

        self.update_ime_position(window_id, false);

        if let Some(route) = self.views.get(&window_id) {
            let mut renderer = route.window.renderer.borrow_mut();
            should_render.update(renderer.prepare_frame());
        }

        if let Some(route) = self.views.get_mut(&window_id)
            && route.state.font_changed_last_frame
        {
            let mut renderer = route.window.renderer.borrow_mut();
            renderer.prepare_lines(true);
            route.state.font_changed_last_frame = false;
        }

        should_render
    }

    pub fn get_grid_size(&self) -> GridSize<u32> {
        let Some(route) = self.focused_route() else {
            return DEFAULT_GRID_SIZE;
        };
        let renderer = route.window.renderer.borrow();
        renderer.get_grid_size()
    }

    fn get_window_size_from_grid(
        &self,
        window_id: WindowId,
        grid_size: &GridSize<u32>,
    ) -> PixelSize<u32> {
        let window_padding = self.calculate_window_padding(window_id);

        let window_padding_size = PixelSize::new(
            window_padding.left + window_padding.right,
            window_padding.top + window_padding.bottom,
        );
        let round_or_ceil = |v: PixelSize<f32>| -> PixelSize<f32> {
            PixelSize::new(round_or_op(v.width, f32::ceil), round_or_op(v.height, f32::ceil))
        };

        let Some(route) = self.views.get(&window_id) else {
            return PixelSize::new(0, 0);
        };
        let renderer = route.window.renderer.borrow();
        let window_size = round_or_ceil(*grid_size * renderer.grid_renderer.grid_scale)
            .try_cast()
            .unwrap_or_default()
            + window_padding_size;

        log::info!(
            "get_window_size_from_grid: Grid Size: {grid_size:?}, Window Size {window_size:?}"
        );
        window_size
    }

    fn update_window_size_from_grid(&mut self, window_id: WindowId) {
        let grid_size = {
            let Some(route) = self.views.get_mut(&window_id) else {
                return;
            };
            clamped_grid_size(&GridSize::new(
                route.state.requested_columns.take().unwrap_or(
                    route.state.saved_grid_size.map_or(DEFAULT_GRID_SIZE.width, |v| v.width),
                ),
                route.state.requested_lines.take().unwrap_or(
                    route.state.saved_grid_size.map_or(DEFAULT_GRID_SIZE.height, |v| v.height),
                ),
            ))
        };
        let new_size = self.get_window_size_from_grid(window_id, &grid_size);
        let window = match self.views.get(&window_id) {
            Some(route) => route.window.winit_window.clone(),
            None => return,
        };

        let new_size = winit::dpi::PhysicalSize { width: new_size.width, height: new_size.height };
        let _ = window.request_inner_size(new_size);

        if let Some(route) = self.views.get(&window_id) {
            let mut skia_renderer = route.window.skia_renderer.borrow_mut();
            skia_renderer.resize();
        }

        // Read back the actual window size after the resize request. The OS may
        // constrain the window (e.g. to screen bounds), so the actual size can differ
        // from what was requested. When that happens, correct Neovim's grid size to
        // match the real window dimensions.
        let actual_size = window.inner_size();
        if actual_size != new_size {
            if let Some(route) = self.views.get_mut(&window_id) {
                route.state.saved_inner_size = actual_size;
                route.window.last_synced_grid_size = None;
            }
            self.update_grid_size_from_window(window_id);
        }
    }

    fn get_grid_size_from_window(
        &self,
        window_id: WindowId,
        grid_scale: GridScale,
        min: GridSize<u32>,
    ) -> GridSize<u32> {
        let route = match self.views.get(&window_id) {
            Some(route) => route,
            None => return min,
        };
        let window_padding = route.state.window_padding;
        let content_size =
            window_padding.content_size(self.content_pixel_size_from_window(window_id));

        let round_or_floor = |v: GridSize<f32>| -> GridSize<f32> {
            GridSize::new(round_or_op(v.width, f32::floor), round_or_op(v.height, f32::floor))
        };

        let grid_size = round_or_floor(content_size / grid_scale).try_cast().unwrap_or(min);

        grid_size.max(min)
    }

    fn get_grid_rect_from_window(
        &self,
        window_id: WindowId,
        grid_scale: GridScale,
        min: GridSize<u32>,
    ) -> GridRect<f32> {
        let size = self
            .get_grid_size_from_window(window_id, grid_scale, min)
            .try_cast()
            .unwrap_or_default();
        let pos = self
            .views
            .get(&window_id)
            .map(|route| {
                PixelPos::new(route.state.window_padding.left, route.state.window_padding.top)
                    .cast()
                    / grid_scale
            })
            .unwrap_or_else(|| PixelPos::new(0, 0).cast() / grid_scale);
        GridRect::<f32>::from_origin_and_size(pos, size)
    }

    fn get_content_pixel_rect_from_window(&self, window_id: WindowId) -> PixelRect<f32> {
        let Some(route) = self.views.get(&window_id) else {
            return PixelRect::new(PixelPos::new(0.0, 0.0), PixelPos::new(0.0, 0.0));
        };

        let window_padding = route.state.window_padding;
        let content_size =
            window_padding.content_size(self.content_pixel_size_from_window(window_id));

        let min = PixelPos::new(window_padding.left as f32, window_padding.top as f32);
        let max = PixelPos::new(
            (window_padding.left + content_size.width) as f32,
            (window_padding.top + content_size.height) as f32,
        );
        PixelRect::new(min, max)
    }

    fn content_pixel_size_from_window(&self, window_id: WindowId) -> PixelSize<u32> {
        let Some(route) = self.views.get(&window_id) else {
            return PixelSize::new(0, 0);
        };

        #[cfg(target_os = "macos")]
        if let Some(content_size) = route
            .window
            .with_macos_feature(|feature| feature.content_view_size_in_pixels())
            .flatten()
        {
            return content_size;
        }

        PixelSize::new(route.state.saved_inner_size.width, route.state.saved_inner_size.height)
    }
    fn update_grid_size_from_window(&mut self, window_id: WindowId) {
        let (grid_scale, neovim_handler, last_synced, saved_inner_size) =
            match self.views.get(&window_id) {
                Some(route) => {
                    let renderer = route.window.renderer.borrow();
                    (
                        renderer.grid_renderer.grid_scale,
                        route.window.neovim_handler.clone(),
                        route.window.last_synced_grid_size,
                        route.state.saved_inner_size,
                    )
                }
                None => return,
            };

        let grid_size = self.get_grid_size_from_window(window_id, grid_scale, MIN_GRID_SIZE);

        #[cfg(target_os = "macos")]
        self.update_scrollbar_layout_from_window(window_id);

        if last_synced.as_ref() == Some(&grid_size) {
            trace!("Grid matched route size, skip update.");
            return;
        }

        let base = self.shows_base_canvas(window_id);
        let canvas = self.views.get(&window_id).map(|route| route.canvas);
        if let Some(route) = self.views.get_mut(&window_id) {
            route.state.saved_grid_size = Some(grid_size);
            if !base {
                // Recorded so the size is not re-measured every frame: this view's canvas
                // is the editor's to tile, not Neovim's to resize.
                route.window.last_synced_grid_size = Some(grid_size);
            }
        }
        if !base {
            if let Some(canvas) = canvas {
                // The room changed without the OS window changing, because the cells did:
                // a font or linespace update. The editor tiles this canvas, so it has to
                // hear the new size or it keeps drawing the rows it had.
                self.report_canvas_size(canvas, window_id);
            }
            return;
        }

        log::info!(
            "Resizing grid based on window size. Grid Size: {:?}, Window Size {:?}",
            grid_size,
            saved_inner_size
        );

        send_ui(
            ParallelCommand::Resize {
                width: grid_size.width.into(),
                height: grid_size.height.into(),
            },
            &neovim_handler,
        );

        if let Some(route_mut) = self.views.get_mut(&window_id) {
            route_mut.window.last_synced_grid_size = Some(grid_size);
        }
    }

    fn update_ime_position(&mut self, window_id: WindowId, force: bool) {
        let (window, grid_scale, position, current_area) = {
            let route = match self.views.get(&window_id) {
                Some(route) => route,
                None => return,
            };
            if !route.state.ime_enabled {
                return;
            }
            let window = route.window.winit_window.clone();
            let renderer = route.window.renderer.borrow();
            let grid_scale = renderer.grid_renderer.grid_scale;
            let position = renderer.get_cursor_destination();
            let position = match position.try_cast::<u32>() {
                Some(position) => position,
                None => return,
            };
            let position = dpi::PhysicalPosition { x: position.x, y: position.y };
            (window, grid_scale, position, route.state.ime_area)
        };
        let font_dimensions = GridSize::new(1.0, 1.0) * grid_scale;
        // NOTE: some compositors don't like excluding too much and try to render popup at the
        // bottom right corner of the provided area, so exclude just the full-width char to not
        // obscure the cursor and not render popup at the end of the window.
        let width = (font_dimensions.width * 2.0).ceil() as u32;
        let height = font_dimensions.height.ceil() as u32;
        let size = dpi::PhysicalSize::new(width, height);
        let area = (position, size);
        if force || current_area != area {
            if let Some(route) = self.views.get_mut(&window_id) {
                route.state.ime_area = (position, size);
            }
            window.set_ime_cursor_area(position, size);
        }
    }

    fn handle_scale_factor_update(&mut self, window_id: WindowId, scale_factor: f64) {
        let Some(route) = self.views.get(&window_id) else {
            return;
        };
        let mut renderer = route.window.renderer.borrow_mut();
        let mut skia_renderer = route.window.skia_renderer.borrow_mut();
        #[cfg(target_os = "macos")]
        if let Some(feature) = self.macos_feature_for_window(window_id) {
            feature.borrow_mut().handle_scale_factor_update(scale_factor);
        }
        renderer.handle_os_scale_factor_change(scale_factor);
        skia_renderer.resize();
    }
}

#[cfg(test)]
mod transition_tests {
    use super::PendingTransitions;
    use super::TransitionRequest;
    use crate::bridge::RestartDetails;
    use crate::bridge::SessionTransition;
    use crate::units::GridSize;
    use crate::window::SessionId;

    fn request(request_id: u64, transition: SessionTransition) -> TransitionRequest {
        TransitionRequest { request_id, transition, grid_size: GridSize::new(80, 24) }
    }

    #[test]
    fn aborted_restart_cannot_run_on_a_later_disconnect() {
        let route = SessionId::next();
        let other_route = SessionId::next();
        let mut pending = PendingTransitions::default();
        let restart = SessionTransition::Restart(RestartDetails {
            listen_addr: "/tmp/restart.sock".to_owned(),
            channel_config: None,
        });
        pending.insert(route, request(1, restart));
        pending.insert(
            other_route,
            request(
                2,
                SessionTransition::Connect {
                    address: "/tmp/next.sock".to_owned(),
                    previous_address: None,
                },
            ),
        );

        pending.cancel_aborted_restart(route, 2);
        assert!(pending.0.contains_key(&route), "another request cannot cancel this restart");
        pending.cancel_aborted_restart(route, 1);
        assert!(pending.take(route).is_none());

        pending.cancel_aborted_restart(other_route, 2);
        assert!(pending.take(other_route).is_some(), "connect is never canceled as a restart");
    }
}
