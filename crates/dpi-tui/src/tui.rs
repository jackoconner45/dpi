// The renderer base: component tree, focus, input dispatch, overlays, render scheduling.
//
// Ported from `TuiBase` in packages/tui/src/tui.ts. The concrete renderers (`TuiMainScreen`,
// `TuiAltScreen`) own the frame diffing; this base owns everything they share.
//
// Deviations from the original, all forced by Rust's ownership model and documented where they
// appear:
//
//   * Components are `Rc<RefCell<dyn Component>>` rather than object references, and a component
//     that needs to ask for a frame holds an optional [`crate::render_handle::RenderHandle`] instead
//     of the TUI itself. The tree owns children strongly, so a component holding a strong pointer
//     back to the tree would leak; the handle's callback holds the base weakly.
//   * Scheduling uses a [`Waker`] callback instead of `process.nextTick` and `setTimeout`. The base
//     decides *when* a frame is due and asks the host to call [`TuiBase::run_due_work`]; a real
//     terminal host parks on input, a test host calls it directly. The 16 ms minimum interval is the
//     original's.
//   * Overlay handles point at the overlay's component rather than at the stack entry, because a
//     closure that mutated the stack would need a second strong reference to the base.
//   * The terminal color query (`queryTerminalColors`) returns its bytes instead of a Promise, and
//     the result arrives through a callback the caller registers; the caller polls
//     `poll_terminal_color_queries` with its own clock. See `terminal_color_query` for why.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use crate::component::{
    Bounds, CURSOR_MARKER, FAKE_CURSOR_END, FAKE_CURSOR_START, MouseEvent, SharedComponent,
};
use crate::composite::{SEGMENT_RESET, composite_line};
use crate::keys::{KeyId, is_key_release, matches_key};
use crate::overlay::{OverlayGeometry, OverlayLayout};
use crate::program_status::ProgramStatus;
use crate::render_handle::RenderHandle;
use crate::terminal::Terminal;
use crate::terminal_color_query::{
    ColorReplyOutcome, TERMINAL_COLOR_REPLY_COUNT, TerminalColorQuery,
};
use crate::terminal_colors::{
    TerminalColorScheme, TerminalColors, parse_terminal_color_scheme_report,
};
use crate::terminal_image::{
    get_image_line_extent, get_max_kitty_image_rows, is_image_line, strip_image_sequences,
};
use crate::transform::slice_by_column;
use crate::width::visible_width;

/// Minimum time between frames, matching `TuiBase.MIN_RENDER_INTERVAL_MS`.
pub const MIN_RENDER_INTERVAL: Duration = Duration::from_millis(16);

/// A renderer's mode, mirroring `TuiMode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TuiMode {
    /// Renders into the terminal's main screen and scrollback.
    Regular,
    /// Renders into the alternate screen as a fixed viewport.
    Fullscreen,
}

/// Options for stopping a renderer.
#[derive(Debug, Clone, Copy, Default)]
pub struct StopOptions {
    /// Leave the rendered output in place for another TUI taking over the same terminal.
    pub preserve_screen: bool,
}

/// What a registered input listener reports back to the renderer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InputListenerResult {
    /// Nothing to say; the input continues to the next listener.
    #[default]
    Pass,
    /// Stop processing: the listener consumed this input.
    Consume,
    /// Replace the input and continue with the other listeners.
    Replace(String),
}

/// A registered input listener: sees every keystroke before the focused component.
pub type InputListener = Box<dyn FnMut(&str) -> InputListenerResult>;

/// A terminal color scheme listener, told the scheme the terminal reported.
pub type ColorSchemeListener = Box<dyn Fn(TerminalColorScheme)>;

/// Why the base wants the host to call back, and how soon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wakeup {
    /// A frame is due as soon as the host can run one (input was handled).
    Immediate,
    /// A frame is due no earlier than this many milliseconds from now.
    After(u64),
}

/// A callback the host registers so the base can ask for a future [`TuiBase::run_due_work`].
pub type Waker = Box<dyn FnMut(Wakeup)>;

/// A cursor position inside the rendered line buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPos {
    pub row: usize,
    pub col: usize,
}

/// The renderer-specific half of a TUI: how a frame becomes terminal bytes.
///
/// The original expresses this with an abstract `doRender` plus overridable hooks on `TuiBase`.
/// Rust has no virtual methods, so the hooks live on a trait the base owns; each hook receives the
/// base so it can read the tree and write to the terminal.
pub trait Screen: Sized {
    /// Clear the frame diff state so the next frame repaints everything.
    fn reset_render_state(&mut self);

    /// Hook run before the terminal starts, while the renderer still owns its previous screen.
    fn before_start(&mut self, _base: &TuiBase<Self>) {}

    /// Hook run after the terminal started.
    fn after_start(&mut self, _base: &TuiBase<Self>) {}

    /// Hook run before the terminal is restored on stop.
    fn before_stop(&mut self, _base: &TuiBase<Self>, _options: StopOptions) {}

    /// Hook run after the terminal is restored on stop.
    fn after_stop(&mut self, _base: &TuiBase<Self>, _options: StopOptions) {}

    /// Mode resets written before the terminal's own resets when the process exits without stop.
    fn exit_restore_prefix(&self, color_scheme_notifications: bool) -> String {
        format!(
            "{}\x1b[?25h",
            if color_scheme_notifications {
                "\x1b[?2031l"
            } else {
                ""
            }
        )
    }

    /// Mode resets written after the terminal's own resets when the process exits without stop.
    fn exit_restore_suffix(&self) -> String {
        String::new()
    }

    /// Draw one frame.
    fn draw(&mut self, base: &TuiBase<Self>);

    /// Handle input that belongs to the viewport, before it reaches the focused component.
    ///
    /// The original registers this as an input listener in the fullscreen renderer's constructor,
    /// which makes it run first: scrolling keys, mouse wheel, selection and search all act before
    /// the focused component sees the key. Returning `true` consumes the input.
    fn viewport_input(&mut self, _base: &TuiBase<Self>, _data: &str) -> bool {
        false
    }
}

/// Options for releasing an overlay's focus, mirroring `OverlayUnfocusOptions`.
#[derive(Clone, Default)]
pub struct OverlayUnfocusOptions {
    /// Explicit focus target; `None` releases focus.
    pub target: Option<SharedComponent>,
}

/// The operations an [`OverlayHandle`] performs on the stack that owns it.
pub trait OverlayOps {
    fn hide_owned_overlay(&self, component: &SharedComponent);
    fn set_owned_overlay_hidden(&self, component: &SharedComponent, hidden: bool);
    fn owned_overlay_hidden(&self, component: &SharedComponent) -> bool;
    fn focus_owned_overlay(&self, component: &SharedComponent);
    fn unfocus_owned_overlay(
        &self,
        component: &SharedComponent,
        options: Option<OverlayUnfocusOptions>,
    );
    fn owned_overlay_focused(&self, component: &SharedComponent) -> bool;
    fn owned_overlay_bounds(&self, component: &SharedComponent) -> Option<Bounds>;
}

/// The handle `show_overlay` returns, mirroring `OverlayHandle`.
#[derive(Clone)]
pub struct OverlayHandle {
    base: Weak<dyn OverlayOps>,
    component: SharedComponent,
}

impl OverlayHandle {
    /// Permanently remove the overlay.
    pub fn hide(&self) {
        if let Some(base) = self.base.upgrade() {
            base.hide_owned_overlay(&self.component);
        }
    }

    /// Temporarily hide or show the overlay.
    pub fn set_hidden(&self, hidden: bool) {
        if let Some(base) = self.base.upgrade() {
            base.set_owned_overlay_hidden(&self.component, hidden);
        }
    }

    /// Whether the overlay is temporarily hidden.
    pub fn is_hidden(&self) -> bool {
        self.base
            .upgrade()
            .is_some_and(|base| base.owned_overlay_hidden(&self.component))
    }

    /// Focus the overlay and bring it to the visual front.
    pub fn focus(&self) {
        if let Some(base) = self.base.upgrade() {
            base.focus_owned_overlay(&self.component);
        }
    }

    /// Release focus to the next visible capturing overlay, the previous target, or `options.target`.
    pub fn unfocus(&self, options: Option<OverlayUnfocusOptions>) {
        if let Some(base) = self.base.upgrade() {
            base.unfocus_owned_overlay(&self.component, options);
        }
    }

    /// Whether this overlay currently has focus.
    pub fn is_focused(&self) -> bool {
        self.base
            .upgrade()
            .is_some_and(|base| base.owned_overlay_focused(&self.component))
    }

    /// The overlay's bounds in the last frame, if it was visible.
    pub fn get_bounds(&self) -> Option<Bounds> {
        self.base
            .upgrade()
            .and_then(|base| base.owned_overlay_bounds(&self.component))
    }
}

/// A visibility predicate, called each frame with the terminal size.
pub type VisiblePredicate = Box<dyn Fn(usize, usize) -> bool>;

/// One entry on the overlay stack.
struct OverlayEntry {
    component: SharedComponent,
    geometry: OverlayGeometry,
    visible: Option<VisiblePredicate>,
    non_capturing: bool,
    pre_focus: Option<SharedComponent>,
    hidden: bool,
    focus_order: u64,
    bounds: Option<Bounds>,
}

/// An overlay rectangle as painted in the last frame, used for mouse hit testing.
struct RenderedOverlay {
    component: SharedComponent,
    row: usize,
    col: usize,
    width: usize,
    height: usize,
}

/// How focus returns to an overlay after another component took it.
#[derive(Clone)]
enum BlockedResume {
    /// Give focus back to the blocked overlay.
    RestoreOverlay,
    /// Give focus to an explicit target (possibly none).
    FocusTarget(Option<SharedComponent>),
}

/// The pending overlay focus restore, mirroring `OverlayFocusRestoreState`.
///
/// Entries are identified by their component: the original compares stack entries by identity, and a
/// component is the stable part of an entry across stack edits.
#[derive(Clone)]
enum OverlayFocusRestore {
    Inactive,
    Eligible {
        overlay: SharedComponent,
    },
    Blocked {
        overlay: SharedComponent,
        blocked_by: SharedComponent,
        resume: BlockedResume,
    },
}

/// How `setFocus` treats a pending restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusRestorePolicy {
    Clear,
    Preserve,
}

/// A mounted component plus the height its last render produced.
///
/// The original keeps the child's lines themselves; the renderer only ever reads their count (mouse
/// rows), so the port stores the count and lets the frame own the lines.
struct ChildEntry {
    component: SharedComponent,
    height: usize,
}

/// Shared renderer state: the component tree, focus, overlays, and frame scheduling.
/// One colour query in flight and the callback to hand its result to.
struct PendingColorQuery {
    query: TerminalColorQuery,
    /// Taken when the query completes, so a late duplicate reply cannot deliver twice.
    on_result: Option<Box<dyn FnOnce(TerminalColors)>>,
}

impl PendingColorQuery {
    /// Whether every reply is in, so the result can be delivered before the deadline.
    fn is_settled(&self) -> bool {
        self.query.replied_count() == TERMINAL_COLOR_REPLY_COUNT
    }
}

pub struct TuiBase<S: Screen> {
    children: RefCell<Vec<ChildEntry>>,
    terminal: RefCell<Box<dyn Terminal>>,
    screen: RefCell<S>,
    mode: TuiMode,
    focused: RefCell<Option<SharedComponent>>,
    input_listeners: RefCell<Vec<(u64, InputListener)>>,
    listener_counter: Cell<u64>,
    overlay_stack: RefCell<Vec<OverlayEntry>>,
    rendered_overlays: RefCell<Vec<RenderedOverlay>>,
    overlay_focus_restore: RefCell<OverlayFocusRestore>,
    queued_wakeup: RefCell<Option<Wakeup>>,
    waker: RefCell<Option<Waker>>,
    stopped: Cell<bool>,
    owns_terminal: Cell<bool>,
    /// Whether a render request since the last frame may have changed component output.
    content_changed: Cell<bool>,
    show_hardware_cursor: Cell<bool>,
    clear_on_shrink: Cell<bool>,
    full_redraws: Cell<u64>,
    /// The last size a frame was drawn at, so input dispatch can ask for the size while the terminal is
    /// borrowed. `poll_terminal_input` holds the terminal mutably for the whole input pass, and a screen's
    /// viewport handling asks for columns/rows - re-borrowing there is a `RefCell` double borrow.
    cached_size: Cell<Option<(usize, usize)>>,
    last_render_at: Cell<Option<Instant>>,
    focus_order_counter: Cell<u64>,
    color_scheme_listeners: RefCell<Vec<(u64, ColorSchemeListener)>>,
    color_scheme_notifications: Cell<bool>,
    /// Colour queries awaiting replies. A queue because a caller may ask again while one is open;
    /// replies are attributed to the oldest, matching the original's `pendingTerminalColorQueries`.
    pending_color_queries: RefCell<Vec<PendingColorQuery>>,
    on_debug: RefCell<Option<Box<dyn Fn()>>>,
    suspend_signal_handler: RefCell<Option<Box<dyn FnMut()>>>,
    suspend_signal_listening: Cell<bool>,
}

impl<S: Screen + 'static> TuiBase<S> {
    /// A renderer driving `terminal` in the given mode with `screen` as its frame painter.
    pub fn new(terminal: Box<dyn Terminal>, mode: TuiMode, screen: S) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            children: RefCell::new(Vec::new()),
            terminal: RefCell::new(terminal),
            screen: RefCell::new(screen),
            mode,
            focused: RefCell::new(None),
            input_listeners: RefCell::new(Vec::new()),
            listener_counter: Cell::new(0),
            overlay_stack: RefCell::new(Vec::new()),
            rendered_overlays: RefCell::new(Vec::new()),
            overlay_focus_restore: RefCell::new(OverlayFocusRestore::Inactive),
            queued_wakeup: RefCell::new(None),
            waker: RefCell::new(None),
            stopped: Cell::new(false),
            owns_terminal: Cell::new(false),
            content_changed: Cell::new(true),
            show_hardware_cursor: Cell::new(false),
            clear_on_shrink: Cell::new(false),
            full_redraws: Cell::new(0),
            cached_size: Cell::new(None),
            last_render_at: Cell::new(None),
            focus_order_counter: Cell::new(0),
            color_scheme_listeners: RefCell::new(Vec::new()),
            color_scheme_notifications: Cell::new(false),
            pending_color_queries: RefCell::new(Vec::new()),
            on_debug: RefCell::new(None),
            suspend_signal_handler: RefCell::new(None),
            suspend_signal_listening: Cell::new(false),
        }))
    }

    /// The renderer mode.
    pub fn mode(&self) -> TuiMode {
        self.mode
    }

    /// Terminal width in columns.
    pub fn columns(&self) -> usize {
        match self.cached_size.get() {
            Some((columns, _)) => columns,
            None => self.terminal.borrow().columns(),
        }
    }

    /// Terminal height in rows.
    pub fn rows(&self) -> usize {
        match self.cached_size.get() {
            Some((_, rows)) => rows,
            None => self.terminal.borrow().rows(),
        }
    }

    /// Frames drawn in full, as opposed to differentially.
    pub fn full_redraws(&self) -> u64 {
        self.full_redraws.get()
    }

    /// Count one full frame. The screen calls this from its own draw.
    pub fn count_full_redraw(&self) {
        self.full_redraws.set(self.full_redraws.get() + 1);
    }

    /// Whether the real terminal cursor is shown at the focused component's marker.
    pub fn get_show_hardware_cursor(&self) -> bool {
        self.show_hardware_cursor.get()
    }

    /// Show or hide the real cursor.
    pub fn set_show_hardware_cursor(&self, enabled: bool) {
        if self.show_hardware_cursor.get() == enabled {
            return;
        }
        self.show_hardware_cursor.set(enabled);
        if !enabled {
            self.hide_terminal_cursor();
        }
        self.request_render(false);
    }

    /// Whether shrinking content clears the rows it vacated.
    pub fn get_clear_on_shrink(&self) -> bool {
        self.clear_on_shrink.get()
    }

    /// Set whether shrinking content clears vacated rows.
    ///
    /// Off by default: leaving stale rows costs fewer repaints on slow terminals.
    pub fn set_clear_on_shrink(&self, enabled: bool) {
        self.clear_on_shrink.set(enabled);
    }

    /// Register the host's wakeup callback.
    pub fn set_waker(&self, waker: Waker) {
        *self.waker.borrow_mut() = Some(waker);
    }

    /// A handle components can use to request frames.
    pub fn render_handle(this: &Rc<RefCell<Self>>) -> RenderHandle {
        let weak = Rc::downgrade(this);
        RenderHandle::new(Rc::new(move || {
            if let Some(base) = weak.upgrade() {
                let base = base.borrow();
                base.content_changed.set(true);
                base.request_view_render();
            }
        }))
    }

    /// A handle for changes that leave component output unchanged, such as a scroll position.
    pub fn view_handle(this: &Rc<RefCell<Self>>) -> RenderHandle {
        let weak = Rc::downgrade(this);
        RenderHandle::new(Rc::new(move || {
            if let Some(base) = weak.upgrade() {
                base.borrow().request_view_render();
            }
        }))
    }

    /// A handle that forces a full redraw on the next frame.
    pub fn full_render_handle(this: &Rc<RefCell<Self>>) -> RenderHandle {
        let weak = Rc::downgrade(this);
        RenderHandle::new(Rc::new(move || {
            if let Some(base) = weak.upgrade() {
                base.borrow().request_render(true);
            }
        }))
    }

    /// Mount a component at the end of the tree.
    pub fn add_child(&self, component: SharedComponent) {
        self.children.borrow_mut().push(ChildEntry {
            component,
            height: 0,
        });
        self.request_render(false);
    }

    /// Unmount the first occurrence of a component.
    pub fn remove_child(&self, component: &SharedComponent) {
        let removed = {
            let mut children = self.children.borrow_mut();
            children
                .iter()
                .position(|entry| Rc::ptr_eq(&entry.component, component))
                .map(|index| children.remove(index))
        };
        if removed.is_none() {
            return;
        }
        // Focus follows the tree: a removed component cannot keep it.
        if self
            .focused
            .borrow()
            .as_ref()
            .is_some_and(|focused| Rc::ptr_eq(focused, component))
        {
            self.set_focus(None);
        }
        self.request_render(false);
    }

    /// Unmount every root component.
    pub fn clear(&self) {
        // The original's `clear` is exactly `this.children = []`: it does not touch focus. The port
        // used to drop focus here too, which the original never does — and which panicked when a
        // focused component cleared the tree from inside its own input handler.
        self.children.borrow_mut().clear();
        self.request_render(false);
    }

    /// The mounted roots.
    pub fn children(&self) -> Vec<SharedComponent> {
        self.children
            .borrow()
            .iter()
            .map(|entry| Rc::clone(&entry.component))
            .collect()
    }

    /// The component that currently has focus.
    pub fn get_focused_component(&self) -> Option<SharedComponent> {
        self.focused.borrow().clone()
    }

    /// Move focus to a component, or clear it with `None`.
    pub fn set_focus(&self, component: Option<SharedComponent>) {
        self.set_focus_internal(component, FocusRestorePolicy::Clear);
    }

    fn set_focus_internal(&self, component: Option<SharedComponent>, policy: FocusRestorePolicy) {
        // A focused component draws a cursor, so focus changes invalidate the frame.
        self.content_changed.set(true);
        let previous_focus = self.focused.borrow().clone();
        let mut next_focus = component;

        let previous_focused_overlay = previous_focus.as_ref().and_then(|previous| {
            self.overlay_stack
                .borrow()
                .iter()
                .find(|entry| {
                    Rc::ptr_eq(&entry.component, previous) && self.is_overlay_visible(entry)
                })
                .map(|entry| Rc::clone(&entry.component))
        });
        let next_focus_is_overlay = next_focus.as_ref().is_some_and(|next| {
            self.overlay_stack
                .borrow()
                .iter()
                .any(|entry| Rc::ptr_eq(&entry.component, next))
        });
        let restore_state = self.visible_overlay_focus_restore();

        if let Some(next) = next_focus.clone() {
            if !next_focus_is_overlay {
                let blocked_by_previous = matches!(
                    &restore_state,
                    OverlayFocusRestore::Blocked { blocked_by, .. }
                        if previous_focus
                            .as_ref()
                            .is_some_and(|previous| Rc::ptr_eq(previous, blocked_by))
                );
                if let (
                    true,
                    OverlayFocusRestore::Blocked {
                        overlay,
                        blocked_by,
                        resume,
                    },
                ) = (blocked_by_previous, restore_state.clone())
                {
                    // The component that took focus from the overlay is the one losing it again, so
                    // either the pending resume target or the overlay itself takes over.
                    if matches!(resume, BlockedResume::FocusTarget(_))
                        || !self.is_component_mounted(&blocked_by)
                    {
                        next_focus = self.resolve_blocked_overlay_focus_resume(&restore_state);
                    } else {
                        *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Blocked {
                            overlay,
                            blocked_by: next,
                            resume,
                        };
                    }
                } else if let Some(previous_focused_overlay) = previous_focused_overlay.as_ref() {
                    self.block_on_ancestor(previous_focused_overlay, &next, &restore_state);
                }
            }
        } else {
            let blocked_by_previous = matches!(
                &restore_state,
                OverlayFocusRestore::Blocked { blocked_by, .. }
                    if previous_focus.as_ref().is_some_and(|previous| Rc::ptr_eq(previous, blocked_by))
            );
            if blocked_by_previous {
                next_focus = self.resolve_blocked_overlay_focus_resume(&restore_state);
            } else if policy == FocusRestorePolicy::Clear {
                *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Inactive;
            }
        }

        if let Some(previous) = self.focused.borrow().as_ref() {
            // `try_borrow_mut`, not `borrow_mut`: a component may call `set_focus` from inside its
            // own `handle_input`, and at that moment it is borrowed mutably by the dispatcher. The
            // original has no equivalent hazard — `focused` is a plain property there — so a hard
            // borrow would abort on an entirely ordinary pattern (a list that focuses a sibling
            // when it is clicked). When the borrow is taken, `handle_input` clears the flag once
            // the dispatch unwinds.
            if let Ok(mut previous) = previous.try_borrow_mut() {
                previous.set_focused(false);
            }
        }

        *self.focused.borrow_mut() = next_focus.clone();

        if let Some(next) = next_focus.as_ref() {
            // Same hazard as the previous-focus clear above: the component taking focus may itself be
            // mid-dispatch, e.g. a submenu that focuses itself on the click that opened it.
            if let Ok(mut next) = next.try_borrow_mut() {
                next.set_focused(true);
            }
        }

        let focused_overlay = next_focus.as_ref().and_then(|next| {
            self.overlay_stack
                .borrow()
                .iter()
                .find(|entry| Rc::ptr_eq(&entry.component, next) && self.is_overlay_visible(entry))
                .map(|entry| Rc::clone(&entry.component))
        });
        if let Some(overlay) = focused_overlay {
            *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Eligible { overlay };
        }
    }

    /// Record that a focused overlay lost focus to a component it is not an ancestor of.
    fn block_on_ancestor(
        &self,
        previous_overlay: &SharedComponent,
        next: &SharedComponent,
        restore_state: &OverlayFocusRestore,
    ) {
        let qualifying = match restore_state {
            OverlayFocusRestore::Inactive => false,
            OverlayFocusRestore::Eligible { overlay }
            | OverlayFocusRestore::Blocked { overlay, .. } => Rc::ptr_eq(overlay, previous_overlay),
        };
        if !qualifying || self.is_overlay_focus_ancestor(previous_overlay, next) {
            return;
        }
        *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Blocked {
            overlay: Rc::clone(previous_overlay),
            blocked_by: Rc::clone(next),
            resume: BlockedResume::RestoreOverlay,
        };
    }

    fn resolve_blocked_overlay_focus_resume(
        &self,
        restore_state: &OverlayFocusRestore,
    ) -> Option<SharedComponent> {
        let OverlayFocusRestore::Blocked {
            overlay, resume, ..
        } = restore_state
        else {
            return None;
        };
        match resume {
            BlockedResume::RestoreOverlay => Some(Rc::clone(overlay)),
            BlockedResume::FocusTarget(target) => {
                *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Inactive;
                target.clone()
            }
        }
    }

    /// The pending restore, unless its overlay left the stack or is no longer visible.
    fn visible_overlay_focus_restore(&self) -> OverlayFocusRestore {
        let state = self.overlay_focus_restore.borrow().clone();
        let overlay = match &state {
            OverlayFocusRestore::Inactive => return OverlayFocusRestore::Inactive,
            OverlayFocusRestore::Eligible { overlay }
            | OverlayFocusRestore::Blocked { overlay, .. } => overlay,
        };
        let still_there = self
            .overlay_stack
            .borrow()
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, overlay))
            .is_some_and(|entry| self.is_overlay_visible(entry));
        if still_there {
            state
        } else {
            OverlayFocusRestore::Inactive
        }
    }

    /// Whether `component` lies on the chain of focus targets that led to `overlay`.
    fn is_overlay_focus_ancestor(
        &self,
        overlay: &SharedComponent,
        component: &SharedComponent,
    ) -> bool {
        let mut visited: Vec<SharedComponent> = Vec::new();
        let mut current = self
            .overlay_stack
            .borrow()
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, overlay))
            .and_then(|entry| entry.pre_focus.clone());
        while let Some(next) = current {
            if visited.iter().any(|seen| Rc::ptr_eq(seen, &next)) {
                break;
            }
            if Rc::ptr_eq(&next, component) {
                return true;
            }
            visited.push(Rc::clone(&next));
            current = self
                .overlay_stack
                .borrow()
                .iter()
                .find(|entry| Rc::ptr_eq(&entry.component, &next))
                .and_then(|entry| entry.pre_focus.clone());
        }
        false
    }

    /// The mounted roots, as the original's `getMountedRoots` sees them.
    pub fn mounted_roots(&self) -> Vec<SharedComponent> {
        self.children()
    }

    fn is_component_mounted(&self, component: &SharedComponent) -> bool {
        self.mounted_roots()
            .iter()
            .any(|root| contains_component(root, component))
    }

    /// Show an overlay and focus it unless it is non-capturing.
    pub fn show_overlay(
        this: &Rc<RefCell<Self>>,
        component: SharedComponent,
        geometry: OverlayGeometry,
        non_capturing: bool,
        visible: Option<VisiblePredicate>,
    ) -> OverlayHandle {
        let focus_order = this.borrow().next_focus_order();
        let entry = OverlayEntry {
            component: Rc::clone(&component),
            geometry,
            visible,
            non_capturing,
            pre_focus: this.borrow().get_focused_component(),
            hidden: false,
            focus_order,
            bounds: None,
        };
        this.borrow().overlay_stack.borrow_mut().push(entry);
        let visible_now = this
            .borrow()
            .overlay_stack
            .borrow()
            .last()
            .is_some_and(|entry| this.borrow().is_overlay_visible(entry));
        if !non_capturing && visible_now {
            this.borrow().set_focus(Some(Rc::clone(&component)));
        }
        this.borrow().hide_terminal_cursor();
        this.borrow().request_render(false);
        let ops: Rc<dyn OverlayOps> = this.clone();
        let base = Rc::downgrade(&ops);
        OverlayHandle { base, component }
    }

    /// Hide the topmost overlay and restore previous focus.
    pub fn hide_overlay(&self) {
        let topmost = {
            let stack = self.overlay_stack.borrow();
            stack.last().map(|entry| Rc::clone(&entry.component))
        };
        if let Some(component) = topmost {
            self.hide_overlay_component(&component);
        }
    }

    fn hide_overlay_component(&self, component: &SharedComponent) {
        let removed = {
            let mut stack = self.overlay_stack.borrow_mut();
            let Some(index) = stack
                .iter()
                .position(|entry| Rc::ptr_eq(&entry.component, component))
            else {
                return;
            };
            let removed = stack.remove(index);
            // Overlays stacked on top of the removed one inherit its previous focus target.
            for entry in stack.iter_mut() {
                if entry
                    .pre_focus
                    .as_ref()
                    .is_some_and(|pre| Rc::ptr_eq(pre, &removed.component))
                {
                    entry.pre_focus = removed.pre_focus.clone();
                }
            }
            removed
        };

        self.clear_overlay_focus_restore_for(&removed.component);
        if self
            .focused
            .borrow()
            .as_ref()
            .is_some_and(|focused| Rc::ptr_eq(focused, &removed.component))
        {
            let next = self
                .topmost_visible_overlay()
                .map(|entry| Rc::clone(&entry.component))
                .or_else(|| removed.pre_focus.clone());
            self.set_focus(next);
        }
        if self.overlay_stack.borrow().is_empty() {
            self.hide_terminal_cursor();
        }
        self.request_render(false);
    }

    fn clear_overlay_focus_restore_for(&self, component: &SharedComponent) {
        let matches = match &*self.overlay_focus_restore.borrow() {
            OverlayFocusRestore::Inactive => false,
            OverlayFocusRestore::Eligible { overlay }
            | OverlayFocusRestore::Blocked { overlay, .. } => Rc::ptr_eq(overlay, component),
        };
        if matches {
            *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Inactive;
        }
    }

    fn set_overlay_component_hidden(&self, component: &SharedComponent, hidden: bool) {
        let changed = {
            let mut stack = self.overlay_stack.borrow_mut();
            match stack
                .iter_mut()
                .find(|entry| Rc::ptr_eq(&entry.component, component))
            {
                Some(entry) if entry.hidden != hidden => {
                    entry.hidden = hidden;
                    Some(entry.non_capturing)
                }
                _ => None,
            }
        };
        let Some(non_capturing) = changed else {
            return;
        };
        if hidden {
            self.clear_overlay_focus_restore_for(component);
            if self
                .focused
                .borrow()
                .as_ref()
                .is_some_and(|focused| Rc::ptr_eq(focused, component))
            {
                let next = self
                    .topmost_visible_overlay()
                    .map(|entry| Rc::clone(&entry.component))
                    .or_else(|| {
                        self.overlay_stack
                            .borrow()
                            .iter()
                            .find(|entry| Rc::ptr_eq(&entry.component, component))
                            .and_then(|entry| entry.pre_focus.clone())
                    });
                self.set_focus(next);
            }
        } else {
            let visible = self
                .overlay_stack
                .borrow()
                .iter()
                .find(|entry| Rc::ptr_eq(&entry.component, component))
                .is_some_and(|entry| self.is_overlay_visible(entry));
            if !non_capturing && visible {
                self.bump_focus_order(component);
                self.set_focus(Some(Rc::clone(component)));
            }
        }
        self.request_render(false);
    }

    /// Focus an overlay and bring it to the front.
    pub fn focus_overlay_component(&self, component: &SharedComponent) {
        let visible = self
            .overlay_stack
            .borrow()
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, component))
            .is_some_and(|entry| self.is_overlay_visible(entry));
        if !visible {
            return;
        }
        self.bump_focus_order(component);
        self.set_focus(Some(Rc::clone(component)));
        self.request_render(false);
    }

    fn bump_focus_order(&self, component: &SharedComponent) {
        let order = self.next_focus_order();
        if let Some(entry) = self
            .overlay_stack
            .borrow_mut()
            .iter_mut()
            .find(|entry| Rc::ptr_eq(&entry.component, component))
        {
            entry.focus_order = order;
        }
    }

    fn next_focus_order(&self) -> u64 {
        let next = self.focus_order_counter.get() + 1;
        self.focus_order_counter.set(next);
        next
    }

    /// The frontmost visible overlay that captures focus.
    fn topmost_visible_overlay(&self) -> Option<OverlayEntry> {
        let stack = self.overlay_stack.borrow();
        let mut best: Option<&OverlayEntry> = None;
        for entry in stack.iter() {
            if entry.non_capturing || !self.is_overlay_visible(entry) {
                continue;
            }
            if best.is_none_or(|current| entry.focus_order > current.focus_order) {
                best = Some(entry);
            }
        }
        best.map(|entry| OverlayEntry {
            component: Rc::clone(&entry.component),
            geometry: entry.geometry.clone(),
            visible: None,
            non_capturing: entry.non_capturing,
            pre_focus: entry.pre_focus.clone(),
            hidden: entry.hidden,
            focus_order: entry.focus_order,
            bounds: entry.bounds,
        })
    }

    /// Rendered bounds of an overlay, if it was visible in the last frame.
    pub fn overlay_bounds(&self, component: &SharedComponent) -> Option<Bounds> {
        let stack = self.overlay_stack.borrow();
        let entry = stack
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, component))?;
        if !self.is_overlay_visible(entry) {
            return None;
        }
        entry.bounds
    }

    fn overlay_is_focused(&self, component: &SharedComponent) -> bool {
        self.focused
            .borrow()
            .as_ref()
            .is_some_and(|focused| Rc::ptr_eq(focused, component))
    }

    fn unfocus_overlay_component(
        &self,
        component: &SharedComponent,
        options: Option<OverlayUnfocusOptions>,
    ) {
        let is_focused = self.overlay_is_focused(component);
        let restore_state = self.overlay_focus_restore.borrow().clone();
        let has_pending_restore = match &restore_state {
            OverlayFocusRestore::Inactive => false,
            OverlayFocusRestore::Eligible { overlay }
            | OverlayFocusRestore::Blocked { overlay, .. } => Rc::ptr_eq(overlay, component),
        };
        if !is_focused && !has_pending_restore {
            return;
        }
        if let OverlayFocusRestore::Blocked {
            overlay,
            blocked_by,
            ..
        } = &restore_state
        {
            let blocked_here = Rc::ptr_eq(overlay, component)
                && self
                    .focused
                    .borrow()
                    .as_ref()
                    .is_some_and(|focused| Rc::ptr_eq(focused, blocked_by));
            if blocked_here {
                match options {
                    Some(options) => {
                        *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Blocked {
                            overlay: Rc::clone(component),
                            blocked_by: Rc::clone(blocked_by),
                            resume: BlockedResume::FocusTarget(options.target),
                        };
                    }
                    None => {
                        *self.overlay_focus_restore.borrow_mut() = OverlayFocusRestore::Inactive;
                    }
                }
                self.request_render(false);
                return;
            }
        }
        self.clear_overlay_focus_restore_for(component);
        if is_focused || options.is_some() {
            let top_visible = self.topmost_visible_overlay();
            let fallback = match &top_visible {
                Some(entry) if !Rc::ptr_eq(&entry.component, component) => {
                    Some(Rc::clone(&entry.component))
                }
                _ => self
                    .overlay_stack
                    .borrow()
                    .iter()
                    .find(|entry| Rc::ptr_eq(&entry.component, component))
                    .and_then(|entry| entry.pre_focus.clone()),
            };
            self.set_focus(match options {
                Some(options) => options.target,
                None => fallback,
            });
        }
        self.request_render(false);
    }

    /// The number of overlays on the stack, visible or not.
    pub fn overlay_count(&self) -> usize {
        self.overlay_stack.borrow().len()
    }

    /// Whether the stack holds any entry, matching `hasOverlayEntries`.
    pub fn has_overlay_entries(&self) -> bool {
        !self.overlay_stack.borrow().is_empty()
    }

    /// Whether any overlay is visible.
    pub fn has_overlay(&self) -> bool {
        self.overlay_stack
            .borrow()
            .iter()
            .any(|entry| self.is_overlay_visible(entry))
    }

    /// Whether the focused component is a visible overlay.
    pub fn is_overlay_focused(&self) -> bool {
        let focused = self.focused.borrow().clone();
        let Some(focused) = focused else {
            return false;
        };
        self.overlay_stack
            .borrow()
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, &focused))
            .is_some_and(|entry| self.is_overlay_visible(entry))
    }

    fn is_overlay_visible(&self, entry: &OverlayEntry) -> bool {
        if entry.hidden {
            return false;
        }
        match &entry.visible {
            Some(predicate) => predicate(self.columns(), self.rows()),
            None => true,
        }
    }

    /// Drop every cached render, e.g. after a theme change or a cell-size change.
    pub fn invalidate(&self) {
        for entry in self.children.borrow().iter() {
            entry.component.borrow_mut().invalidate();
        }
        for entry in self.overlay_stack.borrow().iter() {
            entry.component.borrow_mut().invalidate();
        }
    }

    /// Start the renderer: begin the terminal and schedule the first frame.
    pub fn start(this: &Rc<RefCell<Self>>) {
        this.borrow().stopped.set(false);
        this.borrow().owns_terminal.set(true);
        this.borrow().update_suspend_signal_listener();
        {
            let base = this.borrow();
            base.screen.borrow_mut().before_start(&base);
        }
        {
            let input_this = Rc::downgrade(this);
            let resize_this = Rc::downgrade(this);
            let base = this.borrow();
            // Cache the size before the read loop takes the terminal mutably. The loop's input
            // callback runs while that borrow is alive, and an uncached size would borrow the
            // terminal again inside the callback (`RefCell already mutably borrowed`).
            {
                let terminal = base.terminal.borrow();
                base.cached_size
                    .set(Some((terminal.columns(), terminal.rows())));
            }
            base.terminal.borrow_mut().start(
                Box::new(move |data: &str| {
                    if let Some(this) = input_this.upgrade() {
                        this.borrow().handle_input(data);
                    }
                }),
                Box::new(move || {
                    if let Some(this) = resize_this.upgrade() {
                        this.borrow().request_render(false);
                    }
                }),
            );
            base.screen.borrow_mut().after_start(&base);
        }
        this.borrow().terminal.borrow_mut().hide_cursor();
        if this.borrow().color_scheme_notifications.get() {
            this.borrow().write("\x1b[?2031h");
        }
        this.borrow().query_cell_size();
        this.borrow().request_render(false);
    }

    /// Register an input listener, run before the focused component sees the input.
    ///
    /// The returned function removes the listener.
    pub fn add_input_listener(this: &Rc<RefCell<Self>>, listener: InputListener) -> impl Fn() {
        let id = this.borrow().listener_counter.get() + 1;
        this.borrow().listener_counter.set(id);
        this.borrow()
            .input_listeners
            .borrow_mut()
            .push((id, listener));
        let weak = Rc::downgrade(this);
        move || {
            if let Some(base) = weak.upgrade() {
                base.borrow()
                    .input_listeners
                    .borrow_mut()
                    .retain(|(listener_id, _)| *listener_id != id);
            }
        }
    }

    /// Remove a previously registered input listener.
    pub fn remove_input_listener(&self, id: u64) {
        self.input_listeners
            .borrow_mut()
            .retain(|(listener_id, _)| *listener_id != id);
    }

    /// Register a terminal color scheme listener.
    pub fn on_terminal_color_scheme_change(
        this: &Rc<RefCell<Self>>,
        listener: ColorSchemeListener,
    ) -> impl Fn() + use<S> {
        let id = this.borrow().listener_counter.get() + 1;
        this.borrow().listener_counter.set(id);
        this.borrow()
            .color_scheme_listeners
            .borrow_mut()
            .push((id, listener));
        let weak = Rc::downgrade(this);
        move || {
            if let Some(base) = weak.upgrade() {
                base.borrow()
                    .color_scheme_listeners
                    .borrow_mut()
                    .retain(|(listener_id, _)| *listener_id != id);
            }
        }
    }

    /// Enable or disable OSC 2031 color scheme notifications.
    pub fn set_terminal_color_scheme_notifications(&self, enabled: bool) {
        if self.color_scheme_notifications.get() == enabled {
            return;
        }
        self.color_scheme_notifications.set(enabled);
        if !self.stopped.get() {
            self.write(if enabled {
                "\x1b[?2031h"
            } else {
                "\x1b[?2031l"
            });
        }
    }

    /// Set the global debug-key handler (Shift+Ctrl+D).
    pub fn set_on_debug(&self, handler: Option<Box<dyn Fn()>>) {
        *self.on_debug.borrow_mut() = handler;
    }

    /// Set the handler called on `SIGTSTP` while this TUI owns the terminal.
    pub fn set_suspend_signal_handler(&self, handler: Option<Box<dyn FnMut()>>) {
        *self.suspend_signal_handler.borrow_mut() = handler;
        self.update_suspend_signal_listener();
    }

    /// Listen for `SIGTSTP` only while owning the terminal and a handler is installed.
    fn update_suspend_signal_listener(&self) {
        let listen = self.owns_terminal.get() && self.suspend_signal_handler.borrow().is_some();
        if listen == self.suspend_signal_listening.get() {
            return;
        }
        self.suspend_signal_listening.set(listen);
        #[cfg(unix)]
        {
            suspend_signal::set_listening(listen);
        }
    }

    /// Run the registered suspend handler if `SIGTSTP` arrived while owning the terminal.
    pub fn poll_suspend_signal(&self) -> bool {
        #[cfg(unix)]
        {
            if !self.suspend_signal_listening.get() || !suspend_signal::take_pending() {
                return false;
            }
            if let Some(handler) = self.suspend_signal_handler.borrow_mut().as_mut() {
                handler();
                return true;
            }
        }
        false
    }

    fn query_cell_size(&self) {
        // Cell size is only used to lay out images, so a terminal without image support is not asked.
        if crate::terminal_image::capabilities().images.is_none() {
            return;
        }
        self.write("\x1b[16t");
    }

    /// Stop the renderer, letting the screen restore the terminal first.
    pub fn stop(&self, options: StopOptions) {
        self.stopped.set(true);
        self.cancel_wakeup();
        if self.color_scheme_notifications.get() {
            self.write("\x1b[?2031l");
        }
        self.screen.borrow_mut().before_stop(self, options);
        self.terminal.borrow_mut().show_cursor();
        self.terminal.borrow_mut().stop();
        self.screen.borrow_mut().after_stop(self, options);
        // Last, so a `SIGTSTP` during restore is caught rather than stopping half-restored.
        self.owns_terminal.set(false);
        self.update_suspend_signal_listener();
    }

    /// Whether `stop` has been called.
    pub fn is_stopped(&self) -> bool {
        self.stopped.get()
    }

    /// Draw a frame now, resetting the diff state first when `force` is set.
    pub fn render_now(&self, force: bool) {
        if force {
            self.screen.borrow_mut().reset_render_state();
        }
        self.content_changed.set(true);
        self.cancel_wakeup();
        self.last_render_at.set(Some(Instant::now()));
        self.draw();
    }

    /// Draw one frame through the screen.
    pub fn draw(&self) {
        // Recorded here, where a borrow of the terminal is safe (no input pass is in progress), and read by
        // `columns`/`rows` during input dispatch, which holds the terminal mutably.
        self.cached_size.set(Some((
            self.terminal.borrow().columns(),
            self.terminal.borrow().rows(),
        )));
        self.screen.borrow_mut().draw(self);
    }

    /// Request a frame, coalescing with any frame already scheduled.
    pub fn request_render(&self, force: bool) {
        if force {
            self.screen.borrow_mut().reset_render_state();
            self.content_changed.set(true);
            self.queue_wakeup(Wakeup::Immediate);
            return;
        }
        self.content_changed.set(true);
        self.request_view_render();
    }

    /// Request a frame for a change that leaves component output unchanged.
    pub fn request_view_render(&self) {
        self.queue_wakeup(Wakeup::After(MIN_RENDER_INTERVAL.as_millis() as u64));
    }

    /// Whether component output may have changed since the last frame.
    pub fn content_changed(&self) -> bool {
        self.content_changed.get()
    }

    /// Record that a frame consumed the pending content change.
    pub fn take_content_changed(&self) -> bool {
        let changed = self.content_changed.get();
        self.content_changed.set(false);
        changed
    }

    /// Ask the host to call back, keeping the earliest deadline already queued.
    fn queue_wakeup(&self, wakeup: Wakeup) {
        let merged = {
            let mut queued = self.queued_wakeup.borrow_mut();
            let merged = match (*queued, wakeup) {
                (Some(Wakeup::Immediate), _) | (_, Wakeup::Immediate) => Wakeup::Immediate,
                (Some(Wakeup::After(existing)), Wakeup::After(new)) => {
                    Wakeup::After(existing.min(new))
                }
                (None, new) => new,
            };
            *queued = Some(merged);
            merged
        };
        if let Some(waker) = self.waker.borrow_mut().as_mut() {
            waker(merged);
        }
    }

    fn cancel_wakeup(&self) {
        *self.queued_wakeup.borrow_mut() = None;
    }

    /// Run `f` with the renderer's own state, for a host that configures it before starting.
    ///
    /// Must not be called while a frame is being drawn: the screen is borrowed for the whole frame.
    pub fn with_screen<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        f(&mut self.screen.borrow_mut())
    }

    /// Whether a frame is waiting to be drawn.
    pub fn has_queued_wakeup(&self) -> bool {
        self.queued_wakeup.borrow().is_some()
    }

    /// Advance the terminal's clock and deliver any input that arrived.
    ///
    /// Returns whether anything was handled. The host calls this from its own loop: a real terminal
    /// reads stdin on a background thread, and this is the only way that input reaches the renderer
    /// without the library owning an event loop. A virtual terminal answers `false`.
    pub fn poll_terminal_input(&self, now_ms: u64) -> bool {
        if self.stopped.get() {
            return false;
        }
        let _ = self.poll_suspend_signal();
        let handled = self.terminal.borrow_mut().tick(now_ms);
        if handled {
            // Input is latency sensitive, so the frame it caused is not throttled.
            self.queue_wakeup(Wakeup::Immediate);
        }
        handled
    }

    /// The next time the terminal has timer work, so a host can park until then.
    pub fn terminal_deadline(&self) -> Option<u64> {
        self.terminal.borrow().next_deadline()
    }

    /// Draw the queued frame if its deadline passed. Returns whether a frame was drawn.
    ///
    /// The host calls this after its wakeup fires, and may call it spuriously at any time; a frame is
    /// only drawn when the throttle allows it.
    pub fn run_due_work(&self) -> bool {
        if self.stopped.get() {
            return false;
        }
        let Some(wakeup) = *self.queued_wakeup.borrow() else {
            return false;
        };
        if let Wakeup::After(delay) = wakeup {
            if let Some(last) = self.last_render_at.get() {
                let interval = Duration::from_millis(delay).max(MIN_RENDER_INTERVAL);
                if last.elapsed() < interval {
                    return false;
                }
            }
        }
        self.cancel_wakeup();
        self.last_render_at.set(Some(Instant::now()));
        self.draw();
        true
    }

    /// Route terminal input: terminal replies, the viewport listener, host listeners, then the
    /// focused component.
    ///
    /// The order is the original's `handleTerminalInput` step for step, and two of the steps are
    /// easy to get wrong:
    ///
    /// * The fullscreen renderer registers its viewport listener in its constructor, so it is
    ///   first in the input-listener set and sees the input *before* any host listener can replace
    ///   it. The port calls it directly at that position rather than through the listener list.
    /// * The cell-size report (`CSI 6 ; h ; w t`) is consumed *after* the listener chain, not
    ///   before it. Checking it first would swallow a sequence a host listener is entitled to see.
    pub fn handle_input(&self, data: &str) {
        if self.consume_terminal_color_response(data) {
            return;
        }
        if self.consume_terminal_color_scheme_report(data) {
            return;
        }

        // First in the original's listener set: scrolling keys, the wheel, selection and search
        // act before the focused component and before any host listener.
        if self.screen.borrow_mut().viewport_input(self, data) {
            return;
        }

        let mut current = data.to_string();
        if !self.input_listeners.borrow().is_empty() {
            let mut listeners = self.input_listeners.borrow_mut();
            for (_, listener) in listeners.iter_mut() {
                match listener(&current) {
                    InputListenerResult::Pass => {}
                    InputListenerResult::Consume => return,
                    InputListenerResult::Replace(replacement) => current = replacement,
                }
            }
            if current.is_empty() {
                return;
            }
        }

        // A cell-size report is consumed only now, so unrelated input passes through.
        if self.consume_cell_size_response(&current) {
            return;
        }

        if let Some(handler_key) = self
            .on_debug
            .borrow()
            .is_some()
            .then(|| KeyId::parse("shift+ctrl+d"))
            .flatten()
        {
            if matches_key(&current, &handler_key) {
                if let Some(handler) = self.on_debug.borrow().as_ref() {
                    handler();
                }
                return;
            }
        }

        // A focused overlay may have become invisible (a resize, or a `visible` predicate).
        let focused = self.focused.borrow().clone();
        if let Some(focused) = focused.as_ref() {
            let hidden = self
                .overlay_stack
                .borrow()
                .iter()
                .find(|entry| Rc::ptr_eq(&entry.component, focused))
                .filter(|entry| !self.is_overlay_visible(entry))
                .map(|entry| entry.pre_focus.clone());
            if let Some(pre_focus) = hidden {
                match self.topmost_visible_overlay() {
                    Some(entry) => self.set_focus(Some(Rc::clone(&entry.component))),
                    None => self.set_focus_internal(pre_focus, FocusRestorePolicy::Preserve),
                }
            }
        }

        let focus_is_overlay = {
            let focused = self.focused.borrow().clone();
            focused.as_ref().is_some_and(|focused| {
                self.overlay_stack
                    .borrow()
                    .iter()
                    .any(|entry| Rc::ptr_eq(&entry.component, focused))
            })
        };
        if !focus_is_overlay {
            match self.visible_overlay_focus_restore() {
                OverlayFocusRestore::Eligible { overlay } => {
                    self.set_focus(Some(overlay));
                }
                OverlayFocusRestore::Blocked {
                    overlay,
                    blocked_by,
                    resume,
                } => {
                    let still_blocked = self
                        .focused
                        .borrow()
                        .as_ref()
                        .is_some_and(|focused| Rc::ptr_eq(focused, &blocked_by));
                    if !still_blocked {
                        match resume {
                            BlockedResume::RestoreOverlay => self.set_focus(Some(overlay)),
                            BlockedResume::FocusTarget(target) => {
                                *self.overlay_focus_restore.borrow_mut() =
                                    OverlayFocusRestore::Inactive;
                                self.set_focus(target);
                            }
                        }
                    }
                }
                OverlayFocusRestore::Inactive => {}
            }
        }

        let Some(focused) = self.get_focused_component() else {
            return;
        };
        // The borrow must NOT span `handle_input`. A handler may mutate the tree — the editor's
        // submit callback replaces the transcript, which calls `clear()` and therefore `set_focus`,
        // which borrows this very component mutably. Holding the borrow across the call aborts with
        // "RefCell already borrowed" on that entirely legitimate re-entrancy, and the original has
        // no such restriction because its components are plain objects.
        {
            let component = focused.borrow();
            // Release events only reach components that opted in, matching the original's filter.
            if is_key_release(&current) && !component.wants_key_release() {
                return;
            }
        }
        focused.borrow_mut().handle_input(&current);
        // `set_focus` could not clear this component's flag while it was borrowed for dispatch, and
        // focus may have moved away during the call. Clear it now that the borrow is released, so a
        // component that lost focus does not keep drawing a cursor.
        if !self
            .focused
            .borrow()
            .as_ref()
            .is_some_and(|current| Rc::ptr_eq(current, &focused))
        {
            focused.borrow_mut().set_focused(false);
        }
        // Input is latency sensitive: skip the throttle.
        self.content_changed.set(true);
        self.queue_wakeup(Wakeup::Immediate);
    }

    fn consume_cell_size_response(&self, data: &str) -> bool {
        // Response format: ESC [ 6 ; height ; width t
        let Some(body) = data
            .strip_prefix("\x1b[6;")
            .and_then(|rest| rest.strip_suffix('t'))
        else {
            return false;
        };
        let mut parts = body.split(';');
        let (Some(height), Some(width), None) = (parts.next(), parts.next(), parts.next()) else {
            return false;
        };
        let (Ok(height_px), Ok(width_px)) = (height.parse::<usize>(), width.parse::<usize>())
        else {
            return false;
        };
        if height_px == 0 || width_px == 0 {
            return true;
        }
        crate::terminal_image::set_cell_dimensions(crate::terminal_image::CellSize {
            width_px,
            height_px,
        });
        // Images must re-render with the new dimensions.
        self.invalidate();
        self.request_render(false);
        true
    }

    /// Ask the terminal for its default colours and palette, returning the bytes to write.
    ///
    /// The original returns a Promise; here the host drives the clock, so the caller polls
    /// [`Self::poll_terminal_color_queries`] and receives the colours on completion or timeout.
    pub fn query_terminal_colors(
        &self,
        now: Instant,
        timeout_ms: u64,
        on_result: Box<dyn FnOnce(TerminalColors)>,
    ) -> String {
        let (query, bytes) = TerminalColorQuery::start(now, timeout_ms);
        self.pending_color_queries
            .borrow_mut()
            .push(PendingColorQuery {
                query,
                on_result: Some(on_result),
            });
        bytes
    }

    /// Finish any colour query whose replies are all in or whose deadline passed.
    ///
    /// Returns whether one completed. The result goes to the callback registered with the query.
    pub fn poll_terminal_color_queries(&self, now: Instant) -> bool {
        let completed = {
            let mut pending = self.pending_color_queries.borrow_mut();
            let Some(first) = pending.first() else {
                return false;
            };
            if !first.is_settled() && !first.query.is_due(now) {
                return false;
            }
            pending.remove(0)
        };
        if let Some(callback) = completed.on_result {
            callback(completed.query.finish());
        }
        true
    }

    /// Feed one input sequence to the oldest colour query.
    ///
    /// Returns whether the sequence belonged to it, so the caller does not also treat it as a
    /// keystroke.
    fn consume_terminal_color_response(&self, data: &str) -> bool {
        let outcome = {
            let mut pending = self.pending_color_queries.borrow_mut();
            let Some(first) = pending.first_mut() else {
                return false;
            };
            first.query.consume(data)
        };
        match outcome {
            ColorReplyOutcome::NotMine => false,
            ColorReplyOutcome::Consumed => true,
            ColorReplyOutcome::Completed => {
                let completed = self.pending_color_queries.borrow_mut().remove(0);
                if let Some(callback) = completed.on_result {
                    callback(completed.query.finish());
                }
                true
            }
        }
    }

    fn consume_terminal_color_scheme_report(&self, data: &str) -> bool {
        let Some(scheme) = parse_terminal_color_scheme_report(data) else {
            return false;
        };
        for (_, listener) in self.color_scheme_listeners.borrow().iter() {
            listener(scheme);
        }
        true
    }

    /// Route a mouse event to the topmost overlay under the pointer, else to the tree.
    ///
    /// Deviation: the original's dispatch carries capture/focus/target metadata between containers
    /// (`dispatchMouseEvent`). The port's `Component::handle_mouse` reports only handled/changed, so
    /// this dispatches to the first component that claims the event and leaves gesture capture to
    /// the renderer that owns it.
    pub fn handle_mouse(&self, event: MouseEvent, screen_x: isize, screen_y: isize) {
        if let Some(component) = self.overlay_component_at(screen_x, screen_y) {
            component.borrow_mut().handle_mouse(event);
            self.request_render(false);
            return;
        }

        let mut child_y = 0isize;
        let children: Vec<(SharedComponent, usize)> = self
            .children
            .borrow()
            .iter()
            .map(|entry| (Rc::clone(&entry.component), entry.height))
            .collect();
        for (component, height) in children {
            let height = height as isize;
            if screen_y >= child_y && screen_y < child_y + height {
                let local = MouseEvent {
                    y: screen_y - child_y,
                    ..event
                };
                component.borrow_mut().handle_mouse(local);
                self.request_render(false);
                return;
            }
            child_y += height;
        }
    }

    /// The visually topmost overlay component under the pointer, if one is there.
    ///
    /// The fullscreen renderer needs the hit test itself, not just the dispatch: whether an overlay
    /// was hit decides if scrollbar dragging and text selection run at all.
    pub fn overlay_component_at(
        &self,
        screen_x: isize,
        screen_y: isize,
    ) -> Option<SharedComponent> {
        let layouts = self.rendered_overlays.borrow();
        layouts
            .iter()
            .rev()
            .find(|layout| {
                screen_x >= layout.col as isize
                    && screen_x < (layout.col + layout.width) as isize
                    && screen_y >= layout.row as isize
                    && screen_y < (layout.row + layout.height) as isize
            })
            .map(|layout| Rc::clone(&layout.component))
    }

    /// Render every child as frame segments.
    ///
    /// A component whose output is exactly its children's output in order reports segments (see
    /// [`crate::component::Component::frame_segments`]), so the frame is a list of shared line
    /// buffers rather than one flat buffer. A renderer comparing segments by identity can skip the
    /// lines of a part that did not change; the segments concatenated are what `render` returns.
    pub fn render_segments(&self, width: usize) -> Vec<Rc<Vec<String>>> {
        let mut children = self.children.borrow_mut();
        let mut segments: Vec<Rc<Vec<String>>> = Vec::new();
        for entry in children.iter_mut() {
            let component = Rc::clone(&entry.component);
            entry.height = collect_frame_segments(&component, width, &mut segments);
        }
        segments
    }

    /// Render every child to lines.
    ///
    /// The original keeps each child's last lines and reuses the concatenation when nothing changed
    /// (`renderChildLines`); the reuse only avoids copies, so the port concatenates every frame. The
    /// per-child line count is all the mouse row mapping needs, so no second copy of the lines is
    /// kept.
    pub fn render(&self, width: usize) -> Vec<String> {
        let mut children = self.children.borrow_mut();
        // Last frame's total is the best estimate of this one's, so the buffer rarely grows.
        let estimate: usize = children.iter().map(|entry| entry.height).sum();
        let mut lines = Vec::with_capacity(estimate.max(16));
        for entry in children.iter_mut() {
            let rendered = entry.component.borrow().render(width);
            entry.height = rendered.len();
            lines.extend(rendered);
        }
        lines
    }

    /// Composite visible overlays into the rendered lines.
    pub fn composite_overlays(
        &self,
        lines: Vec<String>,
        term_width: usize,
        term_height: usize,
    ) -> Vec<String> {
        let mut result = lines;
        if self.overlay_stack.borrow().is_empty() {
            self.rendered_overlays.borrow_mut().clear();
            return result;
        }

        for entry in self.overlay_stack.borrow_mut().iter_mut() {
            entry.bounds = None;
        }

        struct Placement {
            lines: Vec<String>,
            row: usize,
            col: usize,
            width: usize,
        }

        let visible: Vec<usize> = {
            let stack = self.overlay_stack.borrow();
            let mut visible: Vec<usize> = (0..stack.len())
                .filter(|index| self.is_overlay_visible(&stack[*index]))
                .collect();
            visible.sort_by_key(|index| stack[*index].focus_order);
            visible
        };

        let mut placements: Vec<Placement> = Vec::new();
        let mut rendered_overlays: Vec<RenderedOverlay> = Vec::new();
        let mut min_lines_needed = result.len();

        for index in visible {
            // Width and max height do not depend on the overlay's own height, so size with 0 first.
            let sizing =
                self.overlay_stack.borrow()[index]
                    .geometry
                    .resolve(0, term_width, term_height);
            let component = Rc::clone(&self.overlay_stack.borrow()[index].component);
            let mut rendered = component.borrow().render(sizing.width);
            self.resolve_fake_cursors_in_place(&mut rendered);
            let mut overlay_lines = rendered;
            if let Some(max_height) = sizing.max_height {
                overlay_lines.truncate(max_height);
            }
            let layout: OverlayLayout = self.overlay_stack.borrow()[index].geometry.resolve(
                overlay_lines.len(),
                term_width,
                term_height,
            );
            if let Some(entry) = self.overlay_stack.borrow_mut().get_mut(index) {
                entry.bounds = Some(Bounds {
                    x: layout.col as isize,
                    y: layout.row as isize,
                    width: sizing.width,
                    height: overlay_lines.len(),
                });
            }
            min_lines_needed = min_lines_needed.max(layout.row + overlay_lines.len());
            rendered_overlays.push(RenderedOverlay {
                component: Rc::clone(&self.overlay_stack.borrow()[index].component),
                row: layout.row,
                col: layout.col,
                width: sizing.width,
                height: overlay_lines.len(),
            });
            placements.push(Placement {
                lines: overlay_lines,
                row: layout.row,
                col: layout.col,
                width: sizing.width,
            });
        }
        *self.rendered_overlays.borrow_mut() = rendered_overlays;

        // Pad so overlays have screen-relative positions.
        let working_height = result.len().max(term_height).max(min_lines_needed);
        result.resize(working_height, String::new());
        let viewport_start = working_height.saturating_sub(term_height);

        for placement in &placements {
            hide_images_under_overlay(
                &mut result,
                Bounds {
                    x: placement.col as isize,
                    y: placement.row as isize,
                    width: placement.width,
                    height: placement.lines.len(),
                },
                viewport_start,
            );
            for (offset, overlay_line) in placement.lines.iter().enumerate() {
                let target = viewport_start + placement.row + offset;
                if target >= result.len() {
                    break;
                }
                let line = if visible_width(overlay_line) > placement.width {
                    slice_by_column(overlay_line, 0, placement.width, true)
                } else {
                    overlay_line.clone()
                };
                result[target] = composite_line(
                    &result[target],
                    &line,
                    placement.col,
                    placement.width,
                    term_width,
                );
            }
        }

        result
    }

    /// Replace fake-cursor markers with reverse video, dropping the focused one when the real
    /// cursor is drawn there instead.
    pub fn resolve_fake_cursors(&self, lines: &[String]) -> Vec<String> {
        let mut resolved = lines.to_vec();
        self.resolve_fake_cursors_in_place(&mut resolved);
        resolved
    }

    /// [`TuiBase::resolve_fake_cursors`] without the copy: a frame that owns its lines rewrites them
    /// where they are.
    pub fn resolve_fake_cursors_in_place(&self, lines: &mut [String]) {
        let show_hardware = self.show_hardware_cursor.get();
        for line in lines.iter_mut() {
            resolve_fake_cursors_line(line, show_hardware);
        }
    }

    /// Prepare freshly rendered lines for painting: drop OSC 133 zone markers, then resolve fake
    /// cursors.
    ///
    /// Both are per-line rewrites of the same buffer and every frame needs both before anything is
    /// painted, so one pass does them together instead of walking the transcript twice.
    pub fn prepare_lines_in_place(&self, lines: &mut [String]) {
        let show_hardware = self.show_hardware_cursor.get();
        for line in lines.iter_mut() {
            crate::layout::strip_osc133_zone_prefix_in_place(line);
            resolve_fake_cursors_line(line, show_hardware);
        }
    }

    /// Turn one freshly rendered line into the line the terminal is given, and report whether it was
    /// an image line.
    ///
    /// This is the whole per-line pipeline: drop OSC 133 zone markers, resolve fake cursors, then
    /// remove cursor markers, normalize text and append the segment reset. A renderer that kept last
    /// frame's prepared lines can run it for just the lines that changed.
    #[must_use]
    pub fn prepare_line(&self, line: &str, show_hardware: bool) -> (String, bool) {
        let mut prepared = String::with_capacity(line.len() + SEGMENT_RESET.len());
        prepared.push_str(line);
        crate::layout::strip_osc133_zone_prefix_in_place(&mut prepared);
        resolve_fake_cursors_line(&mut prepared, show_hardware);
        if is_image_line(&prepared) {
            return (prepared, true);
        }
        if line_needs_rewrite(&prepared) {
            prepared = rewrite_line(&prepared);
        } else {
            prepared.push_str(SEGMENT_RESET);
        }
        (prepared, false)
    }

    /// The fake-cursor setting prepared lines depend on.
    #[must_use]
    pub fn show_hardware_cursor_setting(&self) -> bool {
        self.show_hardware_cursor.get()
    }

    /// Append the segment reset to every non-image line after removing cursor markers.
    ///
    /// A line with nothing to rewrite - no cursor marker, no tab, no Thai AM vowel - only gains the
    /// reset, which appends into its own buffer. The original builds a second string through
    /// `replace` + `normalizeTerminalOutput` + a template; the fused pass below is the same rewrite
    /// with one allocation, and the cheap test keeps it off the fast path.
    pub fn apply_line_resets(&self, lines: &mut [String]) {
        self.apply_line_resets_reporting_images(lines);
    }

    /// [`TuiBase::apply_line_resets`], reporting whether the frame held any image line.
    ///
    /// The pass has to classify every line anyway, so the renderer gets the answer for free and can
    /// skip the kitty-image bookkeeping - which scans the whole buffer again - on a frame that has
    /// no images in it.
    pub fn apply_line_resets_reporting_images(&self, lines: &mut [String]) -> bool {
        let mut saw_image = false;
        for line in lines.iter_mut() {
            if is_image_line(line) {
                saw_image = true;
                continue;
            }
            if line_needs_rewrite(line) {
                *line = rewrite_line(line);
            } else {
                line.push_str(SEGMENT_RESET);
            }
        }
        saw_image
    }

    /// Find the cursor marker in the visible viewport without changing the lines.
    ///
    /// The marker and the fake-cursor markers around it are all zero-width, so the column is the
    /// same whether it is measured before or after they are resolved.
    pub fn cursor_position(&self, lines: &[String], height: usize) -> Option<CursorPos> {
        let viewport_top = lines.len().saturating_sub(height);
        for row in (viewport_top..lines.len()).rev() {
            let Some(marker) = lines[row].find(CURSOR_MARKER) else {
                continue;
            };
            let col = visible_width(&lines[row][..marker]);
            return Some(CursorPos { row, col });
        }
        None
    }

    /// Find the cursor marker in the visible viewport, strip it, and record its position.
    pub fn extract_cursor_position(
        &self,
        lines: &mut [String],
        height: usize,
    ) -> Option<CursorPos> {
        let position = self.cursor_position(lines, height)?;
        let row = position.row;
        lines[row] = lines[row].replace(CURSOR_MARKER, "");
        Some(position)
    }

    /// Write to the terminal directly.
    pub fn write(&self, data: &str) {
        self.terminal.borrow_mut().write(data);
    }

    /// Hide the real cursor without the `stopped` guard, for a screen painting a frame.
    pub fn hide_cursor_now(&self) {
        self.terminal.borrow_mut().hide_cursor();
    }

    /// Show the real cursor without the `stopped` guard.
    pub fn show_cursor_now(&self) {
        self.terminal.borrow_mut().show_cursor();
    }

    /// Report the program status over OSC 7501.
    pub fn set_program_status(&self, status: ProgramStatus) {
        self.terminal.borrow_mut().set_program_status(status);
    }

    /// The terminal's Kitty protocol state.
    pub fn kitty_protocol_active(&self) -> bool {
        self.terminal.borrow().kitty_protocol_active()
    }

    /// Hide the real cursor while running. After `stop`, the shell owns it and it stays visible.
    pub fn hide_terminal_cursor(&self) {
        if !self.stopped.get() {
            self.terminal.borrow_mut().hide_cursor();
        }
    }

    /// Mode resets written before the terminal's own resets on an exit that skipped `stop`.
    pub fn exit_restore_prefix(&self) -> String {
        self.screen
            .borrow()
            .exit_restore_prefix(self.color_scheme_notifications.get())
    }

    /// Mode resets written after the terminal's own resets on an exit that skipped `stop`.
    pub fn exit_restore_suffix(&self) -> String {
        self.screen.borrow().exit_restore_suffix()
    }
}

impl<S: Screen + 'static> OverlayOps for RefCell<TuiBase<S>> {
    fn hide_owned_overlay(&self, component: &SharedComponent) {
        self.borrow().hide_overlay_component(component);
    }

    fn set_owned_overlay_hidden(&self, component: &SharedComponent, hidden: bool) {
        self.borrow()
            .set_overlay_component_hidden(component, hidden);
    }

    fn owned_overlay_hidden(&self, component: &SharedComponent) -> bool {
        self.borrow()
            .overlay_stack
            .borrow()
            .iter()
            .find(|entry| Rc::ptr_eq(&entry.component, component))
            .is_some_and(|entry| entry.hidden)
    }

    fn focus_owned_overlay(&self, component: &SharedComponent) {
        self.borrow().focus_overlay_component(component);
    }

    fn unfocus_owned_overlay(
        &self,
        component: &SharedComponent,
        options: Option<OverlayUnfocusOptions>,
    ) {
        self.borrow().unfocus_overlay_component(component, options);
    }

    fn owned_overlay_focused(&self, component: &SharedComponent) -> bool {
        self.borrow().overlay_is_focused(component)
    }

    fn owned_overlay_bounds(&self, component: &SharedComponent) -> Option<Bounds> {
        self.borrow().overlay_bounds(component)
    }
}

/// Whether `target` is `root` or one of its descendants.
///
/// The original asks `root instanceof Container` and walks its children. Component has no child
/// accessor, so the walk recovers `Container` through the downcast hook the trait already exposes.
fn contains_component(root: &SharedComponent, target: &SharedComponent) -> bool {
    if Rc::ptr_eq(root, target) {
        return true;
    }
    let children: Vec<SharedComponent> = {
        let mut component = root.borrow_mut();
        match component
            .as_any_mut()
            .downcast_mut::<crate::components::basic::Container>()
        {
            Some(container) => container.children().to_vec(),
            None => return false,
        }
    };
    children
        .iter()
        .any(|child| contains_component(child, target))
}

/// Drop image placements that intersect an overlay rectangle (`row` is viewport-relative).
///
/// Terminals draw images above text, so an overlay cannot paint over them; an image line under the
/// overlay is stripped of its sequences instead.
fn hide_images_under_overlay(lines: &mut [String], overlay: Bounds, viewport_start: usize) {
    if overlay.height == 0 {
        return;
    }
    // Kitty images extend downward, so an image line above the viewport can still reach into it.
    let first = viewport_start.saturating_sub(get_max_kitty_image_rows());
    for (index, line) in lines.iter_mut().enumerate().skip(first) {
        let Some(extent) = get_image_line_extent(line) else {
            continue;
        };
        let Some(end_col) = extent.end_col else {
            continue;
        };
        let first_row = index as isize + extent.first_row - viewport_start as isize;
        let last_row = index as isize + extent.last_row - viewport_start as isize;
        let overlay_first = overlay.y;
        let overlay_last = overlay.y + overlay.height as isize;
        let start_col = extent.start_col as isize;
        let end_col = end_col as isize;
        let overlaps_rows = first_row < overlay_last && last_row >= overlay_first;
        let overlaps_columns =
            start_col < overlay.x + overlay.width as isize && end_col > overlay.x;
        if overlaps_rows && overlaps_columns {
            *line = strip_image_sequences(line);
        }
    }
}

/// Resolve one line's fake-cursor markers into reverse-video runs.
fn resolve_fake_cursors_line(line: &mut String, show_hardware: bool) {
    if !line.contains(FAKE_CURSOR_START) {
        return;
    }
    let resolved = if show_hardware {
        drop_focused_fake_cursor(line)
    } else {
        line.clone()
    };
    *line = resolved
        .replace(FAKE_CURSOR_START, "\x1b[7m")
        .replace(FAKE_CURSOR_END, "\x1b[27m");
}

/// Strip the fake cursor that duplicates the real cursor drawn at the same cell.
fn drop_focused_fake_cursor(line: &str) -> String {
    // CURSOR_MARKER + FAKE_CURSOR_START + text + FAKE_CURSOR_END, replaced by marker + text.
    // Truncating the line right after the cursor cell drops the end marker, so an unterminated end
    // also counts as a match.
    let Some(marker) = line.find(CURSOR_MARKER) else {
        return line.to_string();
    };
    let after_marker = marker + CURSOR_MARKER.len();
    if !line[after_marker..].starts_with(FAKE_CURSOR_START) {
        return line.to_string();
    }
    let content_start = after_marker + FAKE_CURSOR_START.len();
    let content_end = line[content_start..]
        .find(FAKE_CURSOR_END)
        .map(|offset| content_start + offset)
        .unwrap_or(line.len());
    format!(
        "{}{}{}",
        &line[..after_marker],
        &line[content_start..content_end],
        &line[content_end..]
    )
}

/// Push a component's line segments, descending through the containers that only concatenate.
///
/// Returns the number of lines the component contributed, which the mouse row mapping needs.
fn collect_frame_segments(
    component: &SharedComponent,
    width: usize,
    segments: &mut Vec<Rc<Vec<String>>>,
) -> usize {
    let children = { component.borrow().frame_children() };
    match children {
        Some(children) => children
            .iter()
            .map(|child| collect_frame_segments(child, width, segments))
            .sum(),
        None => {
            let lines = component.borrow().render_shared(width);
            let height = lines.len();
            segments.push(lines);
            height
        }
    }
}

/// Whether [`rewrite_line`] has anything to do beyond appending the segment reset.
///
/// Every test here is a cheap scan (the `contains` calls on a one-byte needle compile to a
/// vectorized search), and the Thai test only runs for a line that is not plain ASCII.
fn line_needs_rewrite(line: &str) -> bool {
    line.contains(CURSOR_MARKER)
        || line.contains('\t')
        || (!line.is_ascii() && line.contains(['\u{0e33}', '\u{0eb3}']))
}

/// Remove cursor markers, expand tabs and normalize Thai AM vowels, then append the segment reset.
///
/// This is the single-pass equivalent of the original's `replace` + `normalizeTerminalOutput` +
/// template: escape sequences are copied whole, so a tab inside one stays untouched, exactly as
/// `normalize_terminal_output` leaves it.
fn rewrite_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len() + SEGMENT_RESET.len());
    let bytes = line.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == 0x1b {
            if line[index..].starts_with(CURSOR_MARKER) {
                index += CURSOR_MARKER.len();
                continue;
            }
            if let Some(ansi) = crate::ansi::extract_ansi_code(line, index) {
                out.push_str(ansi.code);
                index += ansi.len;
                continue;
            }
        }
        let ch = line[index..]
            .chars()
            .next()
            .expect("index is at a char boundary");
        match ch {
            '\t' => out.push_str("   "),
            '\u{0e33}' => out.push_str("\u{0e4d}\u{0e32}"),
            '\u{0eb3}' => out.push_str("\u{0ecd}\u{0eb2}"),
            _ => out.push(ch),
        }
        index += ch.len_utf8();
    }
    out.push_str(SEGMENT_RESET);
    out
}

/// A bounded output writer, mirroring `BoundedTerminalWriter`.
///
/// A full render of a long transcript can exceed a single string's practical size, so output is
/// flushed in chunks. Callers append the synchronized-output markers themselves and must call
/// `flush` at the end.
pub struct BoundedWriter<F: FnMut(&str)> {
    write: F,
    buffer: String,
    written: usize,
}

/// Chunk size for [`BoundedWriter`], matching the original's 1 MiB.
pub const MAX_WRITE_CHARS: usize = 1024 * 1024;

impl<F: FnMut(&str)> BoundedWriter<F> {
    /// A writer that sends output through `write`.
    pub fn new(write: F) -> Self {
        Self {
            write,
            buffer: String::new(),
            written: 0,
        }
    }

    /// Append output, flushing whenever a chunk fills.
    ///
    /// A multi-byte character is never split: a chunk breaks only between characters, which is what
    /// the original's UTF-16 surrogate-pair guard protects against.
    pub fn append(&mut self, value: &str) {
        for ch in value.chars() {
            if self.buffer.len() >= MAX_WRITE_CHARS {
                self.flush();
            }
            self.buffer.push(ch);
        }
    }

    /// Write the pending chunk.
    pub fn flush(&mut self) {
        if self.buffer.is_empty() {
            return;
        }
        (self.write)(&self.buffer);
        self.written += self.buffer.len();
        self.buffer.clear();
    }

    /// Total characters written, including the pending chunk.
    pub fn length(&self) -> usize {
        self.written + self.buffer.len()
    }
}

#[cfg(unix)]
mod suspend_signal {
    use std::sync::atomic::{AtomicBool, Ordering};

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    const SIGTSTP: i32 = 18;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    const SIGTSTP: i32 = 20;
    const SIG_DFL: usize = 0;

    static SUSPEND_PENDING: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }

    extern "C" fn handle_sigtstp(_sig: i32) {
        SUSPEND_PENDING.store(true, Ordering::Release);
    }

    pub fn set_listening(listen: bool) {
        let handler = if listen {
            handle_sigtstp as *const () as usize
        } else {
            SUSPEND_PENDING.store(false, Ordering::Release);
            SIG_DFL
        };
        // SAFETY: installs either an async-signal-safe atomic store handler or `SIG_DFL`.
        unsafe {
            signal(SIGTSTP, handler);
        }
    }

    pub fn take_pending() -> bool {
        SUSPEND_PENDING.swap(false, Ordering::AcqRel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::Component;
    use crate::terminal::VirtualTerminal;
    use std::any::Any;

    /// A screen that paints nothing; these tests exercise the base only.
    struct NoPaint;

    impl Screen for NoPaint {
        fn reset_render_state(&mut self) {}
        fn draw(&mut self, _base: &TuiBase<Self>) {}
    }

    struct Recorder {
        lines: Vec<String>,
        focused: bool,
        input: String,
    }

    impl Recorder {
        fn new(lines: &[&str]) -> Self {
            Self {
                lines: lines.iter().map(|line| line.to_string()).collect(),
                focused: false,
                input: String::new(),
            }
        }
    }

    impl Component for Recorder {
        fn render(&self, _width: usize) -> Vec<String> {
            self.lines.clone()
        }

        fn handle_input(&mut self, data: &str) {
            self.input.push_str(data);
        }

        fn invalidate(&mut self) {}

        fn is_focusable(&self) -> bool {
            true
        }

        fn is_focused(&self) -> bool {
            self.focused
        }

        fn set_focused(&mut self, focused: bool) {
            self.focused = focused;
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    fn shared(component: Recorder) -> SharedComponent {
        Rc::new(RefCell::new(component))
    }

    /// Read the recorder's input through the component's downcast hook.
    fn input_of(component: &SharedComponent) -> String {
        let mut component = component.borrow_mut();
        let any = component.as_any_mut();
        any.downcast_mut::<Recorder>()
            .map(|recorder| recorder.input.clone())
            .unwrap_or_default()
    }

    fn base() -> Rc<RefCell<TuiBase<NoPaint>>> {
        TuiBase::new(
            Box::new(VirtualTerminal::new(40, 10)),
            TuiMode::Regular,
            NoPaint,
        )
    }

    /// Input dispatch holds the terminal mutably for the whole pass, and a screen asks the base for its
    /// size inside that pass (`AltScreen::handle_viewport_input` -> `size`). Re-borrowing the `RefCell`
    /// there panicked on the first keystroke in fullscreen; the size is answered from the last frame.
    #[test]
    fn the_size_answers_while_the_terminal_is_borrowed() {
        let base = TuiBase::new(
            Box::new(VirtualTerminal::new(80, 24)),
            TuiMode::Fullscreen,
            NoPaint,
        );
        base.borrow().draw();
        let cell = base.borrow();
        let _guard = cell.terminal.borrow_mut();
        assert_eq!(cell.columns(), 80);
        assert_eq!(cell.rows(), 24);
    }

    #[test]
    fn children_render_in_order() {
        let base = base();
        base.borrow().add_child(shared(Recorder::new(&["one"])));
        base.borrow().add_child(shared(Recorder::new(&["two"])));
        assert_eq!(base.borrow().render(20), vec!["one", "two"]);
    }

    #[test]
    fn focus_marks_the_component_and_follows_removal() {
        let base = base();
        let child = shared(Recorder::new(&["one"]));
        base.borrow().add_child(Rc::clone(&child));
        base.borrow().set_focus(Some(Rc::clone(&child)));
        assert!(child.borrow().is_focused());

        base.borrow().remove_child(&child);
        assert!(base.borrow().get_focused_component().is_none());
        assert!(!child.borrow().is_focused());
    }

    #[test]
    fn overlays_stack_and_restore_focus() {
        let base = base();
        let root = shared(Recorder::new(&["root"]));
        base.borrow().add_child(Rc::clone(&root));
        base.borrow().set_focus(Some(Rc::clone(&root)));

        let overlay = shared(Recorder::new(&["overlay"]));
        let handle = TuiBase::show_overlay(
            &base,
            Rc::clone(&overlay),
            OverlayGeometry::default(),
            false,
            None,
        );
        assert!(handle.is_focused());

        handle.hide();
        assert!(
            base.borrow()
                .get_focused_component()
                .is_some_and(|focused| Rc::ptr_eq(&focused, &root))
        );
    }

    #[test]
    fn non_capturing_overlay_does_not_take_focus() {
        let base = base();
        let root = shared(Recorder::new(&["root"]));
        base.borrow().add_child(Rc::clone(&root));
        base.borrow().set_focus(Some(Rc::clone(&root)));
        let handle = TuiBase::show_overlay(
            &base,
            shared(Recorder::new(&["overlay"])),
            OverlayGeometry::default(),
            true,
            None,
        );
        assert!(!handle.is_focused());
        assert!(
            base.borrow()
                .get_focused_component()
                .is_some_and(|focused| Rc::ptr_eq(&focused, &root))
        );
    }

    #[test]
    fn hidden_overlay_is_not_drawn_or_focused() {
        let base = base();
        let overlay = shared(Recorder::new(&["overlay"]));
        let handle = TuiBase::show_overlay(
            &base,
            Rc::clone(&overlay),
            OverlayGeometry::default(),
            false,
            None,
        );
        handle.set_hidden(true);
        assert!(handle.is_hidden());
        assert!(!base.borrow().has_overlay());
        handle.set_hidden(false);
        assert!(base.borrow().has_overlay());
    }

    #[test]
    fn input_reaches_the_focused_component() {
        let base = base();
        let child = shared(Recorder::new(&["one"]));
        base.borrow().add_child(Rc::clone(&child));
        base.borrow().set_focus(Some(Rc::clone(&child)));
        base.borrow().handle_input("x");
        assert_eq!(input_of(&child), "x");
    }

    #[test]
    fn a_handler_may_clear_the_tree_from_inside_its_own_input() {
        // The interactive mode does exactly this: the editor's submit callback replaces the
        // transcript, which calls `clear()` and re-adds children. Two bugs met here — `handle_input`
        // held the focused component's borrow across the call, and `clear` dropped focus, which
        // borrowed it mutably again — and either one aborted with "RefCell already borrowed".
        struct Clearing {
            base: RefCell<Option<std::rc::Weak<RefCell<TuiBase<NoPaint>>>>>,
            seen: String,
        }
        impl Component for Clearing {
            fn render(&self, _width: usize) -> Vec<String> {
                vec![String::new()]
            }
            fn handle_input(&mut self, data: &str) {
                self.seen.push_str(data);
                if let Some(base) = self.base.borrow().as_ref().and_then(|weak| weak.upgrade()) {
                    // Each call takes and releases its own borrow, as a real host does: holding one
                    // across `set_focus` would re-enter the base itself and is not what this tests.
                    base.borrow().clear();
                    // `set_focus` borrows the focused component mutably, so this aborts if
                    // `handle_input` still holds that borrow.
                    base.borrow().set_focus(Some(
                        Rc::new(RefCell::new(Recorder::new(&["next"]))) as SharedComponent
                    ));
                }
            }
            fn invalidate(&mut self) {}
            fn is_focusable(&self) -> bool {
                true
            }
            fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
                self
            }
        }

        let base = base();
        let clearing: SharedComponent = Rc::new(RefCell::new(Clearing {
            base: RefCell::new(Some(Rc::downgrade(&base))),
            seen: String::new(),
        }));
        base.borrow().add_child(Rc::clone(&clearing));
        base.borrow().set_focus(Some(Rc::clone(&clearing)));
        // `TuiBase::handle_input` takes `&self`, so `base.borrow().handle_input(..)` would hold a
        // `Ref` across the entire dispatch — and the handler's own accesses would then re-enter.
        // A real host calls it through a borrow it does not otherwise hold, which is what this
        // pointer dance reproduces: take the address, drop the borrow, then call.
        let base_ptr: *const TuiBase<NoPaint> = &*base.borrow();
        // SAFETY: the `Rc` above keeps the `TuiBase` alive for this scope, and no `RefMut` into the
        // base is live at this point, so the shared reference is valid for the call.
        unsafe { &*base_ptr }.handle_input("q");
        assert!(base.borrow().children().is_empty(), "the tree was cleared");
        // The handler's own `set_focus` is what took effect, which proves the focus path ran while
        // the component's input was still being dispatched. `clear` itself left focus alone.
        assert!(
            base.borrow()
                .get_focused_component()
                .is_some_and(|focused| !Rc::ptr_eq(&focused, &clearing)),
            "the handler replaced focus, so the focus path ran during input dispatch"
        );
    }

    #[test]
    fn input_listener_can_consume_or_replace() {
        let base = base();
        let child = shared(Recorder::new(&["one"]));
        base.borrow().add_child(Rc::clone(&child));
        base.borrow().set_focus(Some(Rc::clone(&child)));

        let _remove = TuiBase::add_input_listener(
            &base,
            Box::new(|data| {
                if data == "stop" {
                    InputListenerResult::Consume
                } else {
                    InputListenerResult::Replace(format!("{data}!"))
                }
            }),
        );
        base.borrow().handle_input("go");
        assert_eq!(input_of(&child), "go!");
        base.borrow().handle_input("stop");
        assert_eq!(input_of(&child), "go!");
    }

    #[test]
    fn fake_cursor_resolves_to_reverse_video() {
        let base = base();
        let lines = vec![format!("a{}b{}c", FAKE_CURSOR_START, FAKE_CURSOR_END)];
        assert_eq!(
            base.borrow().resolve_fake_cursors(&lines),
            vec!["a\x1b[7mb\x1b[27mc"]
        );
    }

    #[test]
    fn line_resets_append_the_segment_reset() {
        let base = base();
        let mut lines = vec!["hi".to_string()];
        base.borrow().apply_line_resets(&mut lines);
        assert_eq!(lines[0], format!("hi{SEGMENT_RESET}"));
    }

    #[test]
    fn cursor_position_is_read_from_below_the_viewport_top() {
        let base = base();
        let mut lines = vec!["a".to_string(), format!("bb{CURSOR_MARKER}")];
        let position = base.borrow().extract_cursor_position(&mut lines, 10);
        assert_eq!(position, Some(CursorPos { row: 1, col: 2 }));
        assert!(!lines[1].contains(CURSOR_MARKER));
    }
    #[test]
    fn a_color_query_delivers_on_the_da1_reply() {
        let base = TuiBase::new(
            Box::new(VirtualTerminal::new(40, 10)),
            TuiMode::Regular,
            NoPaint,
        );
        let seen = Rc::new(RefCell::new(None));
        let sink = Rc::clone(&seen);
        let bytes = base.borrow().query_terminal_colors(
            Instant::now(),
            500,
            Box::new(move |colors| *sink.borrow_mut() = Some(colors)),
        );
        assert!(
            bytes.ends_with("\x1b[c"),
            "the query ends with the DA1 request"
        );

        // Replies are consumed as input, not typed into a component.
        base.borrow().handle_input("\x1b]10;rgb:ffff/ffff/ffff\x07");
        assert!(seen.borrow().is_none(), "one reply is not completion");
        base.borrow().handle_input("\x1b[?1;2c");
        let colors = seen.borrow().clone().expect("completion delivers");
        assert_eq!(colors.foreground.map(|c| c.r), Some(255.0));
    }

    #[test]
    fn a_color_query_times_out_with_whatever_arrived() {
        let base = TuiBase::new(
            Box::new(VirtualTerminal::new(40, 10)),
            TuiMode::Regular,
            NoPaint,
        );
        let seen = Rc::new(RefCell::new(None));
        let sink = Rc::clone(&seen);
        let start = Instant::now();
        base.borrow().query_terminal_colors(
            start,
            50,
            Box::new(move |colors| *sink.borrow_mut() = Some(colors)),
        );
        base.borrow().handle_input("\x1b]11;rgb:0000/0000/0000\x07");

        // Not due yet.
        assert!(!base.borrow().poll_terminal_color_queries(start));
        assert!(seen.borrow().is_none());

        assert!(
            base.borrow()
                .poll_terminal_color_queries(start + Duration::from_millis(50))
        );
        let colors = seen.borrow().clone().expect("timeout delivers");
        assert_eq!(colors.background.map(|c| c.r), Some(0.0));
        assert_eq!(colors.foreground, None);
        // A partial palette is reported as absent rather than sparse.
        assert_eq!(colors.palette, None);
    }

    #[test]
    fn a_completed_color_query_can_settle_before_its_deadline() {
        let base = TuiBase::new(
            Box::new(VirtualTerminal::new(40, 10)),
            TuiMode::Regular,
            NoPaint,
        );
        let seen = Rc::new(RefCell::new(None));
        let sink = Rc::clone(&seen);
        let start = Instant::now();
        base.borrow().query_terminal_colors(
            start,
            5000,
            Box::new(move |colors| *sink.borrow_mut() = Some(colors)),
        );
        base.borrow().handle_input("\x1b[?1;2c");
        assert!(seen.borrow().is_some(), "DA1 settles it immediately");
        // Polling again must not deliver twice.
        assert!(
            !base
                .borrow()
                .poll_terminal_color_queries(start + Duration::from_secs(10))
        );
    }
}
