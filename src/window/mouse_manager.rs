use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use glamour::Contains;
use glamour::Point2;
use winit::event::DeviceId;
use winit::event::ElementState;
use winit::event::MouseButton;
use winit::event::MouseScrollDelta;
use winit::event::Touch;
use winit::event::TouchPhase;
use winit::event::WindowEvent;
use winit::window::Cursor;
use winit::window::CursorIcon;
use winit::window::Window;

use crate::bridge::GutterDrag;
use crate::bridge::NeovimHandler;
use crate::bridge::ParallelCommand;
use crate::bridge::RedrawEvent;
use crate::bridge::SerialCommand;
use crate::bridge::TabDrag;
use crate::bridge::send_ui;
use crate::cmd_line::CmdLineSettings;
use crate::editor::CHROME_GRID_BASE;
use crate::editor::TABLINE_GRID_BASE;
use crate::editor::WindowType;
use crate::editor::is_chrome_grid;
use crate::editor::is_drag_pill_grid;
use crate::editor::is_separator_grid;
use crate::editor::is_statusline_grid;
use crate::editor::is_tab_drop_grid;
use crate::editor::is_tabline_grid;
use crate::renderer::MessageSelection;
use crate::renderer::Renderer;
use crate::renderer::WindowDrawDetails;
use crate::settings::Settings;
use crate::units::GridPos;
use crate::units::GridScale;
use crate::units::GridSize;
use crate::units::GridVec;
use crate::units::PixelPos;
use crate::units::PixelRect;
use crate::units::PixelSize;
use crate::units::PixelVec;
use crate::window::WindowSettings;
use crate::window::keyboard_manager::KeyboardManager;

/// How far apart two clicks on the same statusline can be and still be a double click,
/// which is what the platform reports as one.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// What the pointer is over, from the regions last drawn.
///
/// `regions` are in draw order, so the last one holding `position` is the one on top. When
/// Neovim does the lookup itself the press names grid 0 instead of a window, which is only
/// correct on the canvas its own tree describes, so `full_region` stands for it.
fn window_under_pointer<'b>(
    position: PixelPos<f32>,
    regions: &'b [WindowDrawDetails],
    full_region: &'b WindowDrawDetails,
    neovim_finds_window: bool,
) -> Option<&'b WindowDrawDetails> {
    if neovim_finds_window {
        Some(full_region)
    } else {
        // The pill a dragged tab is carried in, and the outline a drag draws around a pane,
        // are drawn over everything, so they would answer for whatever they cover: a drop
        // sees the strip underneath them. The outline covers the target pane's own tab strip,
        // which is where a tab between two tabs of one group is dropped.
        regions.iter().rfind(|details| {
            !is_drag_pill_grid(details.id)
                && !is_tab_drop_grid(details.id)
                && details.region.contains(&position)
        })
    }
}

fn mouse_button_to_button_text(mouse_button: MouseButton) -> Option<String> {
    match mouse_button {
        MouseButton::Left => Some("left".to_owned()),
        MouseButton::Right => Some("right".to_owned()),
        MouseButton::Middle => Some("middle".to_owned()),
        MouseButton::Back => Some("x1".to_owned()),
        MouseButton::Forward => Some("x2".to_owned()),
        _ => None,
    }
}

fn scroll_direction_and_count(
    previous: i32,
    new: i32,
    forward: &'static str,
    backward: &'static str,
) -> Option<(&'static str, u32)> {
    match new.cmp(&previous) {
        Ordering::Greater => Some((forward, new.abs_diff(previous))),
        Ordering::Less => Some((backward, new.abs_diff(previous))),
        Ordering::Equal => None,
    }
}

struct DragDetails {
    draw_details: WindowDrawDetails,
    button: MouseButton,
}

/// What the pointer is over, as far as the shape of the cursor goes.
///
/// A splitter is the client's, so it is also the client's job to say that it can be
/// dragged: the text cursor over a statusline row says the opposite.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PointerShape {
    /// Anything else: whatever the user configured.
    #[default]
    Configured,
    /// A separator column, which moves sideways.
    ColumnBoundary,
    /// The statusline row of a stacked window, which moves up and down.
    RowBoundary,
}

/// What the pointer is over, from the regions last drawn.
///
/// A separator column says so itself. A statusline is a boundary only when another window
/// begins on the row below it: the last window of a column has a statusline too, and
/// dragging that one would move nothing.
fn boundary_under(
    position: PixelPos<f32>,
    regions: &[WindowDrawDetails],
    row_height: f32,
) -> PointerShape {
    let Some(details) = regions.iter().rfind(|details| details.region.contains(&position)) else {
        return PointerShape::Configured;
    };

    if is_separator_grid(details.id) {
        return PointerShape::ColumnBoundary;
    }
    if !is_statusline_grid(details.id) {
        return PointerShape::Configured;
    }

    // Half a row of slack: both edges come from the same grid scale, but round differently.
    let below = details.region.max.y;
    let stacked = regions.iter().any(|other| {
        other.window_type == WindowType::Editor
            && (other.region.min.y - below).abs() < row_height / 2.0
            && other.region.min.x < details.region.max.x
            && details.region.min.x < other.region.max.x
    });
    if stacked { PointerShape::RowBoundary } else { PointerShape::Configured }
}

/// A press on one of the strips the client draws itself.
///
/// A strip is a boundary (a separator column, or the statusline row of a stacked window)
/// or chrome that belongs to nothing (the footer). Dragging a boundary moves it; a press
/// that ends without moving is a click, which a statusline reports to Neovim.
#[derive(Clone, Copy, Debug)]
struct ChromePress {
    position: PixelPos<f32>,
    grid: u64,
    /// The strip's top-left corner, so a click column is measured inside it.
    origin: PixelPos<f32>,
}

/// Whether a press and its release are one click, rather than a drag.
///
/// A cell of slack: a pointer that never moves can still report a fraction of a cell, from
/// subpixel scaling or acceleration, and a click that moved nothing should stay a click.
fn press_is_click(start: PixelPos<f32>, end: PixelPos<f32>, scale: GridScale) -> bool {
    let moved: GridVec<f32> = (end - start) / scale;
    moved.x.abs() < 1.0 && moved.y.abs() < 1.0
}

/// The cell of a strip a position falls in, counted from the strip's top-left corner.
fn strip_cell(position: PixelPos<f32>, origin: PixelPos<f32>, scale: GridScale) -> u64 {
    let inside: GridVec<f32> = (position - origin) / scale;
    inside.x.floor().max(0.0) as u64
}

#[derive(Clone, Debug)]
struct MessageSelectionState {
    draw_details: WindowDrawDetails,
    start: GridPos<u32>,
    end: GridPos<u32>,
}

#[derive(Clone, Debug)]
pub enum MessageSelectionEvent {
    Outside,
    Update(MessageSelection),
    Finish(MessageSelection),
    Clear,
}

#[derive(Clone, Debug, Default)]
pub enum OverlayEvent {
    #[default]
    Unchanged,
    MessageSelection(MessageSelectionEvent),
}

pub struct PointerTransitionResult {
    pub overlay_event: OverlayEvent,
}

pub struct MouseEventResult {
    pub overlay_event: OverlayEvent,
}

pub struct EditorState<'a> {
    pub grid_scale: &'a GridScale,
    pub window_regions: &'a Vec<WindowDrawDetails>,
    pub full_region: WindowDrawDetails,
    pub window: &'a Window,
    pub keyboard_manager: &'a KeyboardManager,
}

#[derive(Debug)]
struct TouchTrace {
    start_time: Instant,
    start: PixelPos<f32>,
    last: PixelPos<f32>,
    left_deadzone_once: bool,
}

pub struct MouseManager {
    drag_details: Option<DragDetails>,
    grid_position: GridPos<u32>,

    has_moved: bool,
    pub window_position: PixelPos<f32>,

    scroll_position: GridPos<f32>,

    // the tuple allows to keep track of different fingers per device
    touch_position: HashMap<(DeviceId, u64), TouchTrace>,

    mouse_hidden: bool,
    // tracks whether we need to force a cursor visibility resync once focus returns.
    // on macos, alt-tabbing while hidden keeps appkit in a cursor hidden mode that ignores
    // redundant show requests https://github.com/rust-windowing/winit/issues/1295 so we
    // remember to toggle visibility once we regain focus.
    cursor_resync_needed: bool,
    pub enabled: bool,

    settings: Arc<Settings>,
    message_selection: Option<MessageSelectionState>,
    /// Where the pointer went down on a strip the client draws, and which strip it was,
    /// while that press is still open.
    separator_drag: Option<ChromePress>,
    /// The shape last asked for, so a move over the same boundary changes nothing.
    pointer_shape: PointerShape,
    /// The last click on a statusline, when it happened and which window's it was, so the
    /// second of a double click can be told from a fresh one.
    last_statusline_click: Option<(Instant, u64)>,
    /// Whether the press still open left this OS window, which turns a resize into a move.
    drag_left_window: bool,
    /// Whether the compositor carries the window of that press, which it does once the pill
    /// left the canvas: from then on the release is the compositor's, and no pointer event is
    /// ours.
    pane_carried_by_compositor: bool,
    /// The window that press is moving, kept while the compositor carries it.
    pane_window: Option<u64>,
    /// The tab strip press still open, with the tab the user picked.
    tab_press: Option<TabPress>,
    /// Whether that press left this OS window, which turns a pick into a tear-off.
    tab_left_window: bool,
    /// Whether the compositor carries the pressed tab, which it does once the pill left the
    /// canvas: from then on the release is the compositor's, and no pointer event is ours.
    tab_carried_by_compositor: bool,
    /// Whether that tab may be torn off into an OS window opened for it, as the editor said
    /// when the pill left the canvas.
    ///
    /// False until it says otherwise: a press on the empty part of the strip picks no tab, and
    /// nothing about it may open a window.
    tab_may_tear_off: bool,
    /// The buffer the carried tab shows, as the editor said when the pill left the canvas.
    ///
    /// None until it says so, and a drop with no buffer is not a tab: the press picked
    /// nothing, so there is nothing to tear off or to move.
    tab_buffer: Option<u64>,
}

/// A tab a drag carried out of its window, as it was let go of.
#[derive(Clone, Copy, Debug)]
pub struct DroppedTab {
    /// The group whose strip the tab came from.
    pub window: u64,
    /// The buffer the tab shows.
    pub buffer: u64,
    /// Whether it may be torn off into an OS window opened for it.
    pub may_tear_off: bool,
}

/// A press on a tab, as the strip was drawn: which group and which column.
///
/// The buffer is not resolved here: the tabs are the editor's, and it maps the column back
/// through what it drew. Keeping the column from the press rather than the release means a
/// small drag is still the tab that was picked.
#[derive(Clone, Copy, Debug)]
struct TabPress {
    window: u64,
    column: u64,
}

impl MouseManager {
    pub fn new(settings: Arc<Settings>) -> MouseManager {
        MouseManager {
            drag_details: None,
            has_moved: false,
            window_position: PixelPos::default(),
            grid_position: GridPos::default(),
            scroll_position: GridPos::default(),
            touch_position: HashMap::new(),
            mouse_hidden: false,
            cursor_resync_needed: false,
            enabled: true,
            settings,
            message_selection: None,
            separator_drag: None,
            pointer_shape: PointerShape::Configured,
            last_statusline_click: None,
            drag_left_window: false,
            pane_carried_by_compositor: false,
            pane_window: None,
            tab_press: None,
            tab_left_window: false,
            tab_carried_by_compositor: false,
            tab_may_tear_off: false,
            tab_buffer: None,
        }
    }

    /// The window whose statusline a press dragged out of this OS window, once.
    ///
    /// Only a statusline press counts: a drag on any other boundary is a resize, and a press
    /// that ends inside the window is a click. The press is left open, because the compositor
    /// is about to own it: the drag it carries ends with a report of its own, not with a
    /// pointer event here.
    pub fn take_statusline_drag_out(&mut self) -> Option<u64> {
        if !self.drag_left_window || self.pane_carried_by_compositor {
            return None;
        }
        let press = self.separator_drag?;
        if !is_statusline_grid(press.grid) {
            return None;
        }
        press.grid.checked_sub(CHROME_GRID_BASE)
    }

    /// Records that the compositor carries the window the open press is moving.
    pub fn carry_pane_with_compositor(&mut self, window: u64) {
        self.pane_carried_by_compositor = true;
        self.pane_window = Some(window);
    }

    /// Whether the compositor carries the window a statusline press moved, so the only report
    /// of where the pointer is comes from the drag itself.
    pub fn carries_pane(&self) -> bool { self.pane_carried_by_compositor }

    /// The window that press was moving, as the drag the compositor carried ends.
    ///
    /// The release does not reach this window: the compositor held the pointer for the whole
    /// drag, so what ends it is `WindowEvent::OutgoingDragEnded`. The press is closed here
    /// with it, whatever the answer was.
    pub fn take_dropped_pane(&mut self) -> Option<u64> {
        if !self.pane_carried_by_compositor {
            return None;
        }
        self.pane_carried_by_compositor = false;
        self.drag_left_window = false;
        self.separator_drag = None;
        self.drag_details = None;
        self.has_moved = false;
        self.pane_window.take()
    }

    /// The tab dragged out of this window, as the group and the column it was picked at.
    ///
    /// Only a press that left the window counts: a press that ends on the strip is a pick,
    /// and the editor has already been told about it.
    pub fn take_dropped_tab(&mut self) -> Option<DroppedTab> {
        // A tab the compositor carries has left the window the moment it is handed over, so
        // the press counts as out of the window without a pointer event saying so.
        if !self.tab_left_window && !self.tab_carried_by_compositor {
            return None;
        }
        let may_tear_off = self.tab_may_tear_off;
        let buffer = self.tab_buffer;
        self.tab_left_window = false;
        self.tab_carried_by_compositor = false;
        self.tab_may_tear_off = false;
        self.tab_buffer = None;
        // A press that picked no tab has no buffer behind it, and nothing about it is a tab:
        // no window is opened for it and nothing is moved.
        buffer.and_then(|buffer| {
            self.tab_press.take().map(|press| DroppedTab {
                window: press.window,
                buffer,
                may_tear_off,
            })
        })
    }

    /// Records which tab is being carried and where it may go, as the editor said when the
    /// pill left the canvas.
    pub fn hold_tab_tear_off(&mut self, may_tear_off: bool, buffer: u64) {
        self.tab_may_tear_off = may_tear_off;
        self.tab_buffer = Some(buffer);
    }

    /// Whether the compositor carries the pressed tab, so no pointer event is this window's.
    pub fn carries_tab(&self) -> bool { self.tab_carried_by_compositor }

    /// Records that the compositor carries the pressed tab from here on.
    ///
    /// The compositor holds the pointer for the whole drag, so the window it started in gets
    /// no pointer events until the drag ends: neither a move that leaves it nor the release.
    pub fn carry_tab_with_compositor(&mut self) { self.tab_carried_by_compositor = true; }

    fn request_cursor_visible(&mut self, window: &Window) {
        window.set_cursor_visible(true);
        self.mouse_hidden = false;
        // remember to reapply on focus regain if we changed visibility while unfocused.
        self.cursor_resync_needed = !window.has_focus();
    }

    fn force_cursor_visible(&mut self, window: &Window) {
        #[cfg(target_os = "macos")]
        {
            // winit short-circuits duplicate visibility requests and AppKit won't repaint when the
            // window is unfocused https://github.com/rust-windowing/winit/issues/1295 so flip to
            // false first to ensure the following true call is seen.
            // TODO: move this workaround into winit so visibility resyncs automatically.
            window.set_cursor_visible(false);
        }
        window.set_cursor_visible(true);
        self.mouse_hidden = false;
        self.cursor_resync_needed = false;
    }

    fn hide_cursor(&mut self, window: &Window) {
        window.set_cursor_visible(false);
        self.mouse_hidden = true;
        self.cursor_resync_needed = false;
    }

    fn handle_focus_gain(&mut self, window: &Window) {
        if self.cursor_resync_needed {
            self.force_cursor_visible(window);
        }
    }

    fn handle_focus_loss(&mut self, window: &Window) {
        if self.mouse_hidden {
            self.request_cursor_visible(window);
            self.cursor_resync_needed = true;
        }
    }

    fn handle_focus_change(&mut self, window: &Window, focused: bool) {
        if focused {
            self.handle_focus_gain(window);
        } else {
            self.handle_focus_loss(window);
        }
    }

    /// Whether Neovim is the one finding the window under the pointer.
    ///
    /// Grid 0 asks Neovim to look the position up in its own frame tree. That tree describes
    /// the screen only while the server lays it out: under a client-owned layout a window can
    /// be drawn on another canvas, and the tree keeps the place it was split in, so the same
    /// position names a window that is no longer there. The regions this client drew are the
    /// only description of such a layout, so they name the window on every canvas.
    fn neovim_finds_window(&self) -> bool {
        !self.settings.get::<CmdLineSettings>().ext_windows
            && self.settings.get::<WindowSettings>().has_mouse_grid_detection
    }

    pub fn get_window_details_under_mouse<'b>(
        &self,
        editor_state: &'b EditorState<'b>,
    ) -> Option<&'b WindowDrawDetails> {
        window_under_pointer(
            self.window_position,
            editor_state.window_regions,
            &editor_state.full_region,
            self.neovim_finds_window(),
        )
    }

    fn get_window_details_under_mouse_raw<'b>(
        &self,
        editor_state: &'b EditorState<'b>,
    ) -> Option<&'b WindowDrawDetails> {
        window_under_pointer(
            self.window_position,
            editor_state.window_regions,
            &editor_state.full_region,
            false,
        )
    }

    fn get_relative_position_at(
        window_position: PixelPos<f32>,
        window_details: &WindowDrawDetails,
        editor_state: &EditorState,
    ) -> GridPos<u32> {
        let relative_position = (window_position - window_details.region.min).to_point();
        (relative_position / *editor_state.grid_scale)
            .floor()
            .max((0.0, 0.0).into())
            .try_cast()
            .unwrap()
            .min(Point2::new(
                window_details.grid_size.width.max(1) - 1,
                window_details.grid_size.height.max(1) - 1,
            ))
    }

    pub fn get_relative_position(
        &self,
        window_details: &WindowDrawDetails,
        editor_state: &EditorState,
    ) -> GridPos<u32> {
        Self::get_relative_position_at(self.window_position, window_details, editor_state)
    }

    pub fn clear_message_selection(&mut self) -> bool {
        let had_selection = self.message_selection.take().is_some();
        if had_selection {
            self.drag_details = None;
            self.has_moved = false;
        }

        had_selection
    }

    fn message_area_drag_selection_enabled(&self) -> bool {
        self.settings.get::<WindowSettings>().message_area_drag_selection
    }

    fn pointer_shape_under(&self, editor_state: &EditorState) -> PointerShape {
        boundary_under(
            self.window_position,
            editor_state.window_regions,
            editor_state.grid_scale.height(),
        )
    }

    /// Asks the window for the cursor the pointer earns, when it changes.
    fn update_pointer_shape(&mut self, editor_state: &EditorState) {
        let shape = self.pointer_shape_under(editor_state);
        if shape == self.pointer_shape {
            return;
        }
        self.pointer_shape = shape;

        let icon = match shape {
            PointerShape::ColumnBoundary => CursorIcon::EwResize,
            PointerShape::RowBoundary => CursorIcon::NsResize,
            PointerShape::Configured => {
                self.settings.get::<CmdLineSettings>().mouse_cursor_icon.parse()
            }
        };
        editor_state.window.set_cursor(Cursor::Icon(icon));
    }

    fn handle_pointer_motion(
        &mut self,
        position: PixelPos<f32>,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) -> MessageSelectionEvent {
        let window_size = editor_state.window.inner_size();
        let window_size = PixelSize::new(window_size.width as f32, window_size.height as f32);
        let relative_window_rect = PixelRect::from_size(window_size);

        self.window_position = position;

        // A tab dragged off the strip leaves the window: the release then tears it off into
        // one of its own. Coming back before letting go is a pick again. The pill follows the
        // pointer out as far as the canvas goes, which the client decides: it is told where
        // the pointer is, wherever that is.
        if self.tab_press.is_some() {
            let inside = relative_window_rect.contains(&position);
            self.tab_left_window = !inside;
            let scale = *editor_state.grid_scale;
            neovim_handler
                .send_redraw_event(RedrawEvent::TabDrag(TabDrag::Move { at: position / scale }));
            if !inside {
                return MessageSelectionEvent::Outside;
            }
        }

        // A drag on a separator is the client's: it moves the boundary the separator draws,
        // so it neither reaches Neovim nor takes part in window resolution.
        if let Some(press) = self.separator_drag {
            if !relative_window_rect.contains(&position) {
                // The pointer left this OS window: whichever boundary the press started on
                // stays where it was, and letting go out there carries the window away
                // instead of resizing it.
                self.drag_left_window = true;
                return MessageSelectionEvent::Outside;
            }
            // The pointer came back into the window the press started in: letting go now
            // ends a resize that went out and returned, so there is nothing to carry away.
            self.drag_left_window = false;
            let scale = *editor_state.grid_scale;
            let here: GridPos<f32> = position / scale;
            let there: GridPos<f32> = press.position / scale;
            let columns = here.x.floor() as i64 - there.x.floor() as i64;
            let rows = here.y.floor() as i64 - there.y.floor() as i64;
            neovim_handler
                .send_redraw_event(RedrawEvent::GutterDrag(GutterDrag::Move { columns, rows }));
            return MessageSelectionEvent::Outside;
        }

        let message_selection_enabled = self.message_area_drag_selection_enabled();
        if !message_selection_enabled && self.clear_message_selection() {
            return MessageSelectionEvent::Clear;
        }

        if let Some(selection) = &mut self.message_selection {
            let window_position = self.window_position;
            let end = Self::get_relative_position_at(
                window_position,
                &selection.draw_details,
                editor_state,
            );
            selection.end = end;
            self.grid_position = end;
            return MessageSelectionEvent::Update(MessageSelection {
                grid_id: selection.draw_details.id,
                start: selection.start,
                end,
            });
        }

        // If dragging, the relevant window (the one which we send all commands to) is the one
        // which the mouse drag started on. Otherwise its the top rendered window
        let window_details = if let Some(drag_details) = &self.drag_details {
            if self.neovim_finds_window() {
                Some(&editor_state.full_region)
            } else {
                editor_state
                    .window_regions
                    .iter()
                    .find(|details| details.id == drag_details.draw_details.id)
            }
        } else {
            if !relative_window_rect.contains(&position) {
                return MessageSelectionEvent::Outside;
            }

            self.get_window_details_under_mouse(editor_state)
        };

        if let Some(window_details) = window_details {
            let relative_position = self.get_relative_position(window_details, editor_state);
            let previous_position = self.grid_position;
            self.grid_position = relative_position;

            let has_moved = self.grid_position != previous_position;

            if has_moved {
                if let Some(drag_details) = &self.drag_details {
                    send_ui(
                        SerialCommand::Drag {
                            button: mouse_button_to_button_text(drag_details.button).unwrap(),
                            grid_id: window_details.event_grid_id(&self.settings),
                            position: self.grid_position.to_tuple(),
                            modifier_string: editor_state
                                .keyboard_manager
                                .format_modifier_string("", true),
                        },
                        neovim_handler,
                    );
                } else if self.settings.get::<WindowSettings>().mouse_move_event {
                    // Send a mouse move command
                    send_ui(
                        SerialCommand::MouseButton {
                            button: "move".into(),
                            action: "".into(), // this is ignored by nvim
                            grid_id: window_details.event_grid_id(&self.settings),
                            position: relative_position.to_tuple(),
                            modifier_string: editor_state
                                .keyboard_manager
                                .format_modifier_string("", true),
                        },
                        neovim_handler,
                    );
                }
            }

            self.has_moved = self.drag_details.is_some() && (self.has_moved || has_moved);
        }

        self.update_pointer_shape(editor_state);
        MessageSelectionEvent::Outside
    }

    fn update_message_selection_on_button(
        &mut self,
        mouse_button: MouseButton,
        down: bool,
        editor_state: &EditorState,
    ) -> Option<MessageSelectionEvent> {
        if !self.message_area_drag_selection_enabled() {
            return self.clear_message_selection().then_some(MessageSelectionEvent::Clear);
        }

        // MouseInput only reports press/release. we start message selection on left press,
        // this keeps the selection as a *client* overlay and avoids interfering with neovim
        // mouse handling outside message windows.
        if !down
            && mouse_button == MouseButton::Left
            && let Some(selection) = self.message_selection.take()
        {
            let end = self.get_relative_position(&selection.draw_details, editor_state);
            self.drag_details = None;
            self.has_moved = false;
            return Some(MessageSelectionEvent::Finish(MessageSelection {
                grid_id: selection.draw_details.id,
                start: selection.start,
                end,
            }));
        }

        if down && mouse_button == MouseButton::Left {
            let details = self.get_window_details_under_mouse_raw(editor_state);
            let allow_selection = details
                .map(|details| matches!(details.window_type, WindowType::Message { .. }))
                .unwrap_or(false);

            if !allow_selection && self.message_selection.is_some() {
                self.message_selection = None;
                return Some(MessageSelectionEvent::Clear);
            }

            if let Some(details) = details
                && allow_selection
            {
                let position = self.get_relative_position(details, editor_state);
                self.message_selection = Some(MessageSelectionState {
                    draw_details: details.clone(),
                    start: position,
                    end: position,
                });
                self.drag_details = None;
                self.has_moved = false;
                return Some(MessageSelectionEvent::Update(MessageSelection {
                    grid_id: details.id,
                    start: position,
                    end: position,
                }));
            }
        }

        None
    }

    /// Starts and ends a drag on a strip the client draws.
    ///
    /// A separator column and the statusline row of a stacked window are both boundaries,
    /// so a left press on either begins a drag and the editor decides which boundary, if
    /// any, the press landed on. Buttons other than the left one do nothing there, and
    /// still go no further.
    fn handle_chrome_button(
        &mut self,
        mouse_button: MouseButton,
        down: bool,
        details: &WindowDrawDetails,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) {
        if mouse_button != MouseButton::Left {
            return;
        }

        let scale = *editor_state.grid_scale;
        // A tab strip is a row of tabs, not a boundary: a press picks the tab under it. It is
        // held rather than acted on, because dragging it out of the window tears the tab off
        // into one of its own. The client drew the tabs, so it is the one that maps a column
        // back to a buffer.
        if is_tabline_grid(details.id) {
            if down {
                let press = details.id.checked_sub(TABLINE_GRID_BASE).map(|window| TabPress {
                    window,
                    column: strip_cell(self.window_position, details.region.min, scale),
                });
                self.tab_press = press;
                self.tab_left_window = false;
                if let Some(press) = press {
                    // What the drag carries is the tab under the press, drawn by the editor
                    // where the pointer is: the strip is the client's, so the feedback that a
                    // tab was lifted off it is too.
                    neovim_handler.send_redraw_event(RedrawEvent::TabDrag(TabDrag::Press {
                        window: press.window,
                        column: press.column,
                        at: self.window_position / scale,
                    }));
                }
            }
            return;
        }

        if down {
            let cells: GridPos<f32> = self.window_position / scale;
            let cell =
                GridPos::new(cells.x.floor().max(0.0) as u64, cells.y.floor().max(0.0) as u64);
            self.separator_drag = Some(ChromePress {
                position: self.window_position,
                grid: details.id,
                origin: details.region.min,
            });
            self.drag_left_window = false;
            // The strip under the press decides what moves, so the drag cannot jump to
            // another boundary halfway through.
            neovim_handler.send_redraw_event(RedrawEvent::GutterDrag(GutterDrag::Press { cell }));
        } else if let Some(press) = self.separator_drag.take() {
            neovim_handler.send_redraw_event(RedrawEvent::GutterDrag(GutterDrag::Release));

            // A press that ends inside is a resize or a click, as before. One that comes
            // back here having left the window is finished off by whichever window the
            // release arrived in, so the resize it had started is dropped with it.
            if self.drag_left_window {
                self.drag_left_window = false;
                self.drag_details = None;
                self.has_moved = false;
                return;
            }

            // A press that ends where it started is a click, not a drag. Only a statusline
            // has anything to report: `%@` items in 'statusline' run from it.
            if press_is_click(press.position, self.window_position, scale)
                && is_statusline_grid(press.grid)
                && let Some(window) = press.grid.checked_sub(CHROME_GRID_BASE)
            {
                // The second click on the same statusline takes that window out into one of
                // its own, which is the gesture a second OS window is reached by. It is not
                // a click on the statusline any more, so no `%@` item runs.
                let repeated = self
                    .last_statusline_click
                    .is_some_and(|(at, last)| last == window && at.elapsed() < DOUBLE_CLICK);
                self.last_statusline_click =
                    if repeated { None } else { Some((Instant::now(), window)) };
                if repeated {
                    neovim_handler.request_popout(Some(window));
                } else {
                    send_ui(
                        ParallelCommand::StatuslineClick {
                            window,
                            column: strip_cell(press.position, press.origin, scale),
                            button: "left".to_string(),
                            modifier: editor_state
                                .keyboard_manager
                                .format_modifier_string("", true),
                            // One click: a repeat is the popout gesture, which is this
                            // client's and never reaches a `%@` item.
                            count: 1,
                        },
                        neovim_handler,
                    );
                }
            }
        }

        self.drag_details = None;
        self.has_moved = false;
    }

    fn send_nvim_mouse_button(
        &mut self,
        mouse_button: MouseButton,
        down: bool,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) {
        // A tab press ends wherever the button is let go, and the release is the whole
        // gesture: it says which tab was picked, and which strip it was dropped on, if any.
        // It is taken before the grid under the pointer is, because a drag back into the
        // text is still the end of a tab press and must not reach Neovim as a mouse release.
        if !down
            && mouse_button == MouseButton::Left
            && let Some(press) = self.tab_press.take()
        {
            if !self.enabled {
                return;
            }
            self.tab_left_window = false;
            neovim_handler.send_redraw_event(RedrawEvent::TabRelease {
                window: press.window,
                from: press.column,
                to: self.strip_under_pointer(editor_state),
                // Where it was let go of, in canvas cells: a release that names no strip is
                // still a drop on the pane the pointer is in.
                at: self.window_position / *editor_state.grid_scale,
            });
            // The tab is let go of: whatever the release did with it, the pill has no reason
            // to stay where the pointer left it.
            neovim_handler.send_redraw_event(RedrawEvent::TabDrag(TabDrag::End));
            return;
        }

        // For some reason pointer down is handled differently from pointer up and drag.
        // Floating windows: relative coordinates are great.
        // Non floating windows: rather than global coordinates, relative are needed
        if !self.enabled {
            return;
        }

        // A strip the client draws is checked first, and against the real regions: a
        // separator or a statusline has no Neovim grid behind it, so it can never be
        // addressed through the single grid mouse-grid detection sends everything to.
        if let Some(details) = self.get_window_details_under_mouse_raw(editor_state)
            && is_chrome_grid(details.id)
        {
            self.handle_chrome_button(mouse_button, down, details, editor_state, neovim_handler);
            return;
        }

        if let Some(button_text) = mouse_button_to_button_text(mouse_button) {
            if let &Some(details) = &self.get_window_details_under_mouse(editor_state) {
                let action = if down { "press".to_owned() } else { "release".to_owned() };

                let position = if !down && self.has_moved {
                    self.grid_position
                } else {
                    self.get_relative_position(details, editor_state)
                };

                // Which grid a press named is what decides the window it lands in, so a
                // press that resolves to the wrong one should say so here.
                log::trace!(
                    "mouse {button_text} {action} on grid {} at {position:?}, pointer {:?}",
                    details.event_grid_id(&self.settings),
                    self.window_position
                );
                send_ui(
                    SerialCommand::MouseButton {
                        button: button_text.clone(),
                        action,
                        grid_id: details.event_grid_id(&self.settings),
                        position: position.to_tuple(),
                        modifier_string: editor_state
                            .keyboard_manager
                            .format_modifier_string("", true),
                    },
                    neovim_handler,
                );

                if down {
                    self.drag_details =
                        Some(DragDetails { button: mouse_button, draw_details: details.clone() });
                } else {
                    self.drag_details = None;
                }
            } else {
                self.drag_details = None;
            }

            if self.drag_details.is_none() {
                self.has_moved = false;
            }
        }
    }

    fn handle_pointer_transition(
        &mut self,
        mouse_button: MouseButton,
        down: bool,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) -> PointerTransitionResult {
        let message_selection_event =
            self.update_message_selection_on_button(mouse_button, down, editor_state);
        let consume_mouse_input = matches!(
            message_selection_event.as_ref(),
            Some(MessageSelectionEvent::Update(_) | MessageSelectionEvent::Finish(_))
        );

        if !consume_mouse_input {
            self.send_nvim_mouse_button(mouse_button, down, editor_state, neovim_handler);
        }

        PointerTransitionResult {
            overlay_event: message_selection_event
                .map(OverlayEvent::MessageSelection)
                .unwrap_or_default(),
        }
    }

    /// The strip the pointer is over, as the group it belongs to and the cell within it.
    ///
    /// A release outside every strip — over the text, or off the window — drops the tab
    /// nowhere, which is why this answers `None` there.
    fn strip_under_pointer(&self, editor_state: &EditorState) -> Option<(u64, u64)> {
        let details = self.get_window_details_under_mouse_raw(editor_state)?;
        if !is_tabline_grid(details.id) {
            return None;
        }
        let window = details.id.checked_sub(TABLINE_GRID_BASE)?;
        let column = strip_cell(self.window_position, details.region.min, *editor_state.grid_scale);
        Some((window, column))
    }

    fn send_nvim_scroll(
        &self,
        direction: &str,
        count: u32,
        grid_id: u64,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) {
        send_ui(
            SerialCommand::scroll(
                direction,
                grid_id,
                self.grid_position.to_tuple(),
                count,
                editor_state.keyboard_manager.format_modifier_string("", true),
            ),
            neovim_handler,
        );
    }

    fn handle_line_scroll(
        &mut self,
        amount: GridVec<f32>,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) {
        if !self.enabled {
            return;
        }

        // A strip the client draws has no Neovim grid, so there is nothing to scroll there.
        // The regions are the real ones, not the canvas the grid-detection setting reports.
        if self
            .get_window_details_under_mouse_raw(editor_state)
            .is_some_and(|details| is_chrome_grid(details.id))
        {
            return;
        }

        let draw_details = self.get_window_details_under_mouse(editor_state);

        let grid_id =
            draw_details.map(|details| details.event_grid_id(&self.settings)).unwrap_or(0);

        let previous: GridPos<i32> = self.scroll_position.floor().try_cast().unwrap();
        self.scroll_position += amount;
        let new: GridPos<i32> = self.scroll_position.floor().try_cast().unwrap();

        if let Some((direction, count)) =
            scroll_direction_and_count(previous.y, new.y, "up", "down")
        {
            self.send_nvim_scroll(direction, count, grid_id, editor_state, neovim_handler);
        }

        if let Some((direction, count)) =
            scroll_direction_and_count(previous.x, new.x, "left", "right")
        {
            self.send_nvim_scroll(direction, count, grid_id, editor_state, neovim_handler);
        }
    }

    fn handle_pixel_scroll(
        &mut self,
        amount: PixelVec<f32>,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) {
        let amount = amount / *editor_state.grid_scale;
        self.handle_line_scroll(amount, editor_state, neovim_handler);
    }

    fn handle_touch(
        &mut self,
        finger_id: (DeviceId, u64),
        location: PixelPos<f32>,
        phase: &TouchPhase,
        editor_state: &EditorState,
        neovim_handler: &NeovimHandler,
    ) {
        match phase {
            TouchPhase::Started => {
                let settings = self.settings.get::<WindowSettings>();
                let enable_deadzone = settings.touch_deadzone >= 0.0;

                self.touch_position.insert(
                    finger_id,
                    TouchTrace {
                        start_time: Instant::now(),
                        start: location,
                        last: location,
                        left_deadzone_once: !enable_deadzone,
                    },
                );
            }
            TouchPhase::Moved => {
                let mut dragging_just_now = false;

                if let Some(trace) = self.touch_position.get_mut(&finger_id) {
                    if !trace.left_deadzone_once {
                        let distance_to_start = ((trace.start.x - location.x).powi(2)
                            + (trace.start.y - location.y).powi(2))
                        .sqrt();

                        let settings = self.settings.get::<WindowSettings>();
                        if distance_to_start >= settings.touch_deadzone {
                            trace.left_deadzone_once = true;
                        }

                        let timeout_setting = Duration::from_micros(
                            (settings.touch_drag_timeout * 1_000_000.) as u64,
                        );
                        if self.drag_details.is_none()
                            && trace.start_time.elapsed() >= timeout_setting
                        {
                            dragging_just_now = true;
                        }
                    }

                    if self.drag_details.is_some() || dragging_just_now {
                        self.handle_pointer_motion(
                            (location.x, location.y).into(),
                            editor_state,
                            neovim_handler,
                        );
                    }
                    // the double check might seem useless, but the if branch above might set
                    // trace.left_deadzone_once - which urges to check again
                    else if trace.left_deadzone_once {
                        let delta = (trace.last.x - location.x, location.y - trace.last.y).into();

                        // not updating the position would cause the movement to "escalate" from the
                        // starting point
                        trace.last = location;

                        self.handle_pixel_scroll(delta, editor_state, neovim_handler);
                    }
                }

                if dragging_just_now {
                    self.handle_pointer_motion(
                        (location.x, location.y).into(),
                        editor_state,
                        neovim_handler,
                    );
                    self.handle_pointer_transition(
                        MouseButton::Left,
                        true,
                        editor_state,
                        neovim_handler,
                    );
                }
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                if let Some(trace) = self.touch_position.remove(&finger_id) {
                    if self.drag_details.is_some() {
                        self.handle_pointer_transition(
                            MouseButton::Left,
                            false,
                            editor_state,
                            neovim_handler,
                        );
                    }
                    if !trace.left_deadzone_once {
                        self.handle_pointer_motion(
                            (trace.start.x, trace.start.y).into(),
                            editor_state,
                            neovim_handler,
                        );
                        self.handle_pointer_transition(
                            MouseButton::Left,
                            true,
                            editor_state,
                            neovim_handler,
                        );
                        self.handle_pointer_transition(
                            MouseButton::Left,
                            false,
                            editor_state,
                            neovim_handler,
                        );
                    }
                }
            }
        }
    }

    pub fn handle_event(
        &mut self,
        event: &WindowEvent,
        keyboard_manager: &KeyboardManager,
        renderer: &Renderer,
        window: &Window,
        neovim_handler: &NeovimHandler,
    ) -> MouseEventResult {
        let full_region = WindowDrawDetails {
            id: 0,
            region: renderer.window_regions.first().map_or(PixelRect::ZERO, |v| v.region),
            grid_size: renderer.window_regions.first().map_or(GridSize::ZERO, |v| v.grid_size),
            window_type: crate::editor::WindowType::Editor,
        };
        let editor_state = EditorState {
            grid_scale: &renderer.grid_renderer.grid_scale,
            window_regions: &renderer.window_regions,
            full_region,
            window,
            keyboard_manager,
        };
        let hide_mouse_when_typing = self.settings.get::<WindowSettings>().hide_mouse_when_typing;
        let mut overlay_event = OverlayEvent::default();
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let message_selection_event = self.handle_pointer_motion(
                    (position.x as f32, position.y as f32).into(),
                    &editor_state,
                    neovim_handler,
                );
                overlay_event = match message_selection_event {
                    MessageSelectionEvent::Outside => OverlayEvent::default(),
                    event => OverlayEvent::MessageSelection(event),
                };
                if self.mouse_hidden && window.has_focus() {
                    self.request_cursor_visible(window);
                } else if self.cursor_resync_needed && window.has_focus() {
                    self.force_cursor_visible(window);
                }
            }
            WindowEvent::CursorEntered { .. } => {
                if self.mouse_hidden {
                    self.request_cursor_visible(window);
                } else if self.cursor_resync_needed && window.has_focus() {
                    self.force_cursor_visible(window);
                }
            }
            WindowEvent::MouseWheel { delta: MouseScrollDelta::LineDelta(x, y), .. } => {
                self.handle_line_scroll((*x, *y).into(), &editor_state, neovim_handler)
            }
            WindowEvent::MouseWheel { delta: MouseScrollDelta::PixelDelta(delta), .. } => self
                .handle_pixel_scroll(
                    (delta.x as f32, delta.y as f32).into(),
                    &editor_state,
                    neovim_handler,
                ),
            WindowEvent::Touch(Touch { device_id, id, location, phase, .. }) => self.handle_touch(
                (*device_id, *id),
                PixelPos::new(location.x as f32, location.y as f32),
                phase,
                &editor_state,
                neovim_handler,
            ),
            WindowEvent::MouseInput { button, state, .. } => {
                overlay_event = self
                    .handle_pointer_transition(
                        *button,
                        state == &ElementState::Pressed,
                        &editor_state,
                        neovim_handler,
                    )
                    .overlay_event;
            }

            WindowEvent::KeyboardInput { event: key_event, .. }
                if hide_mouse_when_typing
                    && key_event.state == ElementState::Pressed
                    && !self.mouse_hidden
                    && window.has_focus() =>
            {
                self.hide_cursor(window);
            }
            WindowEvent::Focused(focused_event) if hide_mouse_when_typing => {
                self.handle_focus_change(window, *focused_event);
            }
            _ => {}
        }

        // A release outside the window never arrives, and leaving the window or losing focus
        // mid-drag takes the pointer away from the separator: either way the drag ends here,
        // so it cannot carry on with no button held.
        // A tab let go of outside the window is not finished yet: the release still arrives
        // here, and it is the tear-off. Losing the focus or leaving without having left the
        // window ends the press as a pick that went nowhere.
        if self.tab_press.is_some()
            && !self.tab_carried_by_compositor
            && !(matches!(event, WindowEvent::CursorLeft { .. }) && self.tab_left_window)
            && matches!(event, WindowEvent::CursorLeft { .. } | WindowEvent::Focused(false))
        {
            self.tab_press = None;
            self.tab_left_window = false;
            // The press is over with nothing to carry: the pill must not outlive it.
            neovim_handler.send_redraw_event(RedrawEvent::TabDrag(TabDrag::End));
        }
        if matches!(event, WindowEvent::CursorLeft { .. } | WindowEvent::Focused(false))
            && let Some(press) = self.separator_drag.take()
        {
            // A statusline let go of outside the window is not finished yet: the release
            // still arrives here, and says which window it lands on.
            if matches!(event, WindowEvent::CursorLeft { .. })
                && self.drag_left_window
                && is_statusline_grid(press.grid)
            {
                self.separator_drag = Some(press);
            } else {
                neovim_handler.send_redraw_event(RedrawEvent::GutterDrag(GutterDrag::Release));
            }
        }
        if matches!(event, WindowEvent::CursorLeft { .. })
            && self.pointer_shape != PointerShape::Configured
        {
            self.pointer_shape = PointerShape::Configured;
            let icon = self.settings.get::<CmdLineSettings>().mouse_cursor_icon.parse();
            window.set_cursor(Cursor::Icon(icon));
        }

        MouseEventResult { overlay_event }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::CHROME_GRID_BASE;
    use crate::editor::CMDLINE_GRID_ID;
    use crate::editor::SEPARATOR_GRID_BASE;

    const ROW: f32 = 16.0;
    const COLUMN: f32 = 8.0;

    fn region(
        id: u64,
        window_type: WindowType,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) -> WindowDrawDetails {
        WindowDrawDetails {
            id,
            region: PixelRect::from_origin_and_size((x, y).into(), (width, height).into()),
            grid_size: GridSize::new(width as u32, height as u32),
            window_type,
        }
    }

    fn at(x: f32, y: f32) -> PixelPos<f32> { (x, y).into() }

    #[test]
    fn a_separator_column_asks_for_a_sideways_resize() {
        let regions = vec![
            region(2, WindowType::Editor, 0.0, 0.0, 80.0, 160.0),
            region(SEPARATOR_GRID_BASE, WindowType::Chrome, 80.0, 0.0, COLUMN, 160.0),
            region(4, WindowType::Editor, 88.0, 0.0, 80.0, 160.0),
        ];

        assert_eq!(PointerShape::ColumnBoundary, boundary_under(at(84.0, 40.0), &regions, ROW));
    }

    #[test]
    fn a_statusline_with_a_window_below_asks_for_an_upright_resize() {
        let regions = vec![
            region(2, WindowType::Editor, 0.0, 0.0, 160.0, 152.0),
            region(CHROME_GRID_BASE + 1000, WindowType::Chrome, 0.0, 152.0, 160.0, ROW),
            region(4, WindowType::Editor, 0.0, 168.0, 160.0, 152.0),
        ];

        assert_eq!(PointerShape::RowBoundary, boundary_under(at(40.0, 155.0), &regions, ROW));
    }

    #[test]
    fn the_statusline_of_the_last_window_is_no_boundary() {
        let regions = vec![
            region(2, WindowType::Editor, 0.0, 0.0, 160.0, 152.0),
            region(CHROME_GRID_BASE + 1000, WindowType::Chrome, 0.0, 152.0, 160.0, ROW),
            // The footer, which is below the statusline but belongs to no window.
            region(CMDLINE_GRID_ID, WindowType::Chrome, 0.0, 168.0, 160.0, ROW),
        ];

        assert_eq!(PointerShape::Configured, boundary_under(at(40.0, 155.0), &regions, ROW));
    }

    #[test]
    fn a_press_that_does_not_move_is_a_click() {
        let scale = GridScale::new(PixelSize::new(COLUMN, ROW));

        assert!(press_is_click(at(100.0, 100.0), at(100.0, 100.0), scale));
        // Less than a cell is still a click: subpixel scaling can nudge a still pointer.
        assert!(press_is_click(at(100.0, 100.0), at(103.0, 108.0), scale));
        // A cell or more in either direction is a drag.
        assert!(!press_is_click(at(100.0, 100.0), at(109.0, 100.0), scale));
        assert!(!press_is_click(at(100.0, 100.0), at(100.0, 117.0), scale));
    }

    #[test]
    fn a_click_column_is_counted_inside_the_strip() {
        let scale = GridScale::new(PixelSize::new(COLUMN, ROW));
        let origin = at(500.0, 152.0);

        assert_eq!(0, strip_cell(at(500.0, 160.0), origin, scale));
        assert_eq!(0, strip_cell(at(507.0, 160.0), origin, scale));
        assert_eq!(1, strip_cell(at(508.0, 160.0), origin, scale));
        assert_eq!(11, strip_cell(at(588.0, 160.0), origin, scale));
        // A position left of the strip cannot produce a wrapped column.
        assert_eq!(0, strip_cell(at(400.0, 160.0), origin, scale));
    }

    #[test]
    fn text_and_empty_space_keep_the_configured_cursor() {
        let regions = vec![region(2, WindowType::Editor, 0.0, 0.0, 160.0, 160.0)];

        assert_eq!(PointerShape::Configured, boundary_under(at(40.0, 40.0), &regions, ROW));
        assert_eq!(PointerShape::Configured, boundary_under(at(400.0, 400.0), &regions, ROW));
    }

    #[test]
    fn a_canvas_neovim_does_not_lay_out_names_its_own_windows() {
        // Two canvases draw the same coordinates, so the whole-grid region Neovim finds the
        // window through is the wrong answer for the canvas it does not describe.
        let regions = vec![region(5, WindowType::Editor, 0.0, 0.0, 16.0, 160.0)];
        let full = region(0, WindowType::Editor, 0.0, 0.0, 528.0, 320.0);

        let found = window_under_pointer(at(8.0, 40.0), &regions, &full, false);

        assert_eq!(Some(5), found.map(|details| details.id));
    }

    #[test]
    fn a_press_neovim_places_itself_names_no_window() {
        let regions = vec![region(5, WindowType::Editor, 0.0, 0.0, 16.0, 160.0)];
        let full = region(0, WindowType::Editor, 0.0, 0.0, 528.0, 320.0);

        let found = window_under_pointer(at(8.0, 40.0), &regions, &full, true);

        assert_eq!(Some(0), found.map(|details| details.id));
    }
}
