// The fullscreen renderer: a scrollable layout frame on the alternate screen.
//
// Ported from `TuiAltScreen` in packages/tui/src/tui-alt-screen.ts. Instead of the main screen's
// differential line repaint, this renderer paints the viewport row by row with absolute cursor
// addressing, so a frame's cost is the viewport rather than the transcript, and repositioning is
// free.
//
// A frame is the original's `doRender` in order: lay the tree out and paint it into viewport rows
// (`render_layout_frame`), refresh transcript search and re-render once when the selection moved the
// viewport, then composite in order cursor markers, search highlights, the jump-to-end label,
// overlays, the text selection and flashes. Only then is the row diff computed, so every overlay is
// part of the bytes that decide which rows repaint next frame.
//
// Scrolling and everything layered on it work from the layout frame's boxes rather than from the
// painted lines: `boxes_at` answers hit tests, `get_scroll_view_box` finds the clip a scroll view
// paints into, and `get_scrollbar_geometry` places the track and thumb. The renderer never measures
// a component to decide where something is.
//
// Deviations from the original, each forced by Rust's ownership model:
//
//   * Timer-driven work is host-driven, as elsewhere in this crate. [`TuiBase::tick`] advances the
//     clock that hides transient scrollbars and expires flashes; [`TuiBase::selection_auto_scroll_step`]
//     performs one step of drag auto-scroll, which the original schedules every 50 ms.
//   * The clipboard is a host callback ([`AltScreenOptions::copy_selection`]). The crate does provide a
//     command-backed clipboard ([`crate::clipboard::native_clipboard`]), but a renderer is the wrong
//     place to choose one: the host knows whether it is on a desktop, in a container, or on a
//     terminal that only speaks OSC 52. Without a callback a copy falls back to the original's OSC 52
//     write, which needs no clipboard at all.
//   * Mouse dispatch reports `handled`/`changed` (see [`crate::component::MouseResult`]) rather than
//     the original's focus/capture metadata, so gesture capture is owned here.
//   * The viewport's input handling is a [`Screen`] hook rather than an input listener, because a
//     listener would have to re-borrow the renderer while the base is dispatching to it.

use std::any::Any;
use std::cell::RefCell;
use std::fmt::Write;
use std::rc::{Rc, Weak};

use crate::alt_screen_search::{
    AltScreenSearchComponent, AltScreenSearchHighlightRange, AltScreenSearchIndex,
    AltScreenSearchMatch, AltScreenSearchSelectionMode, highlight_search_line,
    reveal_alt_screen_search_match, select_alt_screen_search_match,
};
use crate::ansi::{extract_ansi_code, get_osc8_link_at_column, strip_terminal_sequences};
use crate::component::{
    Component, MouseButton, MouseEvent, MouseEventType, MouseResult, SharedComponent,
};
use crate::components::alt_screen_flash::AltScreenFlash;
use crate::components::scroll_view::{
    ScrollFollow, ScrollOverscroll, ScrollToOptions, ScrollView, ScrollViewOptions,
};
use crate::components::style::{NavigationButtonStyle, Painter};
use crate::composite::composite_line;
use crate::keybindings::get_keybindings;
use crate::keys::is_key_release;
use crate::layout::{
    LayoutBox, LayoutFrame, boxes_at, get_scroll_view_box, get_scroll_views_at,
    get_scrollbar_geometry, render_layout_frame, strip_osc133_zone_prefix_in_place,
    with_scroll_view,
};
use crate::overlay::{OverlayAnchor, OverlayGeometry, OverlayMargin, SizeValue};
use crate::terminal::Terminal;
use crate::terminal_image::{
    ImageProtocol, TerminalCapabilities, capabilities, delete_all_kitty_images,
    delete_all_kitty_placements, delete_kitty_image, get_kitty_image_placement,
    get_kitty_image_placement_rows, is_image_line, set_capabilities,
};
use crate::transform::{get_grapheme_cell_range, slice_by_column, truncate_to_width};
use crate::tui::{CursorPos, OverlayHandle, Screen, StopOptions, TuiBase, TuiMode};
use crate::wheel_scroll::{
    WheelDirection, WheelEnvironment, WheelScrollAccelerator, WheelScrollLines,
};
use crate::width::visible_width;
use unicode_segmentation::UnicodeSegmentation;

const ENTER_ALT_SCREEN: &str = "\x1b[?1049h";
const EXIT_ALT_SCREEN: &str = "\x1b[?1049l";
const DISABLE_AUTOWRAP: &str = "\x1b[?7l";
const ENABLE_AUTOWRAP: &str = "\x1b[?7h";
/// Button-motion tracking: clicks, wheel, selections and scrollbar drags, without every pointer move.
const ENABLE_BUTTON_MOTION_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1004h\x1b[?1006h";
/// All-motion tracking, for terminals that forward movement cheaply.
const ENABLE_ALL_MOTION_MOUSE: &str = "\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1004h\x1b[?1006h";
const DISABLE_MOUSE: &str = "\x1b[?1006l\x1b[?1004l\x1b[?1003l\x1b[?1002l\x1b[?1000l";
const FOCUS_IN: &str = "\x1b[I";
const FOCUS_OUT: &str = "\x1b[O";
const BEGIN_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026h";
const END_SYNCHRONIZED_OUTPUT: &str = "\x1b[?2026l";
const PAGE_SCROLL_OVERLAP: usize = 4;
const ALT_WHEEL_SCROLL_MULTIPLIER: usize = 5;
const MAX_CACHED_OFFSCREEN_KITTY_IMAGES: usize = 16;
const MAX_CACHED_OFFSCREEN_KITTY_TRANSMISSION_BYTES: usize = 32 * 1024 * 1024;
const MAX_CACHED_OFFSCREEN_KITTY_DECODED_BYTES: u64 = 64 * 1024 * 1024;
const DOUBLE_CLICK_INTERVAL_MS: u64 = 500;
const COPY_ERROR_FLASH_DURATION_MS: u64 = 5000;
/// Characters iTerm2 treats as part of a word, so a path or a hyphenated name selects whole.
const TERMINAL_WORD_SELECTION_JOINERS: [&str; 7] = ["/", "-", "+", "\\", "~", "_", "."];

/// Copies selected text to the host's clipboard: `Ok` on success, `Err(message)` to flash why not.
pub type CopySelection = Rc<dyn Fn(&str) -> Result<(), String>>;

/// Opens an OSC 8 hyperlink activated with a primary-button click.
pub type OpenUrl = Rc<dyn Fn(&str)>;

/// Produces the clickable jump-to-end label for the current frame.
pub type ScrollToEndIndicator = Rc<dyn Fn() -> String>;

/// Handles an unmodified secondary-button press as a clipboard paste request.
pub type RightClickPaste = Rc<dyn Fn()>;

/// Terminals that forward a right click to the application *and* paste the clipboard themselves.
///
/// Pasting synthetically on top of theirs would duplicate the paste, so the original skips these.
/// Matched lowercased against `TERM_PROGRAM`, like `RIGHT_CLICK_PASTING_TERMINALS` in
/// `tui-alt-screen.ts`.
const RIGHT_CLICK_PASTING_TERMINALS: [&str; 2] = ["vscode", "tabby"];

/// Whether the terminal pastes the clipboard on a right click by itself.
///
/// The original reads `process.env.TERM_PROGRAM` through `?.toLowerCase()`; an unset variable is
/// `undefined`, which is *not* in the set, so it answers `false` rather than treating "unknown" as
/// a match.
pub fn terminal_pastes_on_right_click(term_program: Option<&str>) -> bool {
    term_program.is_some_and(|program| {
        let lowered = program.to_lowercase();
        RIGHT_CLICK_PASTING_TERMINALS.contains(&lowered.as_str())
    })
}

/// This build's platform under Node's spelling, which is what the original compares against.
///
/// `std::env::consts::OS` says `windows`; `process.platform` says `win32`, and the original tests
/// for `win32`. The mapping is explicit so the comparison above reads the same in both languages.
fn process_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

/// Everything the renderer's behaviour can be configured with.
///
/// Each field mirrors a `TuiAltScreenOptions` entry; `None` means the original's default.
#[derive(Clone, Default)]
pub struct AltScreenOptions {
    /// Logical lines per wheel event; the original defaults to one, unaccelerated.
    pub wheel_scroll_lines: Option<WheelScrollLines>,
    /// Capture mouse events for viewport scrolling and text selection (default true).
    pub mouse: Option<bool>,
    /// Copy a finished selection automatically (default true).
    pub copy_on_select: Option<bool>,
    /// Write the selection to the host clipboard; without one an OSC 52 write is used.
    pub copy_selection: Option<CopySelection>,
    /// Render a clickable label on the last viewport row while a follow-end view is scrolled up.
    pub scroll_to_end_indicator: Option<ScrollToEndIndicator>,
    /// Open an OSC 8 hyperlink activated with a primary-button click.
    pub open_url: Option<OpenUrl>,
    /// Style a non-current transcript search match.
    pub search_match_style: Option<Painter>,
    /// Style the current transcript search match.
    pub search_current_match_style: Option<Painter>,
    /// Style a transcript search navigation button.
    pub search_navigation_button_style: Option<NavigationButtonStyle>,
    /// Handle an unmodified secondary-button press as a clipboard paste.
    ///
    /// Only consulted on Windows, and only for terminals that do not paste themselves; see
    /// [`terminal_pastes_on_right_click`]. The original's comment says it is currently enabled on
    /// Windows only, which is why the platform is a field below rather than a compile-time test.
    pub on_right_click_paste: Option<RightClickPaste>,
    /// The platform to test against `win32`, defaulting to this build's platform.
    ///
    /// A field because the original reads `process.platform` directly and a unit test cannot set
    /// it without mutating process-wide state other tests observe.
    pub platform: Option<String>,
    /// `TERM_PROGRAM` as the right-click check sees it, defaulting to the process environment.
    ///
    /// Injectable for the same reason as `platform`: the original reads `process.env` directly, and
    /// a test needs to exercise the terminals that paste on their own.
    pub term_program: Option<String>,
}

/// A Kitty image this renderer has uploaded, and what it costs to keep.
#[derive(Debug, Clone, Copy)]
struct CachedKittyImage {
    transmission_generation: u64,
    transmission_bytes: usize,
    estimated_decoded_bytes: u64,
}

/// One end of a selection, in content coordinates of its scroll view.
#[derive(Clone)]
struct SelectionPoint {
    row: usize,
    col: usize,
    scroll_view: Option<SharedComponent>,
    /// Whether this point lies between terminal cells rather than on a cell.
    boundary: bool,
}

#[derive(Clone)]
struct SelectionRange {
    start: SelectionPoint,
    end: SelectionPoint,
}

/// A selection in screen cells.
///
/// Rows and columns are signed because a scroll view's content can start above the viewport: a
/// selection anchored there maps to a negative row, which the row filter then skips. Widening it to
/// `usize` would turn that into a wrapped positive index and paint the wrong rows.
#[derive(Clone, Copy)]
struct ScreenSelectionPoint {
    row: isize,
    col: isize,
    boundary: bool,
}

#[derive(Clone, Copy)]
struct ScreenSelection {
    start: ScreenSelectionPoint,
    end: ScreenSelectionPoint,
}

/// How a click expands a selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SelectionGranularity {
    #[default]
    Character,
    Word,
    Line,
}

/// The previous click, for the double- and triple-click cycle.
#[derive(Clone)]
struct ClickTarget {
    timestamp: u64,
    count: usize,
    row: usize,
    scroll_view: Option<SharedComponent>,
    word_start: usize,
    word_end: usize,
}

/// An SGR (or legacy X10) mouse report.
#[derive(Debug, Clone, Copy)]
struct SgrMouseEvent {
    button: u16,
    x: isize,
    y: isize,
    release: bool,
}

/// A wheel report, with the button bits needed for the Alt multiplier.
#[derive(Debug, Clone, Copy)]
struct WheelEvent {
    direction: WheelDirection,
    x: isize,
    y: isize,
    button: u16,
}

/// A scrollbar being dragged, and where on the thumb the pointer grabbed it.
struct ScrollbarDrag {
    scroll_view: SharedComponent,
    grab_offset: isize,
}

/// A scrollbar under the pointer.
struct ScrollbarTarget {
    scroll_view: SharedComponent,
    geometry: crate::layout::ScrollbarGeometry,
}

/// Where the jump-to-end label was painted, for click hit testing.
#[derive(Debug, Clone, Copy)]
struct ScrollToEndIndicatorRect {
    row: isize,
    column: isize,
    width: usize,
}

/// The mounted search: everything a frame recomputes between the box and the overlay.
///
/// Held behind an `Rc<RefCell<..>>` because the search box's `on_query_change` callback runs while
/// the component itself is mutably borrowed; it may only touch this state, never the renderer.
struct SearchState {
    component: Option<SharedComponent>,
    index: AltScreenSearchIndex,
    query: String,
    matches: Vec<AltScreenSearchMatch>,
    /// Selected match index, `-1` before the first selection.
    selected_index: i64,
    selected_key: Option<String>,
    anchor_row: usize,
    /// The primary scroll view's offset as of the last frame, the anchor fallback.
    scroll_top: usize,
    selection_mode: AltScreenSearchSelectionMode,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            component: None,
            index: AltScreenSearchIndex::default(),
            query: String::new(),
            matches: Vec::new(),
            selected_index: -1,
            selected_key: None,
            anchor_row: 0,
            scroll_top: 0,
            selection_mode: AltScreenSearchSelectionMode::Query,
        }
    }
}

/// A component a mouse gesture is being delivered to, with the bounds to translate into.
///
/// The original's `TuiMouseDispatchTarget` carries the origin captured when the gesture started and
/// retargets every later event with it, so a drag keeps addressing the component it pressed.
#[derive(Clone)]
struct MouseTarget {
    component: SharedComponent,
    bounds: crate::component::Bounds,
}

/// The last click that reached a component, for post-release click events.
struct ComponentClick {
    timestamp: u64,
    count: usize,
    component: SharedComponent,
    x: isize,
    y: isize,
}

/// The alternate-screen renderer's frame state.
pub struct AltScreen {
    /// The lines painted last frame, one per terminal row.
    previous_screen: Vec<String>,
    /// The document left on the main screen when the renderer stopped.
    last_document: Vec<String>,
    previous_screen_width: usize,
    previous_screen_height: usize,
    /// An explicit layout root; without one the implicit scroll view over the mounted children is.
    layout_root: Option<SharedComponent>,
    current_layout: Option<LayoutFrame>,
    implicit_scroll_view: Option<SharedComponent>,
    flashes: AltScreenFlash,
    /// Weak handle to the base, for the callbacks that must ask it for a frame or an overlay.
    self_ref: Weak<RefCell<TuiBase<AltScreen>>>,
    /// From `start` until `stop`: outside that range the alternate screen is not ours to paint.
    alt_screen_active: bool,
    /// Whether mouse reporting is on; the terminal gets tracking sequences only then.
    mouse_enabled: bool,
    image_protocol: Option<ImageProtocol>,
    /// Capabilities saved while iTerm2 images are withheld from the ordinary render path.
    saved_capabilities: Option<TerminalCapabilities>,
    uploaded_kitty_images: Vec<(u64, CachedKittyImage)>,
    selection_anchor: Option<SelectionPoint>,
    selection_focus: Option<SelectionPoint>,
    selection_granularity: SelectionGranularity,
    selection_initial_range: Option<SelectionRange>,
    last_click: Option<ClickTarget>,
    selection_drag_pointer: Option<(isize, isize)>,
    /// -1 upward, 0 none, 1 downward; the direction the drag auto-scroll is moving.
    selection_auto_scroll_direction: i8,
    selection_press_active: bool,
    selection_dragged: bool,
    scrollbar_drag: Option<ScrollbarDrag>,
    scrollbar_hover: Option<SharedComponent>,
    scroll_to_end_indicator_rect: Option<ScrollToEndIndicatorRect>,
    active_search: Option<Rc<RefCell<SearchState>>>,
    search_overlay: Option<OverlayHandle>,
    pressed_url: Option<String>,
    mouse_capture: Option<MouseTarget>,
    mouse_press_target: Option<MouseTarget>,
    mouse_press_point: Option<(isize, isize)>,
    mouse_press_moved: bool,
    last_component_click: Option<ComponentClick>,
    wheel_scroll: WheelScrollAccelerator,
    search_match_style: Painter,
    search_current_match_style: Painter,
    search_navigation_button_style: NavigationButtonStyle,
    scroll_to_end_indicator: Option<ScrollToEndIndicator>,
    open_url: Option<OpenUrl>,
    copy_on_select: bool,
    copy_selection: Option<CopySelection>,
    /// The host's secondary-button paste handler, if it registered one.
    on_right_click_paste: Option<RightClickPaste>,
    /// The platform string to compare against `win32`.
    platform: String,
    /// `TERM_PROGRAM`, for the terminals that paste on their own.
    term_program: Option<String>,
    /// Last clock value the host reported; every deadline and click interval uses it.
    now_ms: u64,
    /// The terminal size the last frame or input saw, for selection arithmetic outside a frame.
    columns: usize,
    rows: usize,
}

/// The base state type of a fullscreen TUI: the base plus the viewport renderer's frame state.
pub type TuiAltScreen = TuiBase<AltScreen>;

/// A component that renders the base's mounted children, the original's `implicitDocument`.
struct ImplicitDocument {
    base: Weak<RefCell<TuiBase<AltScreen>>>,
}

impl Component for ImplicitDocument {
    fn render(&self, width: usize) -> Vec<String> {
        self.base
            .upgrade()
            .map(|base| base.borrow().render(width))
            .unwrap_or_default()
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        if let Some(base) = self.base.upgrade() {
            base.borrow()
                .handle_mouse(event, event.screen_x, event.screen_y);
        }
        MouseResult::ignored()
    }

    fn invalidate(&mut self) {
        if let Some(base) = self.base.upgrade() {
            base.borrow().invalidate();
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

impl TuiBase<AltScreen> {
    /// A renderer that draws into the terminal's alternate screen.
    pub fn alt_screen(terminal: Box<dyn Terminal>) -> Rc<RefCell<Self>> {
        TuiBase::alt_screen_with_options(terminal, AltScreenOptions::default())
    }

    /// A fullscreen renderer configured with `options`.
    pub fn alt_screen_with_options(
        terminal: Box<dyn Terminal>,
        options: AltScreenOptions,
    ) -> Rc<RefCell<Self>> {
        let base = TuiBase::new(terminal, TuiMode::Fullscreen, AltScreen::new(options));
        let weak = Rc::downgrade(&base);
        base.borrow().with_screen(|screen| screen.attach(&weak));
        base
    }

    /// Whether the alternate screen is currently ours.
    pub fn alt_screen_is_active(&self) -> bool {
        self.with_screen(|screen| screen.is_active())
    }

    /// The lines painted last frame.
    pub fn alt_screen_lines(&self) -> Vec<String> {
        self.with_screen(|screen| screen.screen_lines().to_vec())
    }

    /// The document left on the main screen, for a host that redirects it.
    pub fn alt_screen_document(&self) -> Vec<String> {
        self.with_screen(|screen| screen.last_document.clone())
    }

    /// Enable or disable mouse reporting for the next frame.
    pub fn set_mouse_enabled(&self, enabled: bool) {
        self.with_screen(|screen| screen.set_mouse_enabled(enabled));
    }

    /// Copy a finished text selection automatically, or leave it to the copy key.
    pub fn set_copy_on_select(&self, enabled: bool) {
        self.with_screen(|screen| screen.copy_on_select = enabled);
    }

    /// The document the frame is built from: the layout root when one is set, the mounted children
    /// otherwise. This is the original's `render(width)` override on `TuiAltScreen`.
    pub fn alt_screen_render(&self, width: usize) -> Vec<String> {
        match self.with_screen(|screen| screen.layout_root.clone()) {
            Some(root) => root.borrow().render(width),
            None => self.render(width),
        }
    }

    /// Replace the layout root, or clear it to go back to the implicit document.
    pub fn set_layout_root(&self, root: Option<SharedComponent>) {
        let changed = self.with_screen(|screen| screen.set_layout_root(root));
        if changed {
            self.request_render(false);
        }
    }

    /// The primary scroll view's offset in lines.
    pub fn viewport_top(&self) -> usize {
        self.with_screen(|screen| scroll_top_of(&screen.primary_scroll_view()))
    }

    /// Whether the primary scroll view is pinned to the content end.
    pub fn is_following_output(&self) -> bool {
        self.with_screen(|screen| is_following_end_of(&screen.primary_scroll_view()))
    }

    /// Scroll the primary scroll view by `lines`, negative for up.
    pub fn scroll_by(&self, lines: f64) {
        self.with_screen(|screen| screen.scroll_by(lines, self));
    }

    /// Scroll the primary scroll view to the top.
    pub fn scroll_to_top(&self) {
        self.with_screen(|screen| screen.scroll_to_top(self));
    }

    /// Scroll the primary scroll view to the content end, restoring follow-end.
    pub fn scroll_to_bottom(&self) {
        self.with_screen(|screen| screen.scroll_to_bottom(self));
    }

    /// Change the wheel line count and forget the current gesture.
    pub fn set_wheel_scroll_lines(&self, lines: WheelScrollLines) {
        self.with_screen(|screen| screen.wheel_scroll.set_lines(lines));
    }

    /// Whether a text selection is active.
    pub fn has_active_selection(&self) -> bool {
        self.with_screen(|screen| screen.has_active_selection())
    }

    /// Advance every host-driven deadline: flashes and transient scrollbars.
    ///
    /// Returns whether a frame is needed, which lets a host that also drives the render loop skip the
    /// request. `now_ms` is the host's monotonic clock; only differences matter.
    pub fn tick(&self, now_ms: u64) -> bool {
        self.with_screen(|screen| screen.tick(now_ms))
    }

    /// The earliest time [`Self::tick`] has work to do, or `None` when nothing is pending.
    pub fn next_deadline(&self) -> Option<u64> {
        self.with_screen(|screen| screen.next_deadline())
    }

    /// Perform one step of drag auto-scroll, for a host driving the original's 50 ms timer.
    pub fn selection_auto_scroll_step(&self) -> bool {
        self.with_screen(|screen| screen.auto_scroll_selection(self))
    }

    /// Whether a drag is currently auto-scrolling.
    pub fn is_selection_auto_scrolling(&self) -> bool {
        self.with_screen(|screen| screen.selection_auto_scroll_direction != 0)
    }

    /// Copy the active selection through the configured clipboard path.
    pub fn copy_active_selection_to_clipboard(&self) -> bool {
        self.with_screen(|screen| screen.copy_active_selection_to_clipboard(self))
    }

    /// Show a transient message in the alternate-screen flash stack.
    pub fn flash(&self, message: impl Into<String>) {
        let now = self.with_screen(|screen| screen.now_ms);
        self.with_screen(|screen| screen.flashes.flash_default(message, now));
    }

    /// Drop the text selection and the multi-click history.
    pub fn reset_text_selection(&self) {
        self.with_screen(|screen| screen.reset_text_selection());
    }

    /// The search's selected match index and match count, when a search is open.
    pub fn search_selection(&self) -> Option<(i64, usize)> {
        self.with_screen(|screen| {
            screen.active_search.as_ref().map(|state| {
                let state = state.borrow();
                (state.selected_index, state.matches.len())
            })
        })
    }

    /// Where the jump-to-end label was painted last frame, if it was.
    pub fn scroll_to_end_indicator(&self) -> Option<(isize, isize, usize)> {
        self.with_screen(|screen| {
            screen
                .scroll_to_end_indicator_rect
                .map(|rect| (rect.row, rect.column, rect.width))
        })
    }
}

impl AltScreen {
    fn new(options: AltScreenOptions) -> Self {
        let search_match_style = options
            .search_match_style
            .unwrap_or_else(|| Rc::new(|text: &str| format!("\x1b[4m{text}\x1b[24m")));
        let search_current_match_style = options
            .search_current_match_style
            .unwrap_or_else(|| Rc::new(|text: &str| format!("\x1b[1;7m{text}\x1b[22;27m")));
        Self {
            previous_screen: Vec::new(),
            last_document: Vec::new(),
            previous_screen_width: 0,
            previous_screen_height: 0,
            layout_root: None,
            current_layout: None,
            implicit_scroll_view: None,
            flashes: AltScreenFlash::new(None),
            self_ref: Weak::new(),
            alt_screen_active: false,
            mouse_enabled: options.mouse.unwrap_or(true),
            image_protocol: None,
            saved_capabilities: None,
            uploaded_kitty_images: Vec::new(),
            selection_anchor: None,
            selection_focus: None,
            selection_granularity: SelectionGranularity::Character,
            selection_initial_range: None,
            last_click: None,
            selection_drag_pointer: None,
            selection_auto_scroll_direction: 0,
            selection_press_active: false,
            selection_dragged: false,
            scrollbar_drag: None,
            scrollbar_hover: None,
            scroll_to_end_indicator_rect: None,
            active_search: None,
            search_overlay: None,
            pressed_url: None,
            mouse_capture: None,
            mouse_press_target: None,
            mouse_press_point: None,
            mouse_press_moved: false,
            last_component_click: None,
            wheel_scroll: WheelScrollAccelerator::with_environment(
                options
                    .wheel_scroll_lines
                    .unwrap_or(WheelScrollLines::Fixed(1)),
                WheelEnvironment::from_process(),
            ),
            search_match_style,
            search_current_match_style,
            search_navigation_button_style: options
                .search_navigation_button_style
                .unwrap_or_else(|| Rc::new(|text: &str, _hovered: bool| text.to_string())),
            scroll_to_end_indicator: options.scroll_to_end_indicator,
            open_url: options.open_url,
            copy_on_select: options.copy_on_select.unwrap_or(true),
            copy_selection: options.copy_selection,
            on_right_click_paste: options.on_right_click_paste,
            platform: options
                .platform
                .unwrap_or_else(|| process_platform().to_string()),
            term_program: options
                .term_program
                .or_else(|| std::env::var("TERM_PROGRAM").ok()),
            now_ms: 0,
            columns: 1,
            rows: 1,
        }
    }

    /// Wire the renderer to its base: build the implicit document and scroll view, and give the
    /// components that request frames a handle back.
    fn attach(&mut self, weak: &Weak<RefCell<TuiBase<AltScreen>>>) {
        self.self_ref = weak.clone();
        let document: SharedComponent =
            Rc::new(RefCell::new(ImplicitDocument { base: weak.clone() }));
        let view = Rc::new(RefCell::new(ScrollView::new(
            Rc::clone(&document),
            ScrollViewOptions {
                follow: ScrollFollow::End,
                primary: true,
                ..ScrollViewOptions::default()
            },
        )));
        let Some(base) = weak.upgrade() else {
            return;
        };
        view.borrow_mut()
            .set_render_handle(Some(TuiBase::view_handle(&base)));
        self.flashes
            .set_render_handle(Some(TuiBase::render_handle(&base)));
        // The scroll view owns the document, so the renderer only keeps the view.
        self.implicit_scroll_view = Some(view);
    }

    /// Whether the alternate screen is currently ours.
    pub fn is_active(&self) -> bool {
        self.alt_screen_active
    }

    /// The lines painted last frame.
    pub fn screen_lines(&self) -> &[String] {
        &self.previous_screen
    }

    /// Enable or disable mouse reporting for the next frame.
    pub fn set_mouse_enabled(&mut self, enabled: bool) {
        self.mouse_enabled = enabled;
    }

    /// Replace the layout root; returns whether it changed.
    fn set_layout_root(&mut self, root: Option<SharedComponent>) -> bool {
        let changed = match (&self.layout_root, &root) {
            (None, None) => false,
            (Some(current), Some(next)) => !Rc::ptr_eq(current, next),
            _ => true,
        };
        if !changed {
            return false;
        }
        self.layout_root = root;
        self.current_layout = None;
        self.install_view_handles();
        true
    }

    /// Give every scroll view in the mounted root a handle to ask for frames.
    ///
    /// The original hands each scroll view the `requestRender` callback through `updateLayout` on
    /// every frame; the port's `ScrollView` holds it instead, so it is installed once at mount. A
    /// scroll view the host inserts into an already-mounted tree afterwards sets its own handle, the
    /// same way any component that wants frames does.
    fn install_view_handles(&mut self) {
        let Some(this) = self.self_ref.upgrade() else {
            return;
        };
        let handle = TuiBase::view_handle(&this);
        let Some(root) = self.layout_root.clone() else {
            return;
        };
        for scroll_view in collect_scroll_views_of(&root) {
            with_scroll_view(&scroll_view, |view| {
                if !view.has_render_handle() {
                    view.set_render_handle(Some(handle.clone()));
                }
            });
        }
    }

    /// The scroll view the viewport keys act on.
    fn primary_scroll_view(&self) -> SharedComponent {
        self.current_layout
            .as_ref()
            .and_then(|layout| layout.primary_scroll_view.clone())
            .or_else(|| self.implicit_scroll_view.clone())
            .expect("the implicit scroll view exists once the renderer is attached")
    }

    fn implicit_scroll_view(&self) -> SharedComponent {
        self.implicit_scroll_view
            .clone()
            .expect("the implicit scroll view exists once the renderer is attached")
    }

    /// Delete every image this renderer placed, for a terminal that speaks Kitty.
    fn kitty_image_deletion(&self) -> String {
        if self.image_protocol == Some(ImageProtocol::Kitty) {
            delete_all_kitty_images()
        } else {
            String::new()
        }
    }

    fn mouse_sequence(&self) -> String {
        if !self.mouse_enabled {
            return String::new();
        }
        // Multiplexers lag when every pointer movement is forwarded, so they get button motion only.
        let term = std::env::var("TERM").unwrap_or_default().to_lowercase();
        let multiplexed = std::env::var_os("TMUX").is_some()
            || std::env::var_os("ZELLIJ").is_some()
            || std::env::var_os("STY").is_some()
            || term.starts_with("tmux")
            || term.starts_with("screen");
        if multiplexed {
            ENABLE_BUTTON_MOTION_MOUSE.to_string()
        } else {
            ENABLE_ALL_MOTION_MOUSE.to_string()
        }
    }

    /// The terminal rows and columns, never zero.
    fn size(base: &TuiBase<AltScreen>) -> (usize, usize) {
        (base.columns().max(1), base.rows().max(1))
    }

    fn scroll_by(&mut self, lines: f64, base: &TuiBase<AltScreen>) {
        scroll_by_view(&self.primary_scroll_view(), lines);
        base.request_view_render();
    }

    fn scroll_to_top(&mut self, base: &TuiBase<AltScreen>) {
        scroll_to_start(&self.primary_scroll_view());
        base.request_view_render();
    }

    fn scroll_to_bottom(&mut self, base: &TuiBase<AltScreen>) {
        scroll_to_end(&self.primary_scroll_view());
        base.request_view_render();
    }

    /// Jump to the previous or next OSC 133 prompt marker in the primary scroll view.
    fn scroll_to_prompt(&mut self, direction: i8, base: &TuiBase<AltScreen>) {
        let Some(layout) = self.current_layout.as_ref() else {
            return;
        };
        let scroll_view = self.primary_scroll_view();
        let Some(lines) = get_scroll_view_box(layout, &scroll_view)
            .and_then(|box_| box_.scroll_content_lines.clone())
        else {
            return;
        };

        let start = scroll_top_of(&scroll_view) as isize + direction as isize;
        let mut row = start;
        while row >= 0 && (row as usize) < lines.len() {
            if lines.get(row as usize).is_some_and(is_prompt_start) {
                scroll_to_view(&scroll_view, row as f64, false);
                base.request_view_render();
                return;
            }
            row += direction as isize;
        }
    }

    fn position_matches(&self, point: &SelectionPoint) -> Option<String> {
        let layout = self.current_layout.as_ref()?;
        let scroll_view = point.scroll_view.as_ref()?;
        let lines = get_scroll_view_box(layout, scroll_view)?
            .scroll_content_lines
            .as_ref()?;
        Some(lines.get(point.row).unwrap_or_default().to_string())
    }

    // -------------------------------------------------------------------------
    // Search
    // -------------------------------------------------------------------------

    fn toggle_search(&mut self) {
        if self.active_search.is_some() {
            self.close_search();
            return;
        }
        let state: Rc<RefCell<SearchState>> = Rc::new(RefCell::new(SearchState::default()));
        let callback_state = Rc::clone(&state);
        let callback_base = self.self_ref.clone();
        let component = Rc::new(RefCell::new(AltScreenSearchComponent::new(
            Box::new(move |query: &str| {
                let mut state = callback_state.borrow_mut();
                if state.query == query {
                    return;
                }
                // A new query re-anchors at the current selection, or at the viewport top.
                state.anchor_row = usize::try_from(state.selected_index)
                    .ok()
                    .and_then(|index| state.matches.get(index))
                    .and_then(|match_| match_.segments.first())
                    .map(|segment| segment.row)
                    .unwrap_or(state.scroll_top);
                state.query = query.to_string();
                state.selection_mode = AltScreenSearchSelectionMode::Query;
                drop(state);
                if let Some(base) = callback_base.upgrade() {
                    base.borrow().request_render(false);
                }
            }),
            Rc::clone(&self.search_navigation_button_style),
        )));
        let component_shared: SharedComponent = component;
        let scroll_top = scroll_top_of(&self.primary_scroll_view());
        {
            let mut state = state.borrow_mut();
            state.component = Some(Rc::clone(&component_shared));
            state.anchor_row = scroll_top;
            state.scroll_top = scroll_top;
        }
        self.active_search = Some(state);
        let Some(base) = self.self_ref.upgrade() else {
            return;
        };
        let geometry = OverlayGeometry {
            anchor: OverlayAnchor::TopRight,
            width: Some(SizeValue::Percent(40.0)),
            min_width: Some(32),
            margin: OverlayMargin::all(1),
            ..OverlayGeometry::default()
        };
        self.search_overlay = Some(TuiBase::show_overlay(
            &base,
            component_shared,
            geometry,
            false,
            None,
        ));
    }

    fn close_search(&mut self) {
        if self.active_search.take().is_none() {
            return;
        }
        if let Some(overlay) = self.search_overlay.take() {
            overlay.hide();
        } else if let Some(base) = self.self_ref.upgrade() {
            base.borrow().request_render(false);
        }
    }

    fn navigate_search(&mut self, direction: i8, base: &TuiBase<AltScreen>) {
        let Some(state) = self.active_search.as_ref() else {
            return;
        };
        let mut state = state.borrow_mut();
        if state.query.is_empty() {
            return;
        }
        state.selection_mode = if direction < 0 {
            AltScreenSearchSelectionMode::Previous
        } else {
            AltScreenSearchSelectionMode::Next
        };
        drop(state);
        base.request_render(false);
    }

    fn search_navigation_direction_at(&self, x: isize, y: isize) -> Option<i8> {
        let bounds = self.search_overlay.as_ref()?.get_bounds()?;
        if x < bounds.x
            || x >= bounds.x + bounds.width as isize
            || y < bounds.y
            || y >= bounds.y + bounds.height as isize
        {
            return None;
        }
        let state = self.active_search.as_ref()?;
        let component = state.borrow().component.clone()?;
        let mut component = component.borrow_mut();
        let search = component
            .as_any_mut()
            .downcast_mut::<AltScreenSearchComponent>()?;
        search.navigation_direction_at((y - bounds.y) as usize, x - bounds.x)
    }

    fn set_hovered_search_direction(&mut self, direction: Option<i8>) -> bool {
        let Some(state) = self.active_search.as_ref() else {
            return false;
        };
        let Some(component) = state.borrow().component.clone() else {
            return false;
        };
        let mut component = component.borrow_mut();
        let Some(search) = component
            .as_any_mut()
            .downcast_mut::<AltScreenSearchComponent>()
        else {
            return false;
        };
        search.set_hovered_navigation_direction(direction)
    }

    fn handle_search_mouse_event(&mut self, event: SgrMouseEvent) -> bool {
        if self.active_search.is_none() {
            return false;
        }
        let direction = self.search_navigation_direction_at(event.x, event.y);
        if self.set_hovered_search_direction(direction) {
            if let Some(base) = self.self_ref.upgrade() {
                base.borrow().request_render(false);
            }
        }
        if direction.is_none()
            || event.release
            || (event.button & 32) != 0
            || (event.button & 3) != 0
        {
            return false;
        }
        let direction = direction.unwrap_or(1);
        if let Some(base) = self.self_ref.upgrade() {
            self.navigate_search(direction, &base.borrow());
        }
        true
    }

    /// Recompute the matches and reveal the selected one.
    ///
    /// Returns whether the viewport had to move, which is when the caller re-renders the frame so
    /// the highlight lands on the new rows.
    fn refresh_search(&mut self, layout: &LayoutFrame) -> bool {
        let Some(state_rc) = self.active_search.as_ref().map(Rc::clone) else {
            return false;
        };
        let scroll_view = layout
            .primary_scroll_view
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view());
        let box_ = get_scroll_view_box(layout, &scroll_view);
        let lines = box_.and_then(|box_| box_.scroll_content_lines.clone());
        let mut state = state_rc.borrow_mut();
        state.scroll_top = scroll_top_of(&scroll_view);
        let Some(lines) = lines else {
            state.matches.clear();
            state.selected_index = -1;
            state.selected_key = None;
            state.selection_mode = AltScreenSearchSelectionMode::Retain;
            set_search_result(&state, -1, 0);
            return false;
        };
        if state.query.trim().is_empty() {
            state.matches.clear();
            state.selected_index = -1;
            state.selected_key = None;
            state.selection_mode = AltScreenSearchSelectionMode::Retain;
            set_search_result(&state, -1, 0);
            return false;
        }

        let should_reveal = state.selection_mode != AltScreenSearchSelectionMode::Retain;
        let query = state.query.clone();
        // The search index compares whole lines, so it works on one buffer; segments are flattened
        // only while a search is open.
        let result = state.index.search(&lines.to_flat(), &query);
        state.matches = result.matches;
        if !result.changed && state.selection_mode == AltScreenSearchSelectionMode::Retain {
            return false;
        }

        let selection = select_alt_screen_search_match(
            &state.matches,
            state.selection_mode,
            state.selected_index,
            state.selected_key.as_deref(),
            state.anchor_row,
            result.changed,
        );
        state.selected_index = selection.index.map(|index| index as i64).unwrap_or(-1);
        state.selected_key = selection.key;
        state.selection_mode = AltScreenSearchSelectionMode::Retain;
        let count = state.matches.len();
        set_search_result(&state, state.selected_index, count);
        if !should_reveal {
            return false;
        }
        let viewport_height = viewport_height_of(&scroll_view);
        if viewport_height == 0 {
            return false;
        }
        let before = scroll_top_of(&scroll_view);
        let target = reveal_alt_screen_search_match(
            &state.matches,
            selection.index,
            before,
            viewport_height,
        );
        drop(state);
        scroll_to_view(&scroll_view, target as f64, true);
        scroll_top_of(&scroll_view) != before
    }

    /// Style the scroll view's rows with the ranges the search found.
    fn apply_search_highlights(&self, screen: Vec<String>, layout: &LayoutFrame) -> Vec<String> {
        let Some(state_rc) = self.active_search.as_ref() else {
            return screen;
        };
        let state = state_rc.borrow();
        if state.selected_index < 0 || state.matches.is_empty() {
            return screen;
        }
        let scroll_view = layout
            .primary_scroll_view
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view());
        let Some(box_) = get_scroll_view_box(layout, &scroll_view) else {
            return screen;
        };

        let scrollbar_column = get_scrollbar_geometry(box_, false).map(|geometry| geometry.column);
        let min_row = box_.rect.y.max(box_.clip.y).max(0);
        let max_row = (screen.len() as isize)
            .min(box_.rect.y + box_.rect.height as isize)
            .min(box_.clip.y + box_.clip.height as isize);
        let min_column = box_.rect.x.max(box_.clip.x).max(0);
        let max_column = (self.terminal_columns() as isize)
            .min(box_.rect.x + box_.rect.width as isize)
            .min(box_.clip.x + box_.clip.width as isize)
            .min(scrollbar_column.unwrap_or(isize::MAX));
        let scroll_top = scroll_top_of(&scroll_view) as isize;
        let min_content_row = scroll_top + min_row - box_.rect.y;
        let max_content_row = scroll_top + max_row - box_.rect.y - 1;

        // Matches are sorted by row, so the visible slice is found by bisecting on the last segment.
        let mut low = 0usize;
        let mut high = state.matches.len();
        while low < high {
            let middle = low + (high - low) / 2;
            let match_ = &state.matches[middle];
            let last_row = match_
                .segments
                .last()
                .map(|segment| segment.row as isize)
                .unwrap_or(-1);
            if last_row < min_content_row {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let mut ranges: Vec<(usize, Vec<AltScreenSearchHighlightRange>)> = Vec::new();
        for (match_index, match_) in state.matches.iter().enumerate().skip(low) {
            let first_row = match_
                .segments
                .first()
                .map(|segment| segment.row as isize)
                .unwrap_or(0);
            if first_row > max_content_row {
                break;
            }
            for segment in &match_.segments {
                let row = box_.rect.y + segment.row as isize - scroll_top;
                if row < min_row || row >= max_row {
                    continue;
                }
                let start_col = min_column.max(box_.rect.x + segment.start_col as isize);
                let end_col = max_column.min(box_.rect.x + segment.end_col as isize);
                if end_col <= start_col {
                    continue;
                }
                let range = AltScreenSearchHighlightRange {
                    start_col: start_col as usize,
                    end_col: end_col as usize,
                    current: match_index == state.selected_index as usize,
                };
                match ranges
                    .iter_mut()
                    .find(|(existing, _)| *existing == row as usize)
                {
                    Some((_, existing)) => existing.push(range),
                    None => ranges.push((row as usize, vec![range])),
                }
            }
        }

        let mut result = screen;
        for (row, mut row_ranges) in ranges {
            let Some(line) = result.get(row) else {
                continue;
            };
            if is_image_line(line) {
                continue;
            }
            result[row] = highlight_search_line(
                line,
                &mut row_ranges,
                &self.search_match_style,
                &self.search_current_match_style,
            );
        }
        result
    }

    // -------------------------------------------------------------------------
    // Overlays and compositing
    // -------------------------------------------------------------------------

    /// Composite the clickable jump-to-end label on the last viewport row of a scrolled follow view.
    fn composite_scroll_to_end_indicator(
        &mut self,
        screen: Vec<String>,
        layout: &LayoutFrame,
        width: usize,
    ) -> Vec<String> {
        self.scroll_to_end_indicator_rect = None;
        let Some(indicator) = self.scroll_to_end_indicator.clone() else {
            return screen;
        };
        let scroll_view = layout
            .primary_scroll_view
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view());
        if !follow_end_of(&scroll_view) || is_following_end_of(&scroll_view) {
            return screen;
        }
        let Some(box_) = get_scroll_view_box(layout, &scroll_view) else {
            return screen;
        };
        let clip = box_.clip;
        if clip.width == 0 || clip.height == 0 {
            return screen;
        }
        let row = clip.y + clip.height as isize - 1;
        if row < 0 || row as usize >= screen.len() || is_image_line(&screen[row as usize]) {
            return screen;
        }
        let scrollbar_column = get_scrollbar_geometry(box_, false).map(|geometry| geometry.column);
        let label = truncate_to_width(&indicator(), clip.width, "", false);
        let label_width = visible_width(&label);
        let column = clip.x + (clip.width as isize - label_width as isize) / 2;
        let right_edge = scrollbar_column.unwrap_or(clip.x + clip.width as isize);
        let available_width = (right_edge - column).max(0) as usize;
        let text = truncate_to_width(&label, available_width, "", false);
        let text_width = visible_width(&text);
        if text_width == 0 {
            return screen;
        }
        let mut result = screen;
        result[row as usize] = composite_line(
            &result[row as usize],
            &text,
            column.max(0) as usize,
            text_width,
            width,
        );
        self.scroll_to_end_indicator_rect = Some(ScrollToEndIndicatorRect {
            row,
            column,
            width: text_width,
        });
        result
    }

    /// Composite flash messages right-aligned on the last rows.
    fn composite_flashes(&self, screen: Vec<String>, width: usize, height: usize) -> Vec<String> {
        let flash_lines = self.flashes.render(width);
        let flash_lines: Vec<String> = flash_lines
            .iter()
            .rev()
            .take(height)
            .rev()
            .cloned()
            .collect();
        if flash_lines.is_empty() {
            return screen;
        }
        let mut result = screen;
        while result.len() < height {
            result.push(String::new());
        }
        for (row, line) in flash_lines.iter().enumerate() {
            let flash_width = visible_width(line);
            if flash_width == 0 {
                continue;
            }
            result[row] = composite_line(
                &result[row],
                line,
                width.saturating_sub(flash_width),
                flash_width,
                width,
            );
        }
        result
    }

    // -------------------------------------------------------------------------
    // Kitty images
    // -------------------------------------------------------------------------

    /// Replace image transmissions the terminal already holds with placement-only lines.
    ///
    /// Returns the lines to paint and the deletion sequences for images evicted from the cache.
    fn prepare_kitty_screen(&mut self, screen: &[String]) -> (Vec<String>, String) {
        let mut visible_image_ids: Vec<u64> = Vec::new();
        let mut lines = Vec::with_capacity(screen.len());
        for line in screen {
            let Some(placement) = get_kitty_image_placement(line) else {
                lines.push(line.clone());
                continue;
            };
            visible_image_ids.push(placement.image_id);
            let cached = self
                .uploaded_kitty_images
                .iter()
                .find(|(image_id, _)| *image_id == placement.image_id)
                .map(|(_, cached)| *cached);
            let next = CachedKittyImage {
                transmission_generation: placement.transmission_generation,
                transmission_bytes: placement.transmission_bytes,
                estimated_decoded_bytes: placement.estimated_decoded_bytes,
            };
            // Re-inserting moves the entry to the end, so eviction order stays least-recently-seen.
            if cached.is_some() {
                self.uploaded_kitty_images
                    .retain(|(image_id, _)| *image_id != placement.image_id);
            }
            self.uploaded_kitty_images.push((placement.image_id, next));
            lines.push(
                if cached.is_some_and(|cached| {
                    cached.transmission_generation == placement.transmission_generation
                }) {
                    placement.replacement_line
                } else {
                    line.clone()
                },
            );
        }

        let mut cached_offscreen_count = 0usize;
        let mut cached_offscreen_transmission_bytes = 0usize;
        let mut cached_offscreen_decoded_bytes = 0u64;
        for (image_id, cached) in &self.uploaded_kitty_images {
            if visible_image_ids.contains(image_id) {
                continue;
            }
            cached_offscreen_count += 1;
            cached_offscreen_transmission_bytes += cached.transmission_bytes;
            cached_offscreen_decoded_bytes += cached.estimated_decoded_bytes;
        }

        let mut evicted_image_deletion = String::new();
        let mut index = 0;
        while index < self.uploaded_kitty_images.len() {
            if cached_offscreen_count <= MAX_CACHED_OFFSCREEN_KITTY_IMAGES
                && cached_offscreen_transmission_bytes
                    <= MAX_CACHED_OFFSCREEN_KITTY_TRANSMISSION_BYTES
                && cached_offscreen_decoded_bytes <= MAX_CACHED_OFFSCREEN_KITTY_DECODED_BYTES
            {
                break;
            }
            let (image_id, cached) = self.uploaded_kitty_images[index];
            if visible_image_ids.contains(&image_id) {
                index += 1;
                continue;
            }
            evicted_image_deletion.push_str(&delete_kitty_image(image_id));
            self.uploaded_kitty_images.remove(index);
            cached_offscreen_count -= 1;
            cached_offscreen_transmission_bytes -= cached.transmission_bytes;
            cached_offscreen_decoded_bytes -= cached.estimated_decoded_bytes;
        }
        (lines, evicted_image_deletion)
    }

    // -------------------------------------------------------------------------
    // Selection
    // -------------------------------------------------------------------------

    fn clear_text_selection(&mut self) {
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.selection_anchor = None;
        self.selection_focus = None;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_initial_range = None;
        self.pressed_url = None;
        self.selection_dragged = false;
    }

    fn reset_text_selection(&mut self) {
        self.clear_text_selection();
        self.last_click = None;
    }

    fn has_active_selection(&self) -> bool {
        self.get_active_selection_text().is_some()
    }

    fn get_scroll_selection_point(
        &self,
        scroll_view: &SharedComponent,
        x: isize,
        y: isize,
    ) -> Option<SelectionPoint> {
        let layout = self.current_layout.as_ref()?;
        let box_ = get_scroll_view_box(layout, scroll_view)?;
        if box_.rect.height == 0 || box_.clip.height == 0 {
            return None;
        }
        let (_, rows) = self.terminal_size();
        let visible_top = box_.rect.y.max(box_.clip.y).max(0);
        let visible_bottom = ((rows - 1) as isize)
            .min(box_.rect.y + box_.rect.height as isize - 1)
            .min(box_.clip.y + box_.clip.height as isize - 1);
        if visible_bottom < visible_top {
            return None;
        }
        let pointer_row = visible_top.max(visible_bottom.min(y));
        let content_len: usize = box_
            .scroll_content_lines
            .as_ref()
            .map(|lines| lines.len())
            .unwrap_or(1);
        let max_content_row = content_len.saturating_sub(1) as isize;
        let scroll_top = scroll_top_of(scroll_view) as isize;
        Some(SelectionPoint {
            row: (scroll_top + pointer_row - box_.rect.y).clamp(0, max_content_row) as usize,
            col: (x - box_.rect.x).clamp(0, box_.rect.width as isize - 1) as usize,
            scroll_view: Some(Rc::clone(scroll_view)),
            boundary: false,
        })
    }

    /// The terminal size as of the last frame or input.
    fn terminal_size(&self) -> (usize, usize) {
        (self.columns.max(1), self.rows.max(1))
    }

    fn get_selection_point(
        &self,
        event: SgrMouseEvent,
        scroll_view: Option<&SharedComponent>,
    ) -> SelectionPoint {
        if let Some(scroll_view) = scroll_view {
            if let Some(point) = self.get_scroll_selection_point(scroll_view, event.x, event.y) {
                return point;
            }
        }
        let (columns, rows) = self.terminal_size();
        SelectionPoint {
            row: event.y.clamp(0, rows as isize - 1) as usize,
            col: event.x.clamp(0, columns as isize - 1) as usize,
            scroll_view: None,
            boundary: false,
        }
    }

    fn get_selection_source_line(&self, point: &SelectionPoint) -> String {
        if let Some(line) = self.position_matches(point) {
            return line;
        }
        self.previous_screen
            .get(point.row)
            .cloned()
            .unwrap_or_default()
    }

    fn get_word_selection(&self, point: &SelectionPoint) -> Option<SelectionRange> {
        let line = strip_terminal_sequences(&self.get_selection_source_line(point));
        let segments = word_segments(&line);
        let clicked = segments
            .iter()
            .position(|segment| point.col >= segment.start && point.col < segment.end)?;

        let can_join = |left: &WordSegment, right: &WordSegment| {
            left.selectable && right.selectable && (left.joiner || right.joiner)
        };
        let mut selection_start = segments[clicked].start;
        let mut selection_end = segments[clicked].end;
        let mut index = clicked;
        while index > 0 && can_join(&segments[index - 1], &segments[index]) {
            selection_start = segments[index - 1].start;
            index -= 1;
        }
        let mut index = clicked;
        while index + 1 < segments.len() && can_join(&segments[index], &segments[index + 1]) {
            selection_end = segments[index + 1].end;
            index += 1;
        }
        Some(SelectionRange {
            start: SelectionPoint {
                col: selection_start,
                ..point.clone()
            },
            end: SelectionPoint {
                col: selection_end,
                boundary: true,
                ..point.clone()
            },
        })
    }

    fn get_line_selection(&self, point: &SelectionPoint) -> SelectionRange {
        SelectionRange {
            start: SelectionPoint {
                col: 0,
                ..point.clone()
            },
            end: SelectionPoint {
                col: visible_width(&self.get_selection_source_line(point)),
                boundary: true,
                ..point.clone()
            },
        }
    }

    fn update_selection_focus(&mut self, point: SelectionPoint) {
        let Some(initial) = self
            .selection_initial_range
            .clone()
            .filter(|_| self.selection_granularity != SelectionGranularity::Character)
        else {
            self.selection_focus = Some(point);
            return;
        };
        let range = if self.selection_granularity == SelectionGranularity::Word {
            self.get_word_selection(&point)
        } else {
            Some(self.get_line_selection(&point))
        };
        let Some(range) = range else {
            return;
        };
        let target_before_initial = range.start.row < initial.start.row
            || (range.start.row == initial.start.row && range.start.col < initial.start.col);
        if target_before_initial {
            self.selection_anchor = Some(initial.end);
            self.selection_focus = Some(range.start);
        } else {
            self.selection_anchor = Some(initial.start);
            self.selection_focus = Some(range.end);
        }
    }

    fn get_click_count(&mut self, point: &SelectionPoint, word: Option<&SelectionRange>) -> usize {
        let now = self.now_ms;
        let previous = self.last_click.clone();
        let count = match (word, &previous) {
            (Some(word), Some(previous))
                if now.saturating_sub(previous.timestamp) <= DOUBLE_CLICK_INTERVAL_MS
                    && previous.row == point.row
                    && same_scroll_view(&previous.scroll_view, &point.scroll_view)
                    && previous.word_start == word.start.col
                    && previous.word_end == word.end.col =>
            {
                (previous.count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = word.map(|word| ClickTarget {
            timestamp: now,
            count,
            row: point.row,
            scroll_view: point.scroll_view.clone(),
            word_start: word.start.col,
            word_end: word.end.col,
        });
        count
    }

    fn update_selection_auto_scroll(&mut self, event: SgrMouseEvent) {
        let Some(scroll_view) = self
            .selection_anchor
            .as_ref()
            .and_then(|anchor| anchor.scroll_view.clone())
        else {
            self.stop_selection_auto_scroll();
            return;
        };
        let Some(layout) = self.current_layout.as_ref() else {
            self.stop_selection_auto_scroll();
            return;
        };
        let Some(box_) = get_scroll_view_box(layout, &scroll_view) else {
            self.stop_selection_auto_scroll();
            return;
        };
        if box_.rect.height == 0 || box_.clip.height == 0 {
            self.stop_selection_auto_scroll();
            return;
        }
        let (_, rows) = self.terminal_size();
        let visible_top = box_.rect.y.max(box_.clip.y).max(0);
        let visible_bottom = ((rows - 1) as isize)
            .min(box_.rect.y + box_.rect.height as isize - 1)
            .min(box_.clip.y + box_.clip.height as isize - 1);
        self.selection_drag_pointer = Some((event.x, event.y));
        self.selection_auto_scroll_direction = if event.y <= visible_top {
            -1
        } else if event.y >= visible_bottom {
            1
        } else {
            0
        };
    }

    /// One step of drag auto-scroll, as the original's 50 ms interval performs.
    fn auto_scroll_selection(&mut self, base: &TuiBase<AltScreen>) -> bool {
        let (Some(scroll_view), Some(pointer), direction) = (
            self.selection_anchor
                .as_ref()
                .and_then(|anchor| anchor.scroll_view.clone()),
            self.selection_drag_pointer,
            self.selection_auto_scroll_direction,
        ) else {
            self.stop_selection_auto_scroll();
            return false;
        };
        if direction == 0 {
            self.stop_selection_auto_scroll();
            return false;
        }
        let remaining = scroll_by_view(&scroll_view, direction as f64);
        if remaining == direction as f64 {
            self.stop_selection_auto_scroll();
            return false;
        }
        if let Some(point) = self.get_scroll_selection_point(&scroll_view, pointer.0, pointer.1) {
            self.update_selection_focus(point);
        }
        // Selection is painted onto the screen after layout, so it needs no new component output.
        base.request_view_render();
        true
    }

    fn stop_selection_auto_scroll(&mut self) {
        self.selection_auto_scroll_direction = 0;
        self.selection_drag_pointer = None;
    }

    fn handle_selection_mouse_event(&mut self, event: SgrMouseEvent) {
        let button = event.button & 3;
        if button != 0 && !(event.release && button == 3) {
            return;
        }
        let anchor_scroll_view = self
            .selection_anchor
            .as_ref()
            .and_then(|anchor| anchor.scroll_view.clone());
        let point = self.get_selection_point(event, anchor_scroll_view.as_ref());
        if event.release {
            if !self.selection_press_active {
                return;
            }
            self.selection_press_active = false;
            self.stop_selection_auto_scroll();
            let Some(anchor) = self.selection_anchor.clone() else {
                return;
            };
            self.update_selection_focus(point.clone());
            let is_click = !self.selection_dragged
                && same_scroll_view(&anchor.scroll_view, &point.scroll_view)
                && anchor.row == point.row
                && anchor.col == point.col;
            let clicked_url = if is_click {
                self.pressed_url.clone()
            } else {
                None
            };
            self.pressed_url = None;
            if let Some(url) = clicked_url {
                if let Some(open_url) = self.open_url.clone() {
                    self.selection_anchor = None;
                    self.selection_focus = None;
                    open_url(&url);
                    if let Some(base) = self.self_ref.upgrade() {
                        base.borrow().request_render(false);
                    }
                    return;
                }
            }
            if is_click {
                let click_count = self.last_click.as_ref().map(|click| click.count);
                let click_event = self.create_mouse_event(
                    MouseEventType::Click,
                    event.button,
                    event.x,
                    event.y,
                    None,
                    click_count,
                );
                let dispatched = self.dispatch_mouse_click_to_targets(click_event);
                if let Some(changed) = dispatched {
                    self.clear_text_selection();
                    if changed {
                        if let Some(base) = self.self_ref.upgrade() {
                            base.borrow().request_render(false);
                        }
                    }
                    return;
                }
            }
            if self.copy_on_select {
                if let Some(base) = self.self_ref.upgrade() {
                    self.copy_active_selection_to_clipboard(&base.borrow());
                }
            }
            if let Some(base) = self.self_ref.upgrade() {
                base.borrow().request_render(false);
            }
            return;
        }
        if (event.button & 32) != 0 {
            if !self.selection_press_active || self.selection_anchor.is_none() {
                return;
            }
            self.selection_dragged = true;
            self.last_click = None;
            self.pressed_url = None;
            self.update_selection_focus(point);
            self.update_selection_auto_scroll(event);
            if let Some(base) = self.self_ref.upgrade() {
                base.borrow().request_render(false);
            }
            return;
        }
        self.stop_selection_auto_scroll();
        self.selection_press_active = true;
        let foreign_overlay = self
            .self_ref
            .upgrade()
            .is_some_and(|base| base.borrow().has_overlay());
        let scroll_view = if !foreign_overlay && self.current_layout.is_some() {
            self.current_layout
                .as_ref()
                .map(|layout| get_scroll_views_at(layout, event.x, event.y))
                .and_then(|views| views.into_iter().next())
        } else {
            None
        };
        let anchor = self.get_selection_point(event, scroll_view.as_ref());
        let word = self.get_word_selection(&anchor);
        let click_count = self.get_click_count(&anchor, word.as_ref());
        let range = match click_count {
            2 => word,
            3 => Some(self.get_line_selection(&anchor)),
            _ => None,
        };
        self.selection_granularity = match (range.is_some(), click_count) {
            (true, 2) => SelectionGranularity::Word,
            (true, _) => SelectionGranularity::Line,
            _ => SelectionGranularity::Character,
        };
        self.selection_anchor = Some(
            range
                .as_ref()
                .map(|range| range.start.clone())
                .unwrap_or(anchor.clone()),
        );
        self.selection_focus = Some(
            range
                .as_ref()
                .map(|range| range.end.clone())
                .unwrap_or(anchor),
        );
        self.selection_initial_range = range;
        self.selection_dragged = false;
        self.pressed_url = if self.selection_initial_range.is_some() {
            None
        } else {
            let (columns, rows) = self.terminal_size();
            let row = event.y.clamp(0, rows as isize - 1) as usize;
            let col = event.x.clamp(0, columns as isize - 1) as usize;
            self.previous_screen
                .get(row)
                .and_then(|line| get_osc8_link_at_column(line, col))
        };
        if let Some(base) = self.self_ref.upgrade() {
            base.borrow().request_render(false);
        }
    }

    fn get_selection_bounds(&self) -> Option<SelectionRange> {
        let anchor = self.selection_anchor.as_ref()?;
        let focus = self.selection_focus.as_ref()?;
        if !same_scroll_view(&anchor.scroll_view, &focus.scroll_view) {
            return None;
        }
        if anchor.row == focus.row && anchor.col == focus.col {
            return None;
        }
        let anchor_before_focus =
            anchor.row < focus.row || (anchor.row == focus.row && anchor.col < focus.col);
        Some(if anchor_before_focus {
            SelectionRange {
                start: anchor.clone(),
                end: focus.clone(),
            }
        } else {
            SelectionRange {
                start: focus.clone(),
                end: anchor.clone(),
            }
        })
    }

    /// The column range a selection covers on one line, clamped to the caller's window.
    ///
    /// `row` is in the same coordinate system as the selection: content rows when copying text,
    /// screen rows when painting.
    fn get_selection_columns(
        &self,
        line: &str,
        row: isize,
        selection: &ScreenSelection,
        min_column: isize,
        max_column: isize,
    ) -> (isize, isize) {
        let line_width = visible_width(line) as isize;
        let mut start = min_column.max(0);
        let mut end = line_width.min(max_column);
        // A grapheme can be two cells wide, so the boundary snaps to the cluster the column is in.
        let cluster_start = |col: usize| {
            get_grapheme_cell_range(line, col)
                .map(|range| range.0 as isize)
                .unwrap_or((col as isize).min(line_width))
        };
        if row == selection.start.row {
            start = cluster_start(selection.start.col.max(0) as usize);
        }
        if row == selection.end.row {
            end = if selection.end.boundary {
                selection.end.col.min(line_width)
            } else {
                get_grapheme_cell_range(line, selection.end.col.max(0) as usize)
                    .map(|range| range.1 as isize)
                    .unwrap_or((selection.end.col + 1).min(line_width))
            };
        }
        (min_column.max(start), max_column.min(end))
    }

    fn get_active_selection_text(&self) -> Option<String> {
        let selection = self.get_selection_bounds()?;
        let source_lines: Vec<String> = match &selection.start.scroll_view {
            Some(scroll_view) => {
                let layout = self.current_layout.as_ref()?;
                get_scroll_view_box(layout, scroll_view)?
                    .scroll_content_lines
                    .as_ref()?
                    .to_flat()
            }
            None => self.previous_screen.clone(),
        };
        let content_selection = ScreenSelection {
            start: ScreenSelectionPoint {
                row: selection.start.row as isize,
                col: selection.start.col as isize,
                boundary: selection.start.boundary,
            },
            end: ScreenSelectionPoint {
                row: selection.end.row as isize,
                col: selection.end.col as isize,
                boundary: selection.end.boundary,
            },
        };
        let mut lines = Vec::new();
        for row in selection.start.row..=selection.end.row {
            let line = source_lines.get(row).cloned().unwrap_or_default();
            let (start, end) = self.get_selection_columns(
                &line,
                row as isize,
                &content_selection,
                0,
                visible_width(&line) as isize,
            );
            let width = (end - start).max(0) as usize;
            lines.push(
                strip_terminal_sequences(&slice_by_column(
                    &line,
                    start.max(0) as usize,
                    width,
                    true,
                ))
                .trim_end()
                .to_string(),
            );
        }
        let text = lines.join("\n");
        if text.is_empty() { None } else { Some(text) }
    }

    fn copy_active_selection_to_clipboard(&mut self, base: &TuiBase<AltScreen>) -> bool {
        let Some(text) = self.get_active_selection_text() else {
            return false;
        };
        match self.copy_selection.clone() {
            Some(copy) => {
                let result = copy(&text);
                let ok = result.is_ok();
                let message = match result {
                    Ok(()) => "Copied!".to_string(),
                    Err(message) if message.is_empty() => "Copy failed".to_string(),
                    Err(message) => message,
                };
                let now = self.now_ms;
                if ok {
                    self.flashes.flash_default(message, now);
                } else {
                    self.flashes
                        .flash(message, COPY_ERROR_FLASH_DURATION_MS, now);
                }
                base.request_render(false);
                ok
            }
            None => {
                base.write(&format!(
                    "\x1b]52;c;{}\x07",
                    crate::base64::base64_encode(text.as_bytes())
                ));
                let now = self.now_ms;
                self.flashes.flash_default("Copied!", now);
                base.request_render(false);
                true
            }
        }
    }

    fn apply_selection_highlight(text: &str) -> String {
        let mut result = String::from("\x1b[7m");
        let mut index = 0usize;
        while index < text.len() {
            let Some(ansi) = extract_ansi_code(text, index) else {
                let Some(ch) = text[index..].chars().next() else {
                    break;
                };
                result.push(ch);
                index += ch.len_utf8();
                continue;
            };
            result.push_str(ansi.code);
            if ansi.code.ends_with('m') {
                result.push_str("\x1b[7m");
            }
            index += ansi.len;
        }
        result.push_str("\x1b[27m");
        result
    }

    fn apply_selection(&self, screen: Vec<String>, layout: Option<&LayoutFrame>) -> Vec<String> {
        let Some(selection) = self.get_selection_bounds() else {
            return screen;
        };
        let mut screen_selection = ScreenSelection {
            start: ScreenSelectionPoint {
                row: selection.start.row as isize,
                col: selection.start.col as isize,
                boundary: selection.start.boundary,
            },
            end: ScreenSelectionPoint {
                row: selection.end.row as isize,
                col: selection.end.col as isize,
                boundary: selection.end.boundary,
            },
        };
        let mut min_row = 0isize;
        let mut max_row = screen.len() as isize - 1;
        let (columns, _) = self.terminal_size();
        let mut min_column = 0isize;
        let mut max_column = columns as isize;
        if let Some(scroll_view) = selection.start.scroll_view.as_ref() {
            let Some(layout) = layout else {
                return screen;
            };
            let Some(box_) = get_scroll_view_box(layout, scroll_view) else {
                return screen;
            };
            min_row = box_.rect.y.max(box_.clip.y).max(0);
            max_row = (screen.len() as isize - 1)
                .min(box_.rect.y + box_.rect.height as isize - 1)
                .min(box_.clip.y + box_.clip.height as isize - 1);
            min_column = box_.rect.x.max(box_.clip.x).max(0);
            max_column = (columns as isize)
                .min(box_.rect.x + box_.rect.width as isize)
                .min(box_.clip.x + box_.clip.width as isize);
            let scroll_top = scroll_top_of(scroll_view) as isize;
            screen_selection = ScreenSelection {
                start: ScreenSelectionPoint {
                    row: box_.rect.y + selection.start.row as isize - scroll_top,
                    col: box_.rect.x + selection.start.col as isize,
                    boundary: selection.start.boundary,
                },
                end: ScreenSelectionPoint {
                    row: box_.rect.y + selection.end.row as isize - scroll_top,
                    col: box_.rect.x + selection.end.col as isize,
                    boundary: selection.end.boundary,
                },
            };
        }
        screen
            .into_iter()
            .enumerate()
            .map(|(row, line)| {
                let row = row as isize;
                if row < min_row
                    || row > max_row
                    || row < screen_selection.start.row.max(0)
                    || row > screen_selection.end.row
                    || is_image_line(&line)
                {
                    return line;
                }
                let line_width = visible_width(&line) as isize;
                let (start, end) = self.get_selection_columns(
                    &line,
                    row,
                    &screen_selection,
                    min_column,
                    max_column,
                );
                if end <= start {
                    return line;
                }
                let before = slice_by_column(&line, 0, start.max(0) as usize, true);
                let selected =
                    slice_by_column(&line, start.max(0) as usize, (end - start) as usize, true);
                let after = slice_by_column(
                    &line,
                    end.max(0) as usize,
                    (line_width - end).max(0) as usize,
                    true,
                );
                format!(
                    "{before}{}{after}",
                    Self::apply_selection_highlight(&selected)
                )
            })
            .collect()
    }

    // -------------------------------------------------------------------------
    // Mouse
    // -------------------------------------------------------------------------

    fn handle_mouse_event(&mut self, raw: SgrMouseEvent) {
        let is_motion = (raw.button & 32) != 0;
        let event_type = if raw.release {
            MouseEventType::Release
        } else if is_motion {
            if decode_mouse_button(raw.button) == MouseButton::None {
                MouseEventType::Move
            } else {
                MouseEventType::Drag
            }
        } else {
            MouseEventType::Press
        };
        let event = self.create_mouse_event(event_type, raw.button, raw.x, raw.y, None, None);

        if self.mouse_capture.is_some() || self.mouse_press_target.is_some() {
            let target = self
                .mouse_capture
                .clone()
                .or_else(|| self.mouse_press_target.clone());
            let Some(target) = target else {
                return;
            };
            if self
                .mouse_press_point
                .is_some_and(|point| point != (raw.x, raw.y))
            {
                self.mouse_press_moved = true;
                self.last_component_click = None;
            }
            let result = target.component.borrow_mut().handle_mouse(event.retarget(
                event.screen_x - target.bounds.x,
                event.screen_y - target.bounds.y,
                target.bounds.width,
                target.bounds.height,
            ));
            let mut render = mouse_result_needs_render(event_type, result);
            if raw.release {
                if !self.mouse_press_moved
                    && self.mouse_press_point == Some((raw.x, raw.y))
                    && self.mouse_press_point.is_some()
                {
                    let click_count =
                        self.get_component_click_count(&target.component, raw.x, raw.y);
                    let click_event = self.create_mouse_event(
                        MouseEventType::Click,
                        raw.button,
                        raw.x,
                        raw.y,
                        None,
                        Some(click_count),
                    );
                    let click_result = target.component.borrow_mut().handle_mouse(click_event);
                    render =
                        mouse_result_needs_render(MouseEventType::Click, click_result) || render;
                    self.apply_mouse_result(&target, click_result);
                }
                self.clear_component_mouse_gesture();
            }
            if render {
                if let Some(base) = self.self_ref.upgrade() {
                    base.borrow().request_render(false);
                }
            }
            return;
        }

        if self.handle_search_mouse_event(raw) {
            return;
        }

        let overlay_hit = self
            .self_ref
            .upgrade()
            .and_then(|base| base.borrow().overlay_component_at(raw.x, raw.y));
        if overlay_hit.is_none() {
            if self.handle_scroll_to_end_indicator_mouse_event(raw) {
                return;
            }
            let scrollbar_handled = self.handle_scrollbar_mouse_event(raw);
            if self.scrollbar_drag.is_none() {
                self.update_scrollbar_hover(raw.x, raw.y);
            }
            if scrollbar_handled {
                return;
            }
        } else {
            self.stop_scrollbar_hover();
        }

        let result = if overlay_hit.is_some() {
            self.dispatch_mouse_to_overlay(event)
        } else {
            self.dispatch_mouse_to_layout(event)
        };
        if let Some((result, target)) = result {
            let render = mouse_result_needs_render(event_type, result);
            self.apply_mouse_result(&target, result);
            if event_type == MouseEventType::Press {
                self.clear_text_selection();
                self.mouse_press_target = Some(target);
                self.mouse_press_point = Some((raw.x, raw.y));
                self.mouse_press_moved = false;
            }
            if render {
                if let Some(base) = self.self_ref.upgrade() {
                    base.borrow().request_render(false);
                }
            }
            return;
        }
        // A right click with nothing under it asks the host to paste, before selection runs.
        if self.handle_right_click_paste(raw) {
            return;
        }
        self.handle_selection_mouse_event(raw);
    }

    /// Forward an unmodified secondary-button press to the host's paste handler.
    ///
    /// Ported from `handleRightClickPaste`. Four conditions must all hold: a handler is
    /// registered, the platform is Windows, the terminal does not paste on its own, and this is an
    /// unmodified (`button & 3 == 2` is the secondary button) press rather than a release.
    /// Returns whether the event was consumed, which is what the original's call site tests.
    fn handle_right_click_paste(&self, event: SgrMouseEvent) -> bool {
        let Some(handler) = self.on_right_click_paste.as_ref() else {
            return false;
        };
        if self.platform != "win32" {
            return false;
        }
        if terminal_pastes_on_right_click(self.term_program.as_deref()) {
            return false;
        }
        // `event.button !== 2`: the secondary button with no modifier bits, and not a release.
        // The parse already strips the motion bit into `release`, so the plain comparison here is
        // the original's `event.button !== 2`.
        if event.release || event.button != 2 {
            return false;
        }
        handler();
        true
    }

    fn clear_component_mouse_gesture(&mut self) {
        self.mouse_capture = None;
        self.mouse_press_target = None;
        self.mouse_press_point = None;
        self.mouse_press_moved = false;
    }

    /// Apply the focus and capture a component asked for, mirroring `applyMouseDispatchResult`.
    ///
    /// The original stores the whole dispatch target on `capture`, so every later drag and release
    /// addresses the component that asked to own the gesture. The port keeps the same target but
    /// builds it from the component's rendered bounds, which is what `handle_mouse` was retargeted
    /// with, so a drag keeps landing in the same coordinates.
    fn apply_mouse_result(&mut self, target: &MouseTarget, result: MouseResult) {
        if result.focus {
            if let Some(base) = self.self_ref.upgrade() {
                base.borrow().set_focus(Some(Rc::clone(&target.component)));
            }
        }
        if result.capture {
            self.mouse_capture = Some(MouseTarget {
                component: Rc::clone(&target.component),
                bounds: target.bounds,
            });
        }
    }

    fn get_component_click_count(&mut self, target: &SharedComponent, x: isize, y: isize) -> usize {
        let now = self.now_ms;
        let previous = self.last_component_click.as_ref();
        let count = match previous {
            Some(previous)
                if now.saturating_sub(previous.timestamp) <= DOUBLE_CLICK_INTERVAL_MS
                    && Rc::ptr_eq(&previous.component, target)
                    && previous.x == x
                    && previous.y == y =>
            {
                (previous.count % 3) + 1
            }
            _ => 1,
        };
        self.last_component_click = Some(ComponentClick {
            timestamp: now,
            count,
            component: Rc::clone(target),
            x,
            y,
        });
        count
    }

    fn create_mouse_event(
        &self,
        event_type: MouseEventType,
        button: u16,
        x: isize,
        y: isize,
        wheel_delta: Option<isize>,
        click_count: Option<usize>,
    ) -> MouseEvent {
        let (columns, rows) = self.terminal_size();
        MouseEvent {
            kind: event_type,
            button: if event_type == MouseEventType::Wheel {
                MouseButton::None
            } else {
                decode_mouse_button(button)
            },
            x,
            y,
            screen_x: x,
            screen_y: y,
            width: columns,
            height: rows,
            shift: (button & 4) != 0,
            alt: (button & 8) != 0,
            ctrl: (button & 16) != 0,
            wheel_delta,
            click_count,
        }
    }

    /// Dispatch to the boxes under the pointer, innermost last-painted first.
    fn dispatch_mouse_to_layout(
        &mut self,
        event: MouseEvent,
    ) -> Option<(MouseResult, MouseTarget)> {
        let layout = self.current_layout.as_ref()?;
        let boxes = boxes_at(layout, event.screen_x, event.screen_y);
        let mut visited: Vec<SharedComponent> = Vec::new();
        for box_ in boxes {
            if visited.iter().any(|seen| Rc::ptr_eq(seen, &box_.component)) {
                continue;
            }
            // The original skips a box whose `handleMouse` is `Container.prototype.handleMouse`:
            // a plain container or a scroll view only forwards, and its children have their own
            // boxes, so dispatching here too would deliver the event twice. In Rust every container
            // is either a bare `Container` (a downcast, since nothing extends it) or a stack or
            // scroll view (a layout node).
            if is_forwarding_container(&box_.component) {
                continue;
            }
            visited.push(Rc::clone(&box_.component));
            let local = event.retarget(
                event.screen_x - box_.rect.x,
                event.screen_y - box_.rect.y,
                box_.rect.width,
                box_.rect.height,
            );
            let result = box_.component.borrow_mut().handle_mouse(local);
            if result.handled {
                return Some((
                    result,
                    MouseTarget {
                        component: Rc::clone(&box_.component),
                        bounds: crate::component::Bounds {
                            x: box_.rect.x,
                            y: box_.rect.y,
                            width: box_.rect.width,
                            height: box_.rect.height,
                        },
                    },
                ));
            }
        }
        None
    }

    /// Dispatch to the topmost overlay under the pointer, retargeted at its rendered bounds.
    ///
    /// The original does this in `dispatchMouseToOverlay`, which translates the event by the
    /// overlay's row and column before the component sees it.
    fn dispatch_mouse_to_overlay(&self, event: MouseEvent) -> Option<(MouseResult, MouseTarget)> {
        let base = self.self_ref.upgrade()?;
        let (component, bounds) = {
            let base = base.borrow();
            let component = base.overlay_component_at(event.screen_x, event.screen_y)?;
            let bounds = base.overlay_bounds(&component)?;
            (component, bounds)
        };
        let local = event.retarget(
            event.screen_x - bounds.x,
            event.screen_y - bounds.y,
            bounds.width,
            bounds.height,
        );
        let result = component.borrow_mut().handle_mouse(local);
        Some((result, MouseTarget { component, bounds }))
    }

    fn dispatch_mouse_click_to_targets(&mut self, event: MouseEvent) -> Option<bool> {
        if let Some(target) = self
            .mouse_capture
            .clone()
            .or_else(|| self.mouse_press_target.clone())
        {
            let result = target.component.borrow_mut().handle_mouse(event.retarget(
                event.screen_x - target.bounds.x,
                event.screen_y - target.bounds.y,
                target.bounds.width,
                target.bounds.height,
            ));
            return Some(mouse_result_needs_render(MouseEventType::Click, result));
        }
        if let Some((result, _)) = self.dispatch_mouse_to_overlay(event) {
            return Some(mouse_result_needs_render(MouseEventType::Click, result));
        }
        self.dispatch_mouse_to_layout(event)
            .map(|(result, _)| mouse_result_needs_render(MouseEventType::Click, result))
    }

    /// Move the wheel delta through the scroll views under the pointer, then the primary view.
    fn route_wheel(&mut self, event: WheelEvent, delta: f64, base: &TuiBase<AltScreen>) {
        let mut remaining = delta;
        let mut seen: Vec<SharedComponent> = Vec::new();
        let scroll_views = self
            .current_layout
            .as_ref()
            .map(|layout| get_scroll_views_at(layout, event.x, event.y))
            .unwrap_or_default();
        for scroll_view in scroll_views {
            seen.push(Rc::clone(&scroll_view));
            remaining = scroll_by_view(&scroll_view, remaining);
            if remaining == 0.0 || overscroll_of(&scroll_view) == ScrollOverscroll::Contain {
                break;
            }
        }
        let primary = self.primary_scroll_view();
        if remaining != 0.0 && !seen.iter().any(|view| Rc::ptr_eq(view, &primary)) {
            scroll_by_view(&primary, remaining);
        }
        self.update_scrollbar_hover(event.x, event.y);
        // Scrolling moves the viewport only. Reusing the previous component output keeps a wheel
        // frame O(viewport); re-rendering a long transcript on every wheel event saturated a core.
        base.request_view_render();
    }

    fn handle_scroll_to_end_indicator_mouse_event(&mut self, event: SgrMouseEvent) -> bool {
        let Some(rect) = self.scroll_to_end_indicator_rect else {
            return false;
        };
        if event.release
            || (event.button & 32) != 0
            || (event.button & 3) != 0
            || event.y != rect.row
            || event.x < rect.column
            || event.x >= rect.column + rect.width as isize
        {
            return false;
        }
        if let Some(base) = self.self_ref.upgrade() {
            self.scroll_to_bottom(&base.borrow());
        }
        true
    }

    fn get_scrollbar_target_at(
        &self,
        x: isize,
        y: isize,
        include_hidden_auto: bool,
    ) -> Option<ScrollbarTarget> {
        let base = self.self_ref.upgrade()?;
        if base.borrow().has_overlay() {
            return None;
        }
        let layout = self.current_layout.as_ref()?;
        for scroll_view in get_scroll_views_at(layout, x, y) {
            let Some(box_) = get_scroll_view_box(layout, &scroll_view) else {
                continue;
            };
            let Some(geometry) = get_scrollbar_geometry(box_, include_hidden_auto) else {
                continue;
            };
            if x == geometry.column
                && y >= geometry.track_top
                && y < geometry.track_top + geometry.track_height as isize
            {
                return Some(ScrollbarTarget {
                    scroll_view,
                    geometry,
                });
            }
        }
        None
    }

    fn set_scrollbar_hover(&mut self, scroll_view: Option<SharedComponent>) {
        let same = match (&self.scrollbar_hover, &scroll_view) {
            (None, None) => true,
            (Some(current), Some(next)) => Rc::ptr_eq(current, next),
            _ => false,
        };
        if same {
            return;
        }
        if let Some(previous) = self.scrollbar_hover.take() {
            set_scrollbar_active(&previous, false);
        }
        self.scrollbar_hover = scroll_view;
        if let Some(next) = self.scrollbar_hover.clone() {
            set_scrollbar_active(&next, true);
        }
    }

    fn update_scrollbar_hover(&mut self, x: isize, y: isize) {
        let target = self.get_scrollbar_target_at(x, y, true);
        self.set_scrollbar_hover(target.map(|target| target.scroll_view));
    }

    fn stop_scrollbar_hover(&mut self) {
        self.set_scrollbar_hover(None);
    }

    fn scroll_scrollbar_to_pointer(
        &self,
        scroll_view: &SharedComponent,
        geometry: crate::layout::ScrollbarGeometry,
        pointer_y: isize,
        grab_offset: isize,
    ) {
        let max_thumb_offset = geometry.track_height as isize - geometry.thumb_height as isize;
        let thumb_offset =
            (pointer_y - geometry.track_top - grab_offset).clamp(0, max_thumb_offset.max(0));
        let scroll_top = if max_thumb_offset <= 0 {
            0.0
        } else {
            (thumb_offset as f64 / max_thumb_offset as f64) * geometry.max_scroll_top as f64
        };
        scroll_to_view(scroll_view, scroll_top.round(), false);
    }

    fn handle_scrollbar_mouse_event(&mut self, event: SgrMouseEvent) -> bool {
        if let Some((scroll_view, grab_offset)) = self
            .scrollbar_drag
            .as_ref()
            .map(|drag| (Rc::clone(&drag.scroll_view), drag.grab_offset))
        {
            if event.release {
                self.stop_scrollbar_drag();
                return true;
            }
            let geometry = self.current_layout.as_ref().and_then(|layout| {
                get_scroll_view_box(layout, &scroll_view)
                    .and_then(|box_| get_scrollbar_geometry(box_, false))
            });
            if let Some(geometry) = geometry {
                self.scroll_scrollbar_to_pointer(&scroll_view, geometry, event.y, grab_offset);
            }
            return true;
        }

        if event.release || (event.button & 32) != 0 || (event.button & 3) != 0 {
            return false;
        }
        let Some(target) = self.get_scrollbar_target_at(event.x, event.y, false) else {
            return false;
        };
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.selection_anchor = None;
        self.selection_focus = None;
        self.selection_granularity = SelectionGranularity::Character;
        self.selection_initial_range = None;
        self.last_click = None;
        self.pressed_url = None;
        self.selection_dragged = false;
        self.set_scrollbar_hover(Some(Rc::clone(&target.scroll_view)));
        let on_thumb = event.y >= target.geometry.thumb_top
            && event.y < target.geometry.thumb_top + target.geometry.thumb_height as isize;
        let grab_offset = if on_thumb {
            event.y - target.geometry.thumb_top
        } else {
            target.geometry.thumb_height as isize / 2
        };
        if !on_thumb {
            self.scroll_scrollbar_to_pointer(
                &target.scroll_view,
                target.geometry,
                event.y,
                grab_offset,
            );
        }
        self.scrollbar_drag = Some(ScrollbarDrag {
            scroll_view: target.scroll_view,
            grab_offset,
        });
        if let Some(base) = self.self_ref.upgrade() {
            base.borrow().request_render(false);
        }
        true
    }

    fn stop_scrollbar_drag(&mut self) {
        self.scrollbar_drag = None;
    }

    // -------------------------------------------------------------------------
    // Input
    // -------------------------------------------------------------------------

    /// Whether a focused component or foreign overlay owns viewport keys.
    fn should_defer_viewport_input(&self, base: &TuiBase<AltScreen>) -> bool {
        if base
            .get_focused_component()
            .is_some_and(|component| component.borrow().captures_viewport_input())
        {
            return true;
        }
        base.is_overlay_focused()
            && !self
                .search_overlay
                .as_ref()
                .is_some_and(OverlayHandle::is_focused)
    }

    /// Handle one input sequence as viewport input; `true` consumes it.
    fn handle_viewport_input(&mut self, base: &TuiBase<AltScreen>, data: &str) -> bool {
        let (columns, rows) = Self::size(base);
        self.columns = columns;
        self.rows = rows;
        // The search anchor falls back to the viewport top, which the query callback reads; a scroll
        // since the last frame must be visible to it, so it is refreshed on every input.
        if let Some(state) = self.active_search.as_ref() {
            state.borrow_mut().scroll_top = scroll_top_of(&self.primary_scroll_view());
        }
        if data == FOCUS_OUT {
            let had_active_selection = self.selection_press_active;
            let had_non_empty_selection =
                had_active_selection && self.get_selection_bounds().is_some();
            self.selection_press_active = false;
            self.stop_selection_auto_scroll();
            self.stop_scrollbar_hover();
            if self.set_hovered_search_direction(None) {
                base.request_render(false);
            }
            self.stop_scrollbar_drag();
            self.pressed_url = None;
            self.selection_dragged = false;
            self.clear_component_mouse_gesture();
            self.last_component_click = None;
            if had_active_selection {
                self.selection_anchor = None;
                self.selection_focus = None;
                self.selection_granularity = SelectionGranularity::Character;
                self.selection_initial_range = None;
                if had_non_empty_selection {
                    base.request_render(false);
                }
            }
            self.last_click = None;
            return true;
        }
        if data == FOCUS_IN {
            return true;
        }

        let now_ms = self.now_ms as f64;
        if let Some(wheel) = parse_wheel_event(data) {
            let lines = self.wheel_scroll.next(wheel.direction, now_ms);
            // SGR mouse button codes use bit 3 (value 8) for the Alt modifier.
            let multiplier = if (wheel.button & 8) != 0 {
                ALT_WHEEL_SCROLL_MULTIPLIER
            } else {
                1
            };
            let delta = wheel.direction.sign() as f64 * (lines * multiplier) as f64;
            let event = self.create_mouse_event(
                MouseEventType::Wheel,
                wheel.button,
                wheel.x,
                wheel.y,
                Some(delta as isize),
                None,
            );
            self.handle_mouse_wheel(wheel, delta, event, base);
            return true;
        }
        if let Some(mouse) = parse_sgr_mouse_event(data) {
            self.handle_mouse_event(mouse);
            return true;
        }
        if is_mouse_sequence(data) {
            return true;
        }

        let keybindings = get_keybindings();
        let is_release = is_key_release(data);
        if keybindings.matches(data, "tui.altScreen.search") {
            if !is_release {
                self.toggle_search();
            }
            return true;
        }
        if self
            .search_overlay
            .as_ref()
            .is_some_and(OverlayHandle::is_focused)
        {
            if keybindings.matches(data, "tui.altScreen.searchNext") {
                if !is_release {
                    self.navigate_search(1, base);
                }
                return true;
            }
            if keybindings.matches(data, "tui.altScreen.searchPrevious") {
                if !is_release {
                    self.navigate_search(-1, base);
                }
                return true;
            }
            if keybindings.matches(data, "tui.altScreen.searchClose") {
                if !is_release {
                    self.close_search();
                }
                return true;
            }
        }
        if self.should_defer_viewport_input(base) {
            return false;
        }
        let viewport_height = viewport_height_of(&self.primary_scroll_view());
        let page = page_size(viewport_height) as f64;
        // A half page is half the viewport, not half a page: the page overlap is not subtracted here.
        let half_page = ((viewport_height / 2) as f64).max(1.0);
        if keybindings.matches(data, "tui.altScreen.pageUp") {
            if !is_release {
                self.scroll_by(-page, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.pageDown") {
            if !is_release {
                self.scroll_by(page, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.halfPageUp") {
            if !is_release {
                self.scroll_by(-half_page, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.halfPageDown") {
            if !is_release {
                self.scroll_by(half_page, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.lineUp") {
            if !is_release {
                self.scroll_by(-1.0, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.lineDown") {
            if !is_release {
                self.scroll_by(1.0, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.previousPrompt") {
            if !is_release {
                self.scroll_to_prompt(-1, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.nextPrompt") {
            if !is_release {
                self.scroll_to_prompt(1, base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.top") {
            if !is_release {
                self.scroll_to_top(base);
            }
            return true;
        }
        if keybindings.matches(data, "tui.altScreen.bottom") {
            if !is_release {
                self.scroll_to_bottom(base);
            }
            return true;
        }
        false
    }

    fn handle_mouse_wheel(
        &mut self,
        wheel: WheelEvent,
        delta: f64,
        event: MouseEvent,
        base: &TuiBase<AltScreen>,
    ) {
        if let Some((result, _)) = self.dispatch_mouse_to_overlay(event) {
            if mouse_result_needs_render(MouseEventType::Wheel, result) {
                base.request_render(false);
            }
            return;
        }
        if let Some((result, _)) = self.dispatch_mouse_to_layout(event) {
            if mouse_result_needs_render(MouseEventType::Wheel, result) {
                base.request_render(false);
            }
            return;
        }
        self.route_wheel(wheel, delta, base);
    }

    // -------------------------------------------------------------------------
    // Host clock
    // -------------------------------------------------------------------------

    fn tick(&mut self, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        let mut needs_render = false;
        let flash_deadline = self.flashes.next_deadline();
        if flash_deadline.is_some_and(|deadline| deadline <= now_ms) {
            needs_render = true;
        }
        self.flashes.tick(now_ms);
        let scroll_views = self
            .current_layout
            .as_ref()
            .map(collect_scroll_views)
            .unwrap_or_else(|| vec![self.primary_scroll_view()]);
        for scroll_view in scroll_views {
            let before = is_scrollbar_visible(&scroll_view);
            tick_scroll_view(&scroll_view, now_ms);
            if before != is_scrollbar_visible(&scroll_view) {
                needs_render = true;
            }
        }
        needs_render
    }

    fn next_deadline(&self) -> Option<u64> {
        let mut deadline = self.flashes.next_deadline();
        let scroll_views = self
            .current_layout
            .as_ref()
            .map(collect_scroll_views)
            .unwrap_or_default();
        for scroll_view in scroll_views {
            let next = scroll_view_deadline(&scroll_view);
            deadline = match (deadline, next) {
                (Some(current), Some(next)) => Some(current.min(next)),
                (current, next) => current.or(next),
            };
        }
        deadline
    }

    fn terminal_columns(&self) -> usize {
        self.columns
    }
}

/// Collect every scroll view reachable from a component tree, without laying it out.
fn collect_scroll_views_of(root: &SharedComponent) -> Vec<SharedComponent> {
    let mut views = Vec::new();
    fn visit(component: &SharedComponent, views: &mut Vec<SharedComponent>) {
        if with_scroll_view(component, |_| ()).is_some() {
            views.push(Rc::clone(component));
        }
        let node = component.borrow().layout_node();
        let Some(node) = node else {
            return;
        };
        if let crate::layout_node::LayoutNode::Scroll(scroll) = &node {
            visit(&scroll.component, views);
        }
        for entry in node.entries() {
            visit(&entry.component, views);
        }
    }
    visit(root, &mut views);
    views
}

/// Collect every scroll view box's component in a frame, outermost first.
fn collect_scroll_views(frame: &LayoutFrame) -> Vec<SharedComponent> {
    let mut views = Vec::new();
    frame.root.visit(&mut |box_: &LayoutBox| {
        if let Some(scroll_view) = &box_.scroll_view {
            views.push(Rc::clone(scroll_view));
        }
    });
    views
}

fn page_size(viewport_height: usize) -> usize {
    viewport_height.saturating_sub(PAGE_SCROLL_OVERLAP).max(1)
}

/// Whether a component only forwards mouse events to the children that get their own boxes.
///
/// Mirrors the original's `box.component.handleMouse === Container.prototype.handleMouse` test: the
/// bare `Container`, and every layout node that does not override the handler, forward rather than
/// handle.
fn is_forwarding_container(component: &SharedComponent) -> bool {
    let mut borrowed = component.borrow_mut();
    let is_bare_container = borrowed
        .as_any_mut()
        .downcast_mut::<crate::components::basic::Container>()
        .is_some();
    is_bare_container || borrowed.layout_node().is_some()
}

fn same_scroll_view(left: &Option<SharedComponent>, right: &Option<SharedComponent>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => Rc::ptr_eq(left, right),
        _ => false,
    }
}

fn scroll_top_of(view: &SharedComponent) -> usize {
    with_scroll_view(view, |view| view.scroll_top()).unwrap_or(0)
}

fn viewport_height_of(view: &SharedComponent) -> usize {
    with_scroll_view(view, |view| view.viewport_height()).unwrap_or(0)
}

fn is_following_end_of(view: &SharedComponent) -> bool {
    with_scroll_view(view, |view| view.is_following_end()).unwrap_or(false)
}

fn follow_end_of(view: &SharedComponent) -> bool {
    with_scroll_view(view, |view| view.follow_end()).unwrap_or(false)
}

fn overscroll_of(view: &SharedComponent) -> ScrollOverscroll {
    with_scroll_view(view, |view| view.overscroll).unwrap_or(ScrollOverscroll::Chain)
}

fn scroll_by_view(view: &SharedComponent, lines: f64) -> f64 {
    with_scroll_view(view, |view| view.scroll_by(lines)).unwrap_or(lines)
}

fn scroll_to_view(view: &SharedComponent, top: f64, disable_follow: bool) {
    with_scroll_view(view, |view| {
        view.scroll_to(top, ScrollToOptions { disable_follow })
    });
}

fn scroll_to_start(view: &SharedComponent) {
    with_scroll_view(view, ScrollView::scroll_to_start);
}

fn scroll_to_end(view: &SharedComponent) {
    with_scroll_view(view, ScrollView::scroll_to_end);
}

fn set_scrollbar_active(view: &SharedComponent, active: bool) {
    with_scroll_view(view, |view| view.set_scrollbar_active(active));
}

fn is_scrollbar_visible(view: &SharedComponent) -> bool {
    with_scroll_view(view, |view| view.is_scrollbar_visible()).unwrap_or(false)
}

fn tick_scroll_view(view: &SharedComponent, now_ms: u64) {
    with_scroll_view(view, |view| view.tick(now_ms));
}

fn scroll_view_deadline(view: &SharedComponent) -> Option<u64> {
    with_scroll_view(view, |view| view.next_deadline()).flatten()
}

fn set_search_result(state: &SearchState, index: i64, count: usize) {
    let Some(component) = state.component.as_ref() else {
        return;
    };
    let mut component = component.borrow_mut();
    if let Some(search) = component
        .as_any_mut()
        .downcast_mut::<AltScreenSearchComponent>()
    {
        search.set_result(index, count);
    }
}

fn decode_mouse_button(button: u16) -> MouseButton {
    match button & 3 {
        0 => MouseButton::Left,
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        _ => MouseButton::None,
    }
}

fn mouse_result_needs_render(event_type: MouseEventType, result: MouseResult) -> bool {
    result.changed
        || matches!(
            event_type,
            MouseEventType::Press
                | MouseEventType::Click
                | MouseEventType::Drag
                | MouseEventType::Wheel
        )
}
/// Whether a line starts with an OSC 133 prompt marker.
fn is_prompt_start(line: &str) -> bool {
    line.starts_with("\x1b]133;A\x07") || line.starts_with("\x1b]133;A\x1b\\")
}

/// One INTl-style word segment: a cell range, whether it can be selected, and whether it joins.
struct WordSegment {
    start: usize,
    end: usize,
    selectable: bool,
    joiner: bool,
}

/// Split a transcript line into the segments the word-selection rules join.
///
/// The original uses `Intl.Segmenter` with word granularity, which is UAX #29: `unicode_segmentation`
/// implements the same boundary rules, and a segment is word-like when it holds a letter or digit.
fn word_segments(line: &str) -> Vec<WordSegment> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    for segment in line.split_word_bounds() {
        let end = start + visible_width(segment);
        let joiner = TERMINAL_WORD_SELECTION_JOINERS.contains(&segment);
        segments.push(WordSegment {
            start,
            end,
            selectable: segment.chars().any(char::is_alphanumeric) || joiner,
            joiner,
        });
        start = end;
    }
    segments
}

/// Parse an SGR or legacy X10 wheel report.
fn parse_wheel_event(data: &str) -> Option<WheelEvent> {
    if let Some((button, x, y, _)) = parse_sgr_mouse_parts(data) {
        if (button & 64) == 0 {
            return None;
        }
        let direction = button & 3;
        if direction != 0 && direction != 1 {
            return None;
        }
        return Some(WheelEvent {
            direction: if direction == 0 {
                WheelDirection::Up
            } else {
                WheelDirection::Down
            },
            x,
            y,
            button,
        });
    }
    // The legacy X10 encoding puts a coordinate in one byte, offset by 33. Decoding those bytes as
    // `u8` rather than as code points matches the original for every coordinate below 96; above that
    // the byte is not ASCII and the sequence is not a well-formed report in either implementation.
    let bytes = data.as_bytes();
    if bytes.len() == 6 && data.starts_with("\x1b[M") {
        let button = (bytes[3].wrapping_sub(32)) as u16;
        if (button & 64) == 0 {
            return None;
        }
        let direction = button & 3;
        if direction != 0 && direction != 1 {
            return None;
        }
        return Some(WheelEvent {
            direction: if direction == 0 {
                WheelDirection::Up
            } else {
                WheelDirection::Down
            },
            x: bytes[4] as isize - 33,
            y: bytes[5] as isize - 33,
            button,
        });
    }
    None
}

/// Parse an SGR mouse report.
fn parse_sgr_mouse_event(data: &str) -> Option<SgrMouseEvent> {
    let (button, x, y, release) = parse_sgr_mouse_parts(data)?;
    Some(SgrMouseEvent {
        button,
        x,
        y,
        release,
    })
}

/// The shared `ESC [ < b ; x ; y (M|m)` parse: (button, x - 1, y - 1, release).
fn parse_sgr_mouse_parts(data: &str) -> Option<(u16, isize, isize, bool)> {
    let rest = data.strip_prefix("\x1b[<")?;
    let mut chars = rest.chars();
    let release = match chars.next_back()? {
        'm' => true,
        'M' => false,
        _ => return None,
    };
    let body = chars.as_str();
    let mut parts = body.split(';');
    let button = parse_digits(parts.next()?)?;
    let x = parse_digits(parts.next()?)?;
    let y = parse_digits(parts.next()?)?;
    if parts.next().is_some() || x == 0 || y == 0 {
        return None;
    }
    Some((
        u16::try_from(button).ok()?,
        (x - 1) as isize,
        (y - 1) as isize,
        release,
    ))
}

/// Parse a non-empty run of ASCII digits.
fn parse_digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Whether the input looks like a mouse report of either encoding.
fn is_mouse_sequence(data: &str) -> bool {
    parse_sgr_mouse_parts(data).is_some() || (data.len() == 6 && data.starts_with("\x1b[M"))
}

impl Screen for AltScreen {
    fn reset_render_state(&mut self) {
        self.previous_screen.clear();
        self.previous_screen_width = 0;
        self.previous_screen_height = 0;
        self.current_layout = None;
    }

    fn before_start(&mut self, base: &TuiBase<Self>) {
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.stop_scrollbar_hover();
        self.stop_scrollbar_drag();
        self.flashes.dispose();
        self.alt_screen_active = true;
        let capabilities = capabilities();
        self.image_protocol = capabilities.images;
        self.uploaded_kitty_images.clear();
        if capabilities.images == Some(ImageProtocol::Iterm2) {
            self.saved_capabilities = Some(capabilities);
            set_capabilities(TerminalCapabilities {
                images: None,
                ..capabilities
            });
            base.invalidate();
        }
        self.last_document.clear();
        self.reset_text_selection();
        self.clear_component_mouse_gesture();
        self.last_component_click = None;
        self.reset_render_state();
        let mouse = self.mouse_sequence();
        base.write(&format!(
            "{ENTER_ALT_SCREEN}{DISABLE_AUTOWRAP}{mouse}\x1b[2J\x1b[H\x1b[?25l"
        ));
    }

    fn before_stop(&mut self, base: &TuiBase<Self>, _options: StopOptions) {
        self.close_search();
        self.stop_selection_auto_scroll();
        self.selection_press_active = false;
        self.stop_scrollbar_hover();
        self.stop_scrollbar_drag();
        self.clear_component_mouse_gesture();
        self.flashes.dispose();
        if !self.alt_screen_active {
            return;
        }
        let mouse = if self.mouse_enabled {
            DISABLE_MOUSE
        } else {
            ""
        };
        base.write(&format!(
            "{BEGIN_SYNCHRONIZED_OUTPUT}{}{mouse}{ENABLE_AUTOWRAP}{END_SYNCHRONIZED_OUTPUT}",
            self.kitty_image_deletion()
        ));
        self.uploaded_kitty_images.clear();
    }

    fn after_stop(&mut self, base: &TuiBase<Self>, options: StopOptions) {
        if !self.alt_screen_active {
            return;
        }
        self.alt_screen_active = false;
        if options.preserve_screen {
            base.write(&format!(
                "{BEGIN_SYNCHRONIZED_OUTPUT}{EXIT_ALT_SCREEN}\x1b[?25h{END_SYNCHRONIZED_OUTPUT}"
            ));
            return;
        }
        // Leaving the alternate screen restores the main screen, so the document is reprinted there
        // to leave the session's output behind.
        let width = base.columns().max(1);
        // A layout root replaces the mounted children as the document, as `render(width)` does.
        let document_lines = match &self.layout_root {
            Some(root) => root.borrow().render(width),
            None => base.render(width),
        };
        let mut document = document_lines;
        for line in &mut document {
            strip_osc133_zone_prefix_in_place(line);
        }
        base.resolve_fake_cursors_in_place(&mut document);
        base.apply_line_resets(&mut document);
        for line in document.iter_mut() {
            if !is_image_line(line) && visible_width(line) > width {
                *line = slice_by_column(line, 0, width, true);
            }
        }
        self.last_document = document.clone();

        let mut buffer = format!("{BEGIN_SYNCHRONIZED_OUTPUT}{EXIT_ALT_SCREEN}{DISABLE_AUTOWRAP}");
        for (row, line) in document.iter().enumerate() {
            if row > 0 {
                buffer.push_str("\r\n");
            }
            buffer.push_str("\r\x1b[2K");
            buffer.push_str(line);
        }
        buffer.push_str(&format!(
            "\x1b[0m{ENABLE_AUTOWRAP}\r\n\x1b[?25h{END_SYNCHRONIZED_OUTPUT}"
        ));
        base.write(&buffer);
        if let Some(saved) = self.saved_capabilities.take() {
            set_capabilities(saved);
        }
    }

    fn exit_restore_prefix(&self, color_scheme_notifications: bool) -> String {
        let prefix = format!(
            "{}\x1b[?25h",
            if color_scheme_notifications {
                "\x1b[?2031l"
            } else {
                ""
            }
        );
        if !self.alt_screen_active {
            return prefix;
        }
        let mouse = if self.mouse_enabled {
            DISABLE_MOUSE
        } else {
            ""
        };
        format!("{END_SYNCHRONIZED_OUTPUT}{mouse}{ENABLE_AUTOWRAP}{prefix}")
    }

    fn exit_restore_suffix(&self) -> String {
        // Kitty keyboard flags are per screen, so the terminal pops them before leaving the screen.
        if self.alt_screen_active {
            format!("{EXIT_ALT_SCREEN}\x1b[?25h")
        } else {
            String::new()
        }
    }

    fn viewport_input(&mut self, base: &TuiBase<Self>, data: &str) -> bool {
        self.handle_viewport_input(base, data)
    }

    fn draw(&mut self, base: &TuiBase<Self>) {
        if base.is_stopped() || !self.alt_screen_active {
            return;
        }
        let (width, height) = Self::size(base);
        self.columns = width;
        self.rows = height;
        let root = self
            .layout_root
            .clone()
            .unwrap_or_else(|| self.implicit_scroll_view());
        // A view render (a scroll position moving) may reuse the previous frame's component output;
        // anything else must re-render. Reading the flag before clearing it is what keeps a wheel
        // frame O(viewport) instead of O(document).
        let reusable_request = base.content_changed();
        base.take_content_changed();
        let mut next_layout = {
            let reusable = if reusable_request {
                None
            } else {
                self.current_layout
                    .as_ref()
                    .map(|layout| &layout.render_cache)
            };
            render_layout_frame(&root, width, height, reusable)
        };
        if self.refresh_search(&next_layout) {
            next_layout =
                render_layout_frame(&root, width, height, Some(&next_layout.render_cache));
        }

        // Resolve fake cursors before highlighting and compositing, which only track SGR codes. The
        // layout's lines stay owned by the frame, so this copies them once and rewrites in place.
        // The frame's painted rows are only read here, so the screen takes them instead of copying.
        let mut screen = std::mem::take(&mut next_layout.lines);
        for line in &mut screen {
            strip_osc133_zone_prefix_in_place(line);
        }
        base.resolve_fake_cursors_in_place(&mut screen);
        screen = self.apply_search_highlights(screen, &next_layout);
        screen = self.composite_scroll_to_end_indicator(screen, &next_layout, width);
        screen = base.composite_overlays(screen, width, height);
        if screen.len() > height {
            screen.drain(..screen.len() - height);
        }
        screen = self.apply_selection(screen, Some(&next_layout));
        screen = self.composite_flashes(screen, width, height);

        let cursor_pos = base.extract_cursor_position(&mut screen, height);
        base.apply_line_resets(&mut screen);
        // One scan decides whether this frame or the last one held an image line at all: without
        // one, the truncation loop and both image redraw tests have nothing to look for.
        let image_lines_present = screen.iter().any(|line| is_image_line(line))
            || self.previous_screen.iter().any(|line| is_image_line(line));
        for line in screen.iter_mut() {
            if image_lines_present && is_image_line(line) {
                continue;
            }
            if visible_width(line) > width {
                *line = slice_by_column(line, 0, width, true);
            }
        }

        let full_redraw = self.previous_screen.is_empty()
            || self.previous_screen_width != width
            || self.previous_screen_height != height;
        let changed_rows: Vec<bool> = screen
            .iter()
            .enumerate()
            .map(|(row, line)| self.previous_screen.get(row) != Some(line))
            .collect();
        let image_anchors_need_redraw = image_lines_present
            && screen.iter().enumerate().any(|(row, line)| {
                changed_rows[row]
                    && (is_image_line(line)
                        || self
                            .previous_screen
                            .get(row)
                            .is_some_and(|previous| is_image_line(previous)))
            });
        let image_cells_need_redraw = image_lines_present
            && !image_anchors_need_redraw
            && self.image_protocol == Some(ImageProtocol::Kitty)
            && changed_rows.iter().any(|changed| *changed)
            && screen.iter().enumerate().any(|(row, line)| {
                let Some(rows) = get_kitty_image_placement_rows(line) else {
                    return false;
                };
                (row..row + rows).any(|covered| changed_rows.get(covered).copied().unwrap_or(false))
            });
        let images_need_redraw = image_anchors_need_redraw || image_cells_need_redraw;
        let redraw_images = full_redraw || images_need_redraw;
        let had_uploaded_kitty_images = !self.uploaded_kitty_images.is_empty();
        // Only a Kitty redraw rewrites the rows; otherwise the screen is painted as it is.
        let kitty_screen = (redraw_images && self.image_protocol == Some(ImageProtocol::Kitty))
            .then(|| self.prepare_kitty_screen(&screen));
        let (prepared_lines, evicted_image_deletion): (&[String], &str) = match &kitty_screen {
            Some((lines, evicted)) => (lines, evicted),
            None => (&screen, ""),
        };

        let mut buffer = String::from(BEGIN_SYNCHRONIZED_OUTPUT);
        if full_redraw {
            base.count_full_redraw();
            if self.image_protocol == Some(ImageProtocol::Kitty) && had_uploaded_kitty_images {
                // Kitty frees image data without placements on ED 2, which would break
                // placement-only reuse. Every row is cleared with EL 2 below, so the uploads stay.
                buffer.push_str(&delete_all_kitty_placements());
            } else {
                buffer.push_str(&self.kitty_image_deletion());
                buffer.push_str("\x1b[2J");
            }
        } else if images_need_redraw {
            if self.image_protocol == Some(ImageProtocol::Iterm2) {
                buffer.push_str("\x1b[2J");
            } else if self.image_protocol == Some(ImageProtocol::Kitty) {
                buffer.push_str(&delete_all_kitty_placements());
            }
        }
        buffer.push_str(evicted_image_deletion);

        // Some terminals store Kitty images in the cells they cover, so clearing or writing a covered
        // row erases that part of the image. Draw placements after every clear and text write.
        let draw_kitty_images_last = redraw_images
            && self.image_protocol == Some(ImageProtocol::Kitty)
            && screen.iter().any(|line| is_image_line(line));
        let row_needs_paint = |row: usize| {
            full_redraw || images_need_redraw || self.previous_screen.get(row) != screen.get(row)
        };
        if draw_kitty_images_last {
            for row in (0..height).filter(|row| row_needs_paint(*row)) {
                let _ = write!(buffer, "\x1b[{};1H\x1b[2K", row + 1);
            }
            for row in (0..height).filter(|row| row_needs_paint(*row)) {
                let line = prepared_lines.get(row).map(String::as_str).unwrap_or("");
                if is_image_line(line) {
                    continue;
                }
                let _ = write!(buffer, "\x1b[{};1H{line}", row + 1);
            }
            for row in (0..height).filter(|row| row_needs_paint(*row)) {
                let line = prepared_lines.get(row).map(String::as_str).unwrap_or("");
                if !is_image_line(line) {
                    continue;
                }
                let _ = write!(buffer, "\x1b[{};1H{line}", row + 1);
            }
        } else {
            for row in (0..height).filter(|row| row_needs_paint(*row)) {
                let line = prepared_lines.get(row).map(String::as_str).unwrap_or("");
                let _ = write!(buffer, "\x1b[{};1H\x1b[2K{line}", row + 1);
            }
        }

        buffer.push_str(&cursor_sequence(base, cursor_pos, width));
        buffer.push_str(END_SYNCHRONIZED_OUTPUT);
        base.write(&buffer);

        self.previous_screen = screen;
        self.previous_screen_width = width;
        self.previous_screen_height = height;
        self.current_layout = Some(next_layout);
    }
}

/// Move to the hardware cursor's cell and show or hide it; hide it when nothing claimed it.
fn cursor_sequence(
    base: &TuiBase<AltScreen>,
    cursor_pos: Option<CursorPos>,
    width: usize,
) -> String {
    match cursor_pos {
        Some(position) => format!(
            "\x1b[{};{}H{}",
            position.row + 1,
            width.min(position.col) + 1,
            if base.get_show_hardware_cursor() {
                "\x1b[?25h"
            } else {
                "\x1b[?25l"
            }
        ),
        None => "\x1b[?25l".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::components::basic::Text;

    use crate::components::scroll_view::ScrollViewScrollbar;
    use std::cell::Cell;

    /// A terminal that writes into a shared buffer, so a test can read it back.
    struct SharedTerminal(Rc<RefCell<crate::terminal::VirtualTerminal>>);

    impl Terminal for SharedTerminal {
        fn start(&mut self, on_input: Box<dyn FnMut(&str)>, on_resize: Box<dyn FnMut()>) {
            self.0.borrow_mut().start(on_input, on_resize);
        }

        fn stop(&mut self) {
            self.0.borrow_mut().stop();
        }

        fn write(&mut self, data: &str) {
            self.0.borrow_mut().write(data);
        }

        fn columns(&self) -> usize {
            self.0.borrow().columns()
        }

        fn rows(&self) -> usize {
            self.0.borrow().rows()
        }

        fn kitty_protocol_active(&self) -> bool {
            self.0.borrow().kitty_protocol_active()
        }

        fn move_by(&mut self, lines: isize) {
            self.0.borrow_mut().move_by(lines);
        }

        fn hide_cursor(&mut self) {
            self.0.borrow_mut().hide_cursor();
        }

        fn show_cursor(&mut self) {
            self.0.borrow_mut().show_cursor();
        }

        fn clear_line(&mut self) {
            self.0.borrow_mut().clear_line();
        }

        fn clear_from_cursor(&mut self) {
            self.0.borrow_mut().clear_from_cursor();
        }

        fn clear_screen(&mut self) {
            self.0.borrow_mut().clear_screen();
        }

        fn set_title(&mut self, title: &str) {
            self.0.borrow_mut().set_title(title);
        }

        fn set_progress(&mut self, active: bool) {
            self.0.borrow_mut().set_progress(active);
        }

        fn set_program_status(&mut self, status: crate::program_status::ProgramStatus) {
            self.0.borrow_mut().set_program_status(status);
        }
    }

    fn renderer(
        width: usize,
        height: usize,
    ) -> (
        Rc<RefCell<TuiAltScreen>>,
        Rc<RefCell<crate::terminal::VirtualTerminal>>,
    ) {
        let terminal = Rc::new(RefCell::new(crate::terminal::VirtualTerminal::new(
            width, height,
        )));
        let base = TuiAltScreen::alt_screen(Box::new(SharedTerminal(Rc::clone(&terminal))));
        base.borrow().set_mouse_enabled(false);
        (base, terminal)
    }

    #[test]
    fn an_unstarted_renderer_writes_nothing() {
        // Same contract the oracle's `alt-*` scenarios record: the alternate screen is not ours until
        // `start`, so a frame before that paints nothing at all.
        let (base, terminal) = renderer(20, 6);
        base.borrow()
            .add_child(Rc::new(RefCell::new(Text::new("one", 0, 0, None))));
        base.borrow().render_now(false);
        assert_eq!(terminal.borrow().output(), "");
    }

    #[test]
    fn start_enters_the_alternate_screen_and_the_first_frame_addresses_rows() {
        let (base, terminal) = renderer(20, 3);
        base.borrow()
            .add_child(Rc::new(RefCell::new(Text::new("one", 0, 0, None))));

        TuiBase::start(&base);
        assert_eq!(
            terminal.borrow().output(),
            "\x1b[?1049h\x1b[?7l\x1b[2J\x1b[H\x1b[?25l\x1b[?2004h\x1b[?25l"
        );

        terminal.borrow_mut().take_output();
        base.borrow().render_now(false);
        let frame = terminal.borrow().output().to_string();
        assert!(
            frame.starts_with("\x1b[?2026h\x1b[2J"),
            "frame was {frame:?}"
        );
        assert!(
            frame.contains("\x1b[1;1H\x1b[2Kone                 \x1b[0m\x1b]8;;\x07"),
            "frame was {frame:?}"
        );
        assert!(
            frame.contains("\x1b[3;1H\x1b[2K"),
            "blank rows are painted too"
        );
        assert!(
            frame.ends_with("\x1b[?25l\x1b[?2026l"),
            "frame was {frame:?}"
        );
        assert_eq!(base.borrow().alt_screen_lines().len(), 3);
    }

    #[test]
    fn a_scroll_view_key_moves_the_primary_view() {
        let (base, _terminal) = renderer(20, 4);
        let document: SharedComponent = Rc::new(RefCell::new(Text::new(
            "one\ntwo\nthree\nfour\nfive\nsix",
            0,
            0,
            None,
        )));
        let view: SharedComponent = Rc::new(RefCell::new(ScrollView::new(
            document,
            ScrollViewOptions {
                primary: true,
                ..ScrollViewOptions::default()
            },
        )));
        base.borrow().set_layout_root(Some(Rc::clone(&view)));
        TuiBase::start(&base);
        base.borrow().render_now(false);
        assert_eq!(base.borrow().viewport_top(), 0);

        // A page moves the viewport minus the four-line overlap, never less than one line.
        base.borrow().handle_input("\x1b[6~");
        base.borrow().render_now(false);
        assert_eq!(base.borrow().viewport_top(), 1);
        base.borrow().handle_input("\x1b[6~");
        base.borrow().render_now(false);
        assert_eq!(base.borrow().viewport_top(), 2);
    }

    #[test]
    fn scrolling_back_to_the_end_restores_follow() {
        let (base, _terminal) = renderer(20, 4);
        let document: SharedComponent = Rc::new(RefCell::new(Text::new(
            "one\ntwo\nthree\nfour\nfive\nsix",
            0,
            0,
            None,
        )));
        let view: SharedComponent = Rc::new(RefCell::new(ScrollView::new(
            document,
            ScrollViewOptions {
                follow: ScrollFollow::End,
                primary: true,
                ..ScrollViewOptions::default()
            },
        )));
        base.borrow().set_layout_root(Some(Rc::clone(&view)));
        TuiBase::start(&base);
        base.borrow().render_now(false);
        assert!(base.borrow().is_following_output());
        assert_eq!(base.borrow().viewport_top(), 2);

        base.borrow().scroll_by(-1.0);
        base.borrow().render_now(false);
        assert!(!base.borrow().is_following_output());

        base.borrow().scroll_to_bottom();
        base.borrow().render_now(false);
        assert!(base.borrow().is_following_output());
    }

    #[test]
    fn the_auto_scrollbar_hides_once_the_host_clock_passes_its_deadline() {
        let (base, _terminal) = renderer(20, 4);
        let document: SharedComponent = Rc::new(RefCell::new(Text::new(
            "one\ntwo\nthree\nfour\nfive\nsix",
            0,
            0,
            None,
        )));
        let view: SharedComponent = Rc::new(RefCell::new(ScrollView::new(
            document,
            ScrollViewOptions {
                primary: true,
                scrollbar: ScrollViewScrollbar::Auto,
                ..ScrollViewOptions::default()
            },
        )));
        base.borrow().set_layout_root(Some(Rc::clone(&view)));
        TuiBase::start(&base);
        base.borrow().tick(0);
        base.borrow().render_now(false);
        assert!(!is_scrollbar_visible(&view));

        base.borrow().scroll_by(1.0);
        assert!(is_scrollbar_visible(&view));
        base.borrow().tick(999);
        assert!(is_scrollbar_visible(&view));
        assert!(base.borrow().tick(1000));
        assert!(!is_scrollbar_visible(&view));
    }
    /// Mount a scroll view over `lines` with the given options and start the renderer.
    fn with_scroll_view(
        width: usize,
        height: usize,
        lines: &[&str],
        options: crate::components::scroll_view::ScrollViewOptions,
    ) -> (
        Rc<RefCell<TuiAltScreen>>,
        SharedComponent,
        Rc<RefCell<crate::terminal::VirtualTerminal>>,
    ) {
        let (base, terminal) = renderer(width, height);
        let document: SharedComponent =
            Rc::new(RefCell::new(Text::new(lines.join("\n"), 0, 0, None)));
        let view: SharedComponent = Rc::new(RefCell::new(ScrollView::new(document, options)));
        base.borrow().set_layout_root(Some(Rc::clone(&view)));
        TuiBase::start(&base);
        base.borrow().render_now(false);
        (base, view, terminal)
    }

    #[test]
    fn scrolling_reuses_the_previous_layout_cache_without_rendering_again() {
        // The document counts its renders, so a frame that re-rendered would paint a higher count.
        struct Counting(Rc<Cell<usize>>);
        impl Component for Counting {
            fn render(&self, _width: usize) -> Vec<String> {
                let calls = self.0.get() + 1;
                self.0.set(calls);
                (0..8)
                    .map(|index| format!("render {calls} line {index}"))
                    .collect()
            }
            fn invalidate(&mut self) {}
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
        }

        let calls = Rc::new(Cell::new(0));
        let (base, terminal) = renderer(20, 4);
        let document: SharedComponent = Rc::new(RefCell::new(Counting(Rc::clone(&calls))));
        let view: SharedComponent = Rc::new(RefCell::new(ScrollView::new(
            document,
            crate::components::scroll_view::ScrollViewOptions {
                primary: true,
                ..Default::default()
            },
        )));
        base.borrow().set_layout_root(Some(Rc::clone(&view)));
        TuiBase::start(&base);
        base.borrow().render_now(false);
        assert_eq!(calls.get(), 1);

        // Scrolling only moves the viewport, so the renderer asks for a view frame, and that frame
        // must paint the same cached output rather than render the document again.
        terminal.borrow_mut().take_output();
        base.borrow().scroll_by(1.0);
        assert!(
            base.borrow().run_due_work() || {
                std::thread::sleep(std::time::Duration::from_millis(20));
                base.borrow().run_due_work()
            }
        );
        assert_eq!(calls.get(), 1, "a view-only frame must not re-render");
        assert!(
            base.borrow().alt_screen_lines()[0].contains("render 1 line 1"),
            "lines were {:?}",
            base.borrow().alt_screen_lines()
        );
    }

    #[test]
    fn clicking_the_jump_to_end_label_scrolls_back_to_the_end() {
        let terminal = Rc::new(RefCell::new(crate::terminal::VirtualTerminal::new(30, 6)));
        let base = TuiAltScreen::alt_screen_with_options(
            Box::new(SharedTerminal(Rc::clone(&terminal))),
            AltScreenOptions {
                mouse: Some(false),
                scroll_to_end_indicator: Some(Rc::new(|| "jump to end".to_string())),
                ..AltScreenOptions::default()
            },
        );
        let document: SharedComponent = Rc::new(RefCell::new(Text::new(
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten",
            0,
            0,
            None,
        )));
        let view: SharedComponent = Rc::new(RefCell::new(ScrollView::new(
            document,
            crate::components::scroll_view::ScrollViewOptions {
                follow: ScrollFollow::End,
                primary: true,
                ..Default::default()
            },
        )));
        base.borrow().set_layout_root(Some(Rc::clone(&view)));
        TuiBase::start(&base);
        base.borrow().render_now(false);
        // At the end the label is not drawn, and the follow flag is set.
        assert!(base.borrow().scroll_to_end_indicator().is_none());
        assert!(base.borrow().is_following_output());

        // Scrolling up draws the label on the last viewport row.
        base.borrow().scroll_by(-3.0);
        base.borrow().render_now(false);
        let (row, column, width) = base
            .borrow()
            .scroll_to_end_indicator()
            .expect("scrolled-up follow view shows the label");
        assert_eq!(row, 5, "the label sits on the last viewport row");

        // A primary click on it jumps back to the end and restores follow.
        let column = column + (width as isize / 2);
        base.borrow()
            .handle_input(&format!("\x1b[<0;{};{}M", column + 1, row + 1));
        base.borrow().render_now(false);
        assert!(base.borrow().is_following_output());
        assert!(base.borrow().scroll_to_end_indicator().is_none());
    }

    #[test]
    fn a_search_query_selects_and_reveals_a_match() {
        let (base, view, _terminal) = with_scroll_view(
            24,
            4,
            &[
                "alpha one",
                "beta two",
                "gamma three",
                "alpha four",
                "delta five",
                "alpha six",
            ],
            crate::components::scroll_view::ScrollViewOptions {
                primary: true,
                ..Default::default()
            },
        );
        // Open the search box, type a query that matches twice below the fold.
        base.borrow().handle_input("\x1b[102;6u");
        base.borrow().handle_input("alpha");
        base.borrow().render_now(false);
        let (selected, matches) = base.borrow().search_selection().expect("search is mounted");
        assert_eq!(matches, 3);
        assert!(selected >= 0);

        // The next match moves the viewport to reveal it when it is off screen.
        let before = base.borrow().viewport_top();
        base.borrow().handle_input("\r");
        base.borrow().render_now(false);
        let after = base.borrow().viewport_top();
        assert!(
            after >= before,
            "revealing a match past the viewport must not scroll backwards"
        );
        let _ = &view;
    }

    #[test]
    fn an_image_line_is_cropped_to_the_rows_left_in_the_viewport() {
        // A registered Kitty image taller than the viewport: the painted line must carry fewer rows
        // than the image declares, which is what `cropKittyImageLine` reproduces.
        crate::terminal_image::register_kitty_image_metadata(
            crate::terminal_image::KittyImageMetadata {
                image_id: 7,
                columns: 10,
                rows: 6,
                width_px: 90,
                height_px: 108,
            },
        );
        let image = "\x1b_Ga=T,f=100,q=2,i=7;AAAA\x1b\\";
        let (base, _view, _terminal) = with_scroll_view(
            20,
            3,
            &[image, "second", "third", "fourth"],
            crate::components::scroll_view::ScrollViewOptions {
                primary: true,
                ..Default::default()
            },
        );
        let lines = base.borrow().alt_screen_lines();
        assert!(
            lines[0].contains("r=3"),
            "an image cut by the viewport carries its visible rows: {:?}",
            lines[0]
        );
    }

    #[test]
    fn a_selection_whose_anchor_scrolled_above_the_viewport_still_highlights_what_is_visible() {
        let (base, _view, _terminal) = with_scroll_view(
            16,
            4,
            &[
                "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel",
            ],
            crate::components::scroll_view::ScrollViewOptions {
                primary: true,
                ..Default::default()
            },
        );
        // Select from the content's first row down into the viewport...
        base.borrow().handle_input("\x1b[<0;1;1M");
        for row in 2..=4 {
            base.borrow().handle_input(&format!("\x1b[<32;4;{row}M"));
        }
        // ...then scroll the anchor above the viewport. Rows above the selection's start are
        // skipped by a signed comparison; a wrapped index would highlight the wrong rows instead.
        base.borrow().scroll_by(3.0);
        base.borrow().render_now(false);
        let lines = base.borrow().alt_screen_lines();
        // The visible text, with the highlight escapes removed, is the scrolled viewport.
        let visible = |line: &str| crate::ansi::strip_terminal_sequences(line);
        assert!(
            visible(&lines[0]).trim_end() == "delta" && visible(&lines[3]).trim_end() == "golf",
            "the scrolled rows are the ones painted: {lines:?}"
        );
        // The selection ran from content row 0 to content row 3 (`alpha` to `delta`), and both ends
        // scrolled above the viewport: row 3 lands on screen row 0, so the highlight covers only the
        // part of that row before its end column. `delta` is five cells and the drag reached
        // column 4, hence `delt`.
        assert!(
            lines[0].contains("\x1b[7mdelt\x1b[27ma"),
            "the row holding the selection's end is highlighted up to that end: {:?}",
            lines[0]
        );
        for line in &lines[1..] {
            assert!(
                !line.contains("\x1b[7m"),
                "rows past the selection are untouched: {line:?}"
            );
        }
    }

    /// The right-click paste guard, ported from `handleRightClickPaste`.
    ///
    /// The original's `terminalPastesOnRightClick` is module-private, so no fixture can be
    /// generated from it: these assertions are written from `tui-alt-screen.ts:206-209` and the
    /// call site at 1043-1058. The set membership and the "unset is not a match" rule are the two
    /// things a straightforward port gets wrong.
    #[test]
    fn terminal_pastes_on_right_click_matches_the_allow_list() {
        // The two terminals the original names, in the original's lowercase form.
        assert!(terminal_pastes_on_right_click(Some("vscode")));
        assert!(terminal_pastes_on_right_click(Some("tabby")));
        // Case-insensitive: the original lowercases TERM_PROGRAM before the set lookup.
        assert!(terminal_pastes_on_right_click(Some("VSCode")));
        assert!(terminal_pastes_on_right_click(Some("Tabby")));
        // An unrelated terminal pastes synthetically, so the handler must run.
        assert!(!terminal_pastes_on_right_click(Some("iTerm.app")));
        assert!(!terminal_pastes_on_right_click(Some("Apple_Terminal")));
        // Unset is `undefined`, which is not in the set: the original's `!== undefined` guard
        // short-circuits to false rather than treating "unknown" as a match.
        assert!(!terminal_pastes_on_right_click(None));
    }

    /// A secondary-button press reaches the host only on Windows.
    #[test]
    fn right_click_paste_is_windows_only() {
        let fired = Rc::new(Cell::new(0usize));
        let handler = Rc::clone(&fired);
        let options = AltScreenOptions {
            on_right_click_paste: Some(Rc::new(move || {
                handler.set(handler.get() + 1);
            })),
            platform: Some("linux".to_string()),
            term_program: Some("iTerm.app".to_string()),
            ..AltScreenOptions::default()
        };
        let screen = AltScreen::new(options);
        let press = SgrMouseEvent {
            button: 2,
            x: 0,
            y: 0,
            release: false,
        };
        assert!(!screen.handle_right_click_paste(press));
        assert_eq!(fired.get(), 0, "a non-Windows platform must not paste");

        // The same press on Windows, in a terminal that does not paste itself, is forwarded.
        let screen = AltScreen::new(AltScreenOptions {
            on_right_click_paste: Some(Rc::new({
                let fired = Rc::clone(&fired);
                move || fired.set(fired.get() + 1)
            })),
            platform: Some("win32".to_string()),
            term_program: Some("iTerm.app".to_string()),
            ..AltScreenOptions::default()
        });
        assert!(screen.handle_right_click_paste(press));
        assert_eq!(fired.get(), 1);
    }

    /// On Windows the press is still skipped where the terminal pastes on its own, and for a
    /// release rather than a press, and for any button other than the secondary one.
    #[test]
    fn right_click_paste_skips_unhandled_gestures() {
        let fired = Rc::new(Cell::new(0usize));
        let make = |term_program: &str| {
            let fired = Rc::clone(&fired);
            AltScreen::new(AltScreenOptions {
                on_right_click_paste: Some(Rc::new(move || {
                    fired.set(fired.get() + 1);
                })),
                platform: Some("win32".to_string()),
                term_program: Some(term_program.to_string()),
                ..AltScreenOptions::default()
            })
        };

        // The terminal already pastes on a right click; a synthetic paste would duplicate it.
        let pasting = make("vscode");
        let press = SgrMouseEvent {
            button: 2,
            x: 0,
            y: 0,
            release: false,
        };
        assert!(!pasting.handle_right_click_paste(press));

        // A release is not a paste gesture.
        let screen = make("iTerm.app");
        assert!(!screen.handle_right_click_paste(SgrMouseEvent {
            button: 2,
            release: true,
            ..press
        }));
        // Neither is the primary button.
        assert!(!screen.handle_right_click_paste(SgrMouseEvent { button: 0, ..press }));
        assert_eq!(fired.get(), 0);

        // With no handler registered nothing happens even for a valid press.
        let bare = AltScreen::new(AltScreenOptions {
            platform: Some("win32".to_string()),
            term_program: Some("iTerm.app".to_string()),
            ..AltScreenOptions::default()
        });
        assert!(!bare.handle_right_click_paste(press));
    }
}
