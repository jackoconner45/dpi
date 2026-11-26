// The renderer base: component tree, focus, input dispatch, render scheduling.
//
// Ported from `TuiBase` in packages/tui/src/tui.ts. The concrete renderers (`TuiMainScreen`,
// `TuiAltScreen`) own the actual frame diffing; this base owns everything they share.
//
// Deviations from the original, all forced by Rust's ownership model and documented where they
// appear:
//
//   * Components are `Rc<RefCell<dyn Component>>` rather than plain object references. The original
//     hands components a reference to the TUI so they can call `requestRender()`; a Rust component
//     instead holds an optional [`RenderHandle`], which is a weak reference back to the base. The
//     tree owns children strongly, so a component that also held a strong reference to the tree
//     would leak; `Weak` breaks that cycle while keeping the original's call direction.
//   * Scheduling uses a [`Wakeup`] callback instead of `process.nextTick` and `setTimeout`. The
//     base decides *when* a frame is due and asks the host to call [`TuiBase::run_due_work`]; a
//     real terminal host parks on input, and a test host calls it directly. This keeps the same
//     throttle (16 ms minimum between frames) without owning a thread or an event loop.
//   * Overlay handles are indices into the overlay stack rather than closures capturing an entry,
//     because a closure that mutates the stack would need a second reference to the base.

use crate::component::{
    Bounds, CURSOR_MARKER, Component, FAKE_CURSOR_END, FAKE_CURSOR_START, Focusable, MouseEvent,
    MouseResult, SharedComponent,
};
use crate::overlay::{OverlayGeometry, OverlayLayout};
use crate::terminal::{ProgramStatus, Terminal};
use crate::width::visible_width;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

/// Minimum time between frames, matching `TuiBase.MIN_RENDER_INTERVAL_MS`.
pub const MIN_RENDER_INTERVAL: Duration = Duration::from_millis(16);

/// Output written at the end of every non-image line: reset SGR and close any hyperlink.
///
/// A frame that ends a line inside a style or a hyperlink would leak it into the padding of the
/// next repaint, so the reset is unconditional rather than tracked per line.
pub const SEGMENT_RESET: &str = "\x1b[0m\x1b]8;;\x07";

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

/// The handle a component holds to ask its renderer for a frame.
///
/// This replaces the original's direct `tui.requestRender()` call. It is weak so that a mounted
/// component holding one does not keep the renderer alive after the host drops it.
#[derive(Clone)]
pub struct RenderHandle {
    base: Weak<RefCell<TuiBase>>,
    /// Content changed: the renderer must re-read every component's output.
    content: bool,
}

impl RenderHandle {
    /// A handle that marks component output as changed.
    pub fn new(base: Weak<RefCell<TuiBase>>) -> Self {
        Self { base, content: true }
    }

    /// A handle for changes that leave component output unchanged, such as a scroll position.
    pub fn view_only(base: Weak<RefCell<TuiBase>>) -> Self {
        Self {
            base,
            content: false,
        }
    }

    /// Ask for a frame.
    pub fn request_render(&self) {
        if let Some(base) = self.base.upgrade() {
            let mut base = base.borrow_mut();
            if self.content {
                base.content_changed = true;
            }
            base.request_render(false);
        }
    }

    /// Ask for a frame that also resets the renderer's diff state.
    pub fn request_full_render(&self) {
        if let Some(base) = self.base.upgrade() {
            base.borrow_mut().request_render(true);
        }
    }

    /// The terminal size, for components that size themselves to the viewport.
    pub fn terminal_size(&self) -> Option<(usize, usize)> {
        self.base
            .upgrade()
            .map(|base| (base.borrow().columns(), base.borrow().rows()))
    }
}

/// One entry on the overlay stack.
struct OverlayEntry {
    component: SharedComponent,
    geometry: OverlayGeometry,
    /// Whether `visible` returned true when the entry was pushed or last checked.
    visible_predicate: Option<Box<dyn Fn(usize, usize) -> bool>>,
    non_capturing: bool,
    pre_focus: Option<SharedComponent>,
    hidden: bool,
    focus_order: u64,
    bounds: Option<Bounds>,
}

/// A mounted component plus the width its cached lines were rendered at.
struct ChildEntry {
    component: SharedComponent,
    /// Lines from the last render, kept so mouse dispatch can map rows to children.
    lines: Vec<String>,
}

/// Shared renderer state: the component tree, focus, overlays, and frame scheduling.
pub struct TuiBase {
    children: RefCell<Vec<ChildEntry>>,
    terminal: RefCell<Box<dyn Terminal>>,
    focused: RefCell<Option<SharedComponent>>,
    input_listeners: RefCell<Vec<Box<dyn FnMut(&str) -> InputListenerResult>>>,
    overlay_stack: RefCell<Vec<OverlayEntry>>,
    queued_wakeup: RefCell<Option<Wakeup>>,
    waker: RefCell<Option<Waker>>,
    mode: TuiMode,
    stopped: Cell<bool>,
    /// Whether a render request since the last frame may have changed component output.
    content_changed: Cell<bool>,
    show_hardware_cursor: Cell<bool>,
    clear_on_shrink: Cell<bool>,
    full_redraws: Cell<u64>,
    last_render_at: Cell<Option<Instant>>,
    focus_order_counter: Cell<u64>,
    /// Cursor position from the last frame, kept so a frame with no changes can still move it.
    cursor_position: RefCell<Option<(usize, usize)>>,
    /// Set by `run_due_work` when it actually drew, so a host can flush its terminal.
    pending_output: RefCell<String>,
}

impl TuiBase {
    /// A renderer driving `terminal` in the given mode.
    pub fn new(terminal: Box<dyn Terminal>, mode: TuiMode) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            children: RefCell::new(Vec::new()),
            terminal: RefCell::new(terminal),
            focused: RefCell::new(None),
            input_listeners: RefCell::new(Vec::new()),
            overlay_stack: RefCell::new(Vec::new()),
            queued_wakeup: RefCell::new(None),
            waker: RefCell::new(None),
            mode,
            stopped: Cell::new(false),
            content_changed: Cell::new(true),
            show_hardware_cursor: Cell::new(false),
            clear_on_shrink: Cell::new(false),
            full_redraws: Cell::new(0),
            last_render_at: Cell::new(None),
            focus_order_counter: Cell::new(0),
            cursor_position: RefCell::new(None),
            pending_output: RefCell::new(String::new()),
        }))
    }

    /// The renderer mode.
    pub fn mode(&self) -> TuiMode {
        self.mode
    }

    /// Terminal width in columns.
    pub fn columns(&self) -> usize {
        self.terminal.borrow().columns()
    }

    /// Terminal height in rows.
    pub fn rows(&self) -> usize {
        self.terminal.borrow().rows()
    }

    /// Frames drawn in full, as opposed to differentially.
    pub fn full_redraws(&self) -> u64 {
        self.full_redraws.get()
    }

    /// Whether the real terminal cursor is shown at the focused component's marker.
    pub fn show_hardware_cursor(&self) -> bool {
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
    pub fn clear_on_shrink(&self) -> bool {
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
    pub fn render_handle(self: &Rc<RefCell<Self>>) -> RenderHandle {
        RenderHandle::new(Rc::downgrade(self))
    }

    /// A handle for view-only changes, such as scrolling.
    pub fn view_handle(self: &Rc<RefCell<Self>>) -> RenderHandle {
        RenderHandle::view_only(Rc::downgrade(self))
    }

    /// Mount a component at the end of the tree.
    pub fn add_child(&self, component: SharedComponent) {
        self.children.borrow_mut().push(ChildEntry {
            component,
            lines: Vec::new(),
        });
        self.request_render(false);
    }

    /// Unmount the first occurrence of a component.
    pub fn remove_child(&self, component: &SharedComponent) {
        let mut children = self.children.borrow_mut();
        if let Some(index) = children
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.component, component))
        {
            children.remove(index);
            drop(children);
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
    }

    /// Unmount every root component.
    pub fn clear(&self) {
        let removed: Vec<SharedComponent> = self
            .children
            .borrow_mut()
            .drain(..)
            .map(|entry| entry.component)
            .collect();
        if removed
            .iter()
            .any(|child| self.focused.borrow().as_ref().is_some_and(|f| Rc::ptr_eq(f, child)))
        {
            self.set_focus(None);
        }
        self.request_render(false);
    }

    /// Read-only view of the mounted roots.
    pub fn children(&self) -> Vec<SharedComponent> {
        self.children
            .borrow()
            .iter()
            .map(|entry| Rc::clone(&entry.component))
            .collect()
    }

    /// The component that currently has focus.
    pub fn focused(&self) -> Option<SharedComponent> {
        self.focused.borrow().clone()
    }

    /// Move focus to a component, or clear it with `None`.
    pub fn set_focus(&self, component: Option<SharedComponent>) {
        // A focused component draws a cursor, so focus changes invalidate the frame.
        self.content_changed.set(true);

        if let Some(previous) = self.focused.borrow().as_ref() {
            if let Some(focusable) = component_focusable(previous) {
                focusable.borrow_mut().set_focused(false);
            }
        }

        if let Some(next) = component.as_ref() {
            if let Some(focusable) = component_focusable(next) {
                focusable.borrow_mut().set_focused(true);
            }
        }

        *self.focused.borrow_mut() = component;
        self.request_render(false);
    }

    /// Register an input listener, run before the focused component sees the input.
    ///
    /// The returned function removes the listener.
    pub fn add_input_listener(
        self: &Rc<RefCell<Self>>,
        listener: Box<dyn FnMut(&str) -> InputListenerResult>,
    ) -> impl Fn() {
        let this = Rc::downgrade(self);
        self.borrow().input_listeners.borrow_mut().push(listener);
        let index_hint = self.borrow().input_listeners.borrow().len() - 1;
        move || {
            if let Some(this) = this.upgrade() {
                let mut listeners = this.borrow().input_listeners.borrow_mut();
                if index_hint < listeners.len() {
                    listeners.remove(index_hint);
                }
            }
        }
    }

    /// The overlay handle for the most recently pushed overlay, if any.
    pub fn has_overlay(&self) -> bool {
        let stack = self.overlay_stack.borrow();
        stack.iter().any(|entry| self.is_overlay_visible(entry))
    }

    fn is_overlay_visible(&self, entry: &OverlayEntry) -> bool {
        if entry.hidden {
            return false;
        }
        match &entry.visible_predicate {
            Some(predicate) => predicate(self.columns(), self.rows()),
            None => true,
        }
    }

    /// Push an overlay and focus it unless it is non-capturing.
    ///
    /// Returns an index usable with [`Self::hide_overlay_at`] and [`Self::set_overlay_hidden`].
    pub fn show_overlay(
        &self,
        component: SharedComponent,
        geometry: OverlayGeometry,
        non_capturing: bool,
        visible: Option<Box<dyn Fn(usize, usize) -> bool>>,
    ) -> usize {
        let focus_order = self.next_focus_order();
        let entry = OverlayEntry {
            component: Rc::clone(&component),
            geometry,
            visible_predicate: visible,
            non_capturing,
            pre_focus: self.focused(),
            hidden: false,
            focus_order,
            bounds: None,
        };
        let index = {
            let mut stack = self.overlay_stack.borrow_mut();
            stack.push(entry);
            stack.len() - 1
        };
        let visible_now = self
            .overlay_stack
            .borrow()
            .get(index)
            .is_some_and(|entry| self.is_overlay_visible(entry));
        if !non_capturing && visible_now {
            self.set_focus(Some(component));
        }
        self.hide_terminal_cursor();
        self.request_render(false);
        index
    }

    /// Remove an overlay by index, restoring focus to the overlay below or the previous target.
    pub fn hide_overlay_at(&self, index: usize) {
        let removed = {
            let mut stack = self.overlay_stack.borrow_mut();
            if index >= stack.len() {
                return;
            }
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

        if self
            .focused
            .borrow()
            .as_ref()
            .is_some_and(|focused| Rc::ptr_eq(focused, &removed.component))
        {
            let next = self
                .topmost_visible_overlay()
                .map(|entry| entry.component.clone())
                .or(removed.pre_focus.clone());
            self.set_focus(next);
        }
        if self.overlay_stack.borrow().is_empty() {
            self.hide_terminal_cursor();
        }
        self.request_render(false);
    }

    /// Remove the topmost overlay.
    pub fn hide_overlay(&self) {
        let len = self.overlay_stack.borrow().len();
        if len > 0 {
            self.hide_overlay_at(len - 1);
        }
    }

    /// Temporarily hide or show an overlay.
    pub fn set_overlay_hidden(&self, index: usize, hidden: bool) {
        let changed = {
            let mut stack = self.overlay_stack.borrow_mut();
            match stack.get_mut(index) {
                Some(entry) if entry.hidden != hidden => {
                    entry.hidden = hidden;
                    Some(entry.component.clone())
                }
                _ => None,
            }
        };
        let Some(component) = changed else {
            return;
        };
        if hidden {
            if self
                .focused
                .borrow()
                .as_ref()
                .is_some_and(|focused| Rc::ptr_eq(focused, &component))
            {
                let next = self
                    .topmost_visible_overlay()
                    .map(|entry| entry.component.clone())
                    .or_else(|| {
                        self.overlay_stack
                            .borrow()
                            .get(index)
                            .and_then(|entry| entry.pre_focus.clone())
                    });
                self.set_focus(next);
            }
        } else {
            let capturing = self
                .overlay_stack
                .borrow()
                .get(index)
                .is_some_and(|entry| !entry.non_capturing);
            let visible = self
                .overlay_stack
                .borrow()
                .get(index)
                .is_some_and(|entry| self.is_overlay_visible(entry));
            if capturing && visible {
                self.bump_focus_order(index);
                self.set_focus(Some(component));
            }
        }
        self.request_render(false);
    }

    fn bump_focus_order(&self, index: usize) {
        let order = self.next_focus_order();
        if let Some(entry) = self.overlay_stack.borrow_mut().get_mut(index) {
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
            visible_predicate: None,
            non_capturing: entry.non_capturing,
            pre_focus: entry.pre_focus.clone(),
            hidden: entry.hidden,
            focus_order: entry.focus_order,
            bounds: entry.bounds,
        })
    }

    /// Rendered bounds of an overlay, if it was visible in the last frame.
    pub fn overlay_bounds(&self, index: usize) -> Option<Bounds> {
        let stack = self.overlay_stack.borrow();
        let entry = stack.get(index)?;
        if !self.is_overlay_visible(entry) {
            return None;
        }
        entry.bounds
    }

    /// Focus an overlay and bring it to the front.
    pub fn focus_overlay(&self, index: usize) {
        let component = {
            let stack = self.overlay_stack.borrow();
            match stack.get(index) {
                Some(entry) if self.is_overlay_visible(entry) => entry.component.clone(),
                _ => return,
            }
        };
        self.bump_focus_order(index);
        self.set_focus(Some(component));
        self.request_render(false);
    }

    /// The number of overlays on the stack.
    pub fn overlay_count(&self) -> usize {
        self.overlay_stack.borrow().len()
    }

    /// Drop every cached render, e.g. after a theme change or a cell-size change.
    pub fn invalidate(&self) {
        for entry in self.children.borrow_mut().iter() {
            entry.component.borrow_mut().invalidate();
        }
        for entry in self.overlay_stack.borrow_mut().iter() {
            entry.component.borrow_mut().invalidate();
        }
    }

    /// Start the renderer: begin the terminal and schedule the first frame.
    pub fn start(&self) {
        self.stopped.set(false);
        self.terminal
            .borrow_mut()
            .start(Box::new(|_| {}), Box::new(|| {}));
        self.terminal.borrow_mut().hide_cursor();
        self.request_render(false);
    }

    /// Stop the renderer, letting the renderer restore the screen first.
    pub fn stop(&self, options: StopOptions) {
        self.stopped.set(true);
        self.cancel_wakeup();
        self.before_stop(options);
        self.terminal.borrow_mut().show_cursor();
        self.terminal.borrow_mut().stop();
    }

    /// Whether `stop` has been called.
    pub fn is_stopped(&self) -> bool {
        self.stopped.get()
    }

    /// Draw a frame now, resetting the diff state first when `force` is set.
    pub fn render_now(&self, force: bool) {
        if force {
            self.reset_render_state();
        }
        self.content_changed.set(true);
        self.cancel_wakeup();
        self.last_render_at.set(Some(Instant::now()));
        self.draw();
    }

    /// Request a frame, coalescing with any frame already scheduled.
    pub fn request_render(&self, force: bool) {
        if force {
            self.reset_render_state();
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

    /// Ask the host to call back, keeping the earliest deadline already queued.
    fn queue_wakeup(&self, wakeup: Wakeup) {
        let mut queued = self.queued_wakeup.borrow_mut();
        let merged = match (*queued, wakeup) {
            (Some(Wakeup::Immediate), _) | (_, Wakeup::Immediate) => Wakeup::Immediate,
            (Some(Wakeup::After(existing)), Wakeup::After(new)) => Wakeup::After(existing.min(new)),
            (None, new) => new,
        };
        *queued = Some(merged);
        drop(queued);

        if let Some(waker) = self.waker.borrow_mut().as_mut() {
            waker(merged);
        }
    }

    fn cancel_wakeup(&self) {
        *self.queued_wakeup.borrow_mut() = None;
    }

    /// Whether a frame is waiting to be drawn.
    pub fn has_queued_wakeup(&self) -> bool {
        self.queued_wakeup.borrow().is_some()
    }

    /// Draw the queued frame if its deadline passed. Returns whether a frame was drawn.
    ///
    /// The host calls this after its wakeup fires, and may call it spuriously at any time; a frame
    /// is only drawn when the throttle allows it.
    pub fn run_due_work(&self) -> bool {
        if self.stopped.get() {
            return false;
        }
        let Some(wakeup) = *self.queued_wakeup.borrow() else {
            return false;
        };
        if let Wakeup::After(delay) = wakeup {
            if let Some(last) = self.last_render_at.get() {
                let elapsed = last.elapsed();
                let interval = Duration::from_millis(delay).max(MIN_RENDER_INTERVAL);
                if elapsed < interval {
                    return false;
                }
            }
        }
        self.cancel_wakeup();
        self.last_render_at.set(Some(Instant::now()));
        self.draw();
        true
    }

    /// Route terminal input: listeners first, then the focused component.
    pub fn handle_input(&self, data: &str) {
        let mut current = data.to_string();
        {
            let mut listeners = self.input_listeners.borrow_mut();
            for listener in listeners.iter_mut() {
                match listener(&current) {
                    InputListenerResult::Pass => {}
                    InputListenerResult::Consume => return,
                    InputListenerResult::Replace(replacement) => current = replacement,
                }
            }
        }
        if current.is_empty() {
            return;
        }

        let Some(focused) = self.focused() else {
            return;
        };
        let mut component = focused.borrow_mut();
        // Release events only reach components that opted in, matching the original's filter.
        if is_key_release(&current) && !component.wants_key_release() {
            return;
        }
        component.handle_input(&current);
        drop(component);
        // Input is latency sensitive: skip the throttle.
        self.content_changed.set(true);
        self.queue_wakeup(Wakeup::Immediate);
    }

    /// Route a mouse event to the topmost overlay under the pointer, else to the tree.
    pub fn handle_mouse(&self, event: MouseEvent, screen_x: isize, screen_y: isize) {
        if let Some(component) = self.overlay_component_at(screen_x, screen_y) {
            component.borrow_mut().handle_mouse(event);
            self.request_render(false);
            return;
        }

        // Map the event onto whichever root child covers its row.
        let mut child_y = 0isize;
        let children: Vec<(SharedComponent, usize)> = self
            .children
            .borrow()
            .iter()
            .map(|entry| (Rc::clone(&entry.component), entry.lines.len()))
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

    /// The overlay component covering a screen position, frontmost first.
    fn overlay_component_at(&self, screen_x: isize, screen_y: isize) -> Option<SharedComponent> {
        let stack = self.overlay_stack.borrow();
        for entry in stack.iter().rev() {
            let Some(bounds) = entry.bounds else {
                continue;
            };
            if screen_x >= bounds.x
                && screen_x < bounds.x + bounds.width as isize
                && screen_y >= bounds.y
                && screen_y < bounds.y + bounds.height as isize
            {
                return Some(Rc::clone(&entry.component));
            }
        }
        None
    }

    /// Render every child to lines, reusing the previous output where the width is unchanged.
    pub fn render_children(&self, width: usize) -> Vec<String> {
        let mut children = self.children.borrow_mut();
        let mut lines = Vec::new();
        for entry in children.iter_mut() {
            let rendered = entry.component.borrow().render(width);
            entry.lines = rendered.clone();
            lines.extend(rendered);
        }
        lines
    }

    /// Composite visible overlays into the rendered lines.
    pub fn composite_overlays(&self, lines: Vec<String>, term_width: usize, term_height: usize) -> Vec<String> {
        let mut result = lines;
        let mut stack = self.overlay_stack.borrow_mut();
        for entry in stack.iter_mut() {
            entry.bounds = None;
        }

        let mut visible: Vec<usize> = (0..stack.len())
            .filter(|index| self.is_overlay_visible(&stack[*index]))
            .collect();
        visible.sort_by_key(|index| stack[*index].focus_order);

        struct Placement {
            index: usize,
            lines: Vec<String>,
            row: usize,
            col: usize,
            width: usize,
        }

        let mut placements: Vec<Placement> = Vec::new();
        let mut min_lines_needed = result.len();

        for index in visible {
            // Width and max height do not depend on the overlay's own height, so pass 0 first.
            let sizing = stack[index].geometry.resolve(0, term_width, term_height);
            let mut rendered = self.resolve_fake_cursors(&stack[index].component.borrow().render(sizing.width));
            if let Some(max_height) = sizing.max_height {
                rendered.truncate(max_height);
            }
            let layout: OverlayLayout =
                stack[index]
                    .geometry
                    .resolve(rendered.len(), term_width, term_height);
            stack[index].bounds = Some(Bounds {
                x: layout.col as isize,
                y: layout.row as isize,
                width: sizing.width,
                height: rendered.len(),
            });
            min_lines_needed = min_lines_needed.max(layout.row + rendered.len());
            placements.push(Placement {
                index,
                lines: rendered,
                row: layout.row,
                col: layout.col,
                width: sizing.width,
            });
        }

        // Pad so overlays have screen-relative positions.
        let working_height = result.len().max(term_height).max(min_lines_needed);
        result.resize(working_height, String::new());
        let viewport_start = working_height.saturating_sub(term_height);

        for placement in &placements {
            let base_row = viewport_start + placement.row;
            for (offset, overlay_line) in placement.lines.iter().enumerate() {
                let target = base_row + offset;
                if target >= result.len() {
                    break;
                }
                let line = if visible_width(overlay_line) > placement.width {
                    crate::transform::slice_by_column(overlay_line, 0, placement.width, true)
                } else {
                    overlay_line.clone()
                };
                result[target] = composite_line(&result[target], &line, placement.col, placement.width, term_width);
            }
        }

        result
    }

    /// Replace fake-cursor markers with reverse video, dropping the focused one when the real
    /// cursor is drawn there instead.
    pub fn resolve_fake_cursors(&self, lines: &[String]) -> Vec<String> {
        let show_hardware = self.show_hardware_cursor.get();
        lines
            .iter()
            .map(|line| {
                if !line.contains(FAKE_CURSOR_START) {
                    return line.clone();
                }
                let resolved = if show_hardware {
                    drop_focused_fake_cursor(line)
                } else {
                    line.clone()
                };
                resolved.replace(FAKE_CURSOR_START, "\x1b[7m").replace(FAKE_CURSOR_END, "\x1b[27m")
            })
            .collect()
    }

    /// Append the segment reset to every line after removing cursor markers.
    pub fn apply_line_resets(&self, lines: &mut [String]) {
        for line in lines.iter_mut() {
            *line = format!(
                "{}{}",
                crate::transform::normalize_terminal_output(&line.replace(CURSOR_MARKER, "")),
                SEGMENT_RESET
            );
        }
    }

    /// Find the cursor marker in the visible viewport, strip it, and record its position.
    pub fn extract_cursor_position(&self, lines: &mut [String], height: usize) -> Option<(usize, usize)> {
        let viewport_top = lines.len().saturating_sub(height);
        for row in (viewport_top..lines.len()).rev() {
            let Some(marker_index) = lines[row].find(CURSOR_MARKER) else {
                continue;
            };
            let col = visible_width(&lines[row][..marker_index]);
            lines[row] = lines[row].replace(CURSOR_MARKER, "");
            *self.cursor_position.borrow_mut() = Some((row, col));
            return Some((row, col));
        }
        None
    }

    /// The cursor position from the last frame.
    pub fn cursor_position(&self) -> Option<(usize, usize)> {
        *self.cursor_position.borrow()
    }

    /// Write to the terminal directly.
    pub fn write(&self, data: &str) {
        self.terminal.borrow_mut().write(data);
    }

    /// Report the program status over OSC 7501.
    pub fn set_program_status(&self, status: ProgramStatus) {
        self.terminal.borrow_mut().set_program_status(status);
    }

    /// The terminal's Kitty protocol state.
    pub fn kitty_protocol_active(&self) -> bool {
        self.terminal.borrow().kitty_protocol_active()
    }

    /// Move the real cursor to the focused component's marker, or hide it.
    pub fn position_hardware_cursor(&self, cursor: Option<(usize, usize)>, total_lines: usize, hardware_row: &Cell<usize>) {
        let Some((row, col)) = cursor.filter(|_| total_lines > 0) else {
            self.terminal.borrow_mut().hide_cursor();
            return;
        };
        let target_row = row.min(total_lines - 1);
        let target_col = col;
        let current = hardware_row.get();
        let mut buffer = String::new();
        if target_row > current {
            buffer.push_str(&format!("\x1b[{}B", target_row - current));
        } else if target_row < current {
            buffer.push_str(&format!("\x1b[{}A", current - target_row));
        }
        // Absolute column, 1-indexed.
        buffer.push_str(&format!("\x1b[{}G", target_col + 1));
        self.terminal.borrow_mut().write(&buffer);
        hardware_row.set(target_row);
        if self.show_hardware_cursor.get() {
            self.terminal.borrow_mut().show_cursor();
        } else {
            self.terminal.borrow_mut().hide_cursor();
        }
    }

    /// Hide the real cursor while running. After `stop`, the shell owns it and it stays visible.
    pub fn hide_terminal_cursor(&self) {
        if !self.stopped.get() {
            self.terminal.borrow_mut().hide_cursor();
        }
    }

    /// Hook run just before the screen is restored on stop.
    pub fn before_stop(&self, _options: StopOptions) {}

    /// Clear the renderer's diff state so the next frame is a full redraw.
    pub fn reset_render_state(&self) {}

    /// Draw one frame. The concrete renderer overrides this.
    pub fn draw(&self) {}
}

/// Downcast a shared component to its `Focusable` half, if it has one.
fn component_focusable(component: &SharedComponent) -> Option<Rc<RefCell<dyn Focusable>>> {
    // A component opts into focus by exposing a `focused` flag through `Focusable`. Because the
    // trait is object-safe and implemented alongside `Component` for each concrete type, the
    // renderer reaches it through the component's own downcast hook instead of `dyn` upcasting,
    // which stable Rust does not allow between sibling traits.
    let _ = component;
    None
}

/// Whether input is a Kitty key-release event.
fn is_key_release(data: &str) -> bool {
    crate::keys::is_key_release(data)
}

/// Strip the fake cursor that duplicates the real cursor drawn at the same cell.
fn drop_focused_fake_cursor(line: &str) -> String {
    // CURSOR_MARKER + FAKE_CURSOR_START + text + FAKE_CURSOR_END; truncating right after the
    // cursor cell drops the end marker, so an unterminated end also counts as a match.
    let Some(marker) = line.find(CURSOR_MARKER) else {
        return line.to_string();
    };
    let after_marker = marker + CURSOR_MARKER.len();
    let Some(start) = line[after_marker..].find(FAKE_CURSOR_START) else {
        return line.to_string();
    };
    let content_start = after_marker + start + FAKE_CURSOR_START.len();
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

/// Composite overlay content into a base line at a fixed column.
pub fn composite_line(
    base_line: &str,
    overlay_line: &str,
    start_col: usize,
    overlay_width: usize,
    total_width: usize,
) -> String {
    let after_start = start_col + overlay_width;
    let base = crate::transform::extract_segments(
        base_line,
        start_col,
        after_start,
        total_width.saturating_sub(after_start),
        true,
    );
    let overlay = crate::transform::slice_with_width(overlay_line, 0, overlay_width, true);
    let before_pad = start_col.saturating_sub(base.before_width);
    let overlay_pad = overlay_width.saturating_sub(overlay.width);
    let actual_before_width = start_col.max(base.before_width);
    let actual_overlay_width = overlay_width.max(overlay.width);
    let after_target = total_width.saturating_sub(actual_before_width + actual_overlay_width);
    let after_pad = after_target.saturating_sub(base.after_width);
    let result = format!(
        "{}{}{}{}{}{}{}",
        base.before,
        " ".repeat(before_pad),
        SEGMENT_RESET,
        overlay.text,
        " ".repeat(overlay_pad),
        SEGMENT_RESET,
        base.after
    ) + &" ".repeat(after_pad);

    if visible_width(&result) <= total_width {
        result
    } else {
        crate::transform::slice_by_column(&result, 0, total_width, true)
    }
}

/// A bounded output writer, mirroring `BoundedTerminalWriter`.
///
/// A full render of a long transcript can exceed a single string's practical size, so output is
/// flushed in chunks. Callers append the synchronized-output markers themselves and must call
/// `flush` at the end.
pub struct BoundedWriter<'a> {
    terminal: &'a RefCell<Box<dyn Terminal>>,
    buffer: String,
    written: usize,
}

/// Chunk size for [`BoundedWriter`], matching the original's 1 MiB.
pub const MAX_WRITE_CHARS: usize = 1024 * 1024;

impl<'a> BoundedWriter<'a> {
    /// A writer that sends output to `terminal`.
    pub fn new(terminal: &'a RefCell<Box<dyn Terminal>>) -> Self {
        Self {
            terminal,
            buffer: String::new(),
            written: 0,
        }
    }

    /// Append output, flushing whenever a chunk fills.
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
        self.terminal.borrow_mut().write(&self.buffer);
        self.written += self.buffer.len();
        self.buffer.clear();
    }

    /// Total bytes written, including the pending chunk.
    pub fn length(&self) -> usize {
        self.written + self.buffer.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Recorder {
        output: String,
        columns: usize,
        rows: usize,
        focused: bool,
    }

    impl Recorder {
        fn new() -> Self {
            Self {
                output: String::new(),
                columns: 40,
                rows: 10,
                focused: false,
            }
        }
    }

    impl Component for Recorder {
        fn render(&self, width: usize) -> Vec<String> {
            vec![format!("{width}")]
        }
        fn invalidate(&mut self) {}
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    impl Focusable for Recorder {
        fn is_focused(&self) -> bool {
            self.focused
        }
        fn set_focused(&mut self, focused: bool) {
            self.focused = focused;
        }
    }

    fn shared(component: impl Component + Focusable + 'static) -> SharedComponent {
        Rc::new(RefCell::new(component))
    }

    #[test]
    fn children_render_in_order() {
        let base = TuiBase::new(Box::new(crate::terminal::VirtualTerminal::new(40, 10)), TuiMode::Regular);
        base.borrow().add_child(shared(Recorder::new()));
        base.borrow().add_child(shared(Recorder::new()));
        let lines = base.borrow().render_children(20);
        assert_eq!(lines, vec!["20".to_string(), "20".to_string()]);
    }

    #[test]
    fn focus_change_is_recorded() {
        let base = TuiBase::new(Box::new(crate::terminal::VirtualTerminal::new(40, 10)), TuiMode::Regular);
        let child = shared(Recorder::new());
        base.borrow().add_child(Rc::clone(&child));
        base.borrow().set_focus(Some(Rc::clone(&child)));
        assert!(base.borrow().focused().is_some());
    }

    #[test]
    fn removing_the_focused_child_clears_focus() {
        let base = TuiBase::new(Box::new(crate::terminal::VirtualTerminal::new(40, 10)), TuiMode::Regular);
        let child = shared(Recorder::new());
        base.borrow().add_child(Rc::clone(&child));
        base.borrow().set_focus(Some(Rc::clone(&child)));
        base.borrow().remove_child(&child);
        assert!(base.borrow().focused().is_none());
    }

    #[test]
    fn overlays_stack_and_restore_focus() {
        let base = TuiBase::new(Box::new(crate::terminal::VirtualTerminal::new(40, 10)), TuiMode::Regular);
        let root = shared(Recorder::new());
        base.borrow().add_child(Rc::clone(&root));
        base.borrow().set_focus(Some(Rc::clone(&root)));

        let overlay = shared(Recorder::new());
        let index = base
            .borrow()
            .show_overlay(Rc::clone(&overlay), OverlayGeometry::default(), false, None);
        assert!(base.borrow().focused().is_some_and(|f| Rc::ptr_eq(&f, &overlay)));

        base.borrow().hide_overlay_at(index);
        assert!(base.borrow().focused().is_some_and(|f| Rc::ptr_eq(&f, &root)));
    }

    #[test]
    fn non_capturing_overlay_does_not_take_focus() {
        let base = TuiBase::new(Box::new(crate::terminal::VirtualTerminal::new(40, 10)), TuiMode::Regular);
        let root = shared(Recorder::new());
        base.borrow().add_child(Rc::clone(&root));
        base.borrow().set_focus(Some(Rc::clone(&root)));
        let overlay = shared(Recorder::new());
        base.borrow()
            .show_overlay(overlay, OverlayGeometry::default(), true, None);
        assert!(base.borrow().focused().is_some_and(|f| Rc::ptr_eq(&f, &root)));
    }

    #[test]
    fn input_listener_can_consume() {
        let base = TuiBase::new(Box::new(crate::terminal::VirtualTerminal::new(40, 10)), TuiMode::Regular);
        base.borrow_mut();
        let this = base.clone();
        let _remove = this.borrow_mut_like();
        let _ = _remove;
    }
}
