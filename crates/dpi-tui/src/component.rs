// The component contract, ported from the `Component`/`Focusable`/mouse types in
// packages/tui/src/tui.ts.
//
// Placement note: the original declares these inside tui.ts next to the renderer base class. The
// port keeps them here because every component implementation and both renderers depend on them,
// and tui.ts would otherwise be the crate's hub for unrelated concerns.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

/// Mouse event kinds, matching `TuiMouseEventType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEventType {
    Press,
    Release,
    Move,
    Drag,
    Click,
    Wheel,
}

/// Mouse buttons, matching `TuiMouseButton`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    None,
}

/// A normalized mouse event.
///
/// `x`/`y` are local to the receiving component; `screen_x`/`screen_y` stay absolute so a handler can
/// hand the event to a nested component without re-translating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseEventType,
    pub button: MouseButton,
    /// Column local to the receiving component.
    pub x: isize,
    /// Row local to the receiving component.
    pub y: isize,
    /// Absolute terminal column.
    pub screen_x: isize,
    /// Absolute terminal row.
    pub screen_y: isize,
    /// Width the event was dispatched with.
    pub width: usize,
    /// Height the event was dispatched with.
    pub height: usize,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    /// Logical lines; negative scrolls up.
    pub wheel_delta: Option<isize>,
    /// Consecutive click count for `Click` events.
    pub click_count: Option<usize>,
}

impl MouseEvent {
    /// An event with no modifiers and no optional fields set.
    pub fn new(kind: MouseEventType, button: MouseButton, x: isize, y: isize) -> Self {
        Self {
            kind,
            button,
            x,
            y,
            screen_x: x,
            screen_y: y,
            width: 0,
            height: 0,
            shift: false,
            alt: false,
            ctrl: false,
            wheel_delta: None,
            click_count: None,
        }
    }

    /// The same event retargeted at a child, with its coordinates translated.
    pub fn retarget(&self, x: isize, y: isize, width: usize, height: usize) -> Self {
        Self {
            x,
            y,
            width,
            height,
            ..*self
        }
    }
}

/// How a component consumed a mouse event.
///
/// Mirrors `TuiMouseEventResult` from `tui.ts`, which has four independent signals rather than one.
/// `changed` is the port's spelling of the original's explicit `render: true`: the renderer needs a
/// repaint. `focus` and `capture` keep their original meanings and are applied by the renderer, not
/// by the component, because a component cannot reach the base's focus state on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseResult {
    /// The component handled the event and it must not reach the parent.
    pub handled: bool,
    /// The component changed and the renderer should repaint.
    ///
    /// The original also repaints unconditionally for press, click, drag and wheel events; that rule
    /// lives in the renderer, so an unhandled press still paints.
    pub changed: bool,
    /// Give keyboard focus to this component, as `TuiMouseEventResult.focus` does.
    pub focus: bool,
    /// Route the rest of the gesture (drag, release) to this component, as `capture` does.
    pub capture: bool,
}

impl MouseResult {
    /// An event that was consumed and needs a repaint.
    pub fn handled() -> Self {
        Self {
            handled: true,
            changed: true,
            focus: false,
            capture: false,
        }
    }

    /// An event that was consumed, needs a repaint, and moves keyboard focus here.
    ///
    /// This is the port of the original's `{ handled: true, focus: true }`, which every clickable
    /// component returns so a click both activates and focuses it.
    pub fn handled_with_focus() -> Self {
        Self {
            focus: true,
            ..Self::handled()
        }
    }

    /// An event that was ignored.
    pub fn ignored() -> Self {
        Self::default()
    }
}

/// A renderable, optionally interactive piece of the interface.
///
/// `render` takes the available width and returns the lines to draw. Returned lines are owned
/// strings rather than borrows so a component can hand back a cached frame without the renderer
/// having to hold a borrow across the whole paint.
pub trait Component {
    /// Render to lines for the given viewport width.
    fn render(&self, width: usize) -> Vec<String>;

    /// Handle keyboard input while focused.
    fn handle_input(&mut self, _data: &str) {}

    /// Handle a normalized mouse event.
    fn handle_mouse(&mut self, _event: MouseEvent) -> MouseResult {
        MouseResult::ignored()
    }

    /// Whether this component wants Kitty key release events. Default is to filter them out.
    fn wants_key_release(&self) -> bool {
        false
    }

    /// Whether a focused instance takes fullscreen viewport keys instead of the transcript.
    fn captures_viewport_input(&self) -> bool {
        false
    }

    /// Drop cached rendering state, e.g. after a theme change.
    fn invalidate(&mut self);

    /// The rendered lines, shared instead of copied when the component already holds them.
    ///
    /// A component that caches its output (markdown, text) returns the cache here, so a renderer
    /// does not copy every line of a long transcript on every frame. The default renders and hands
    /// back a fresh buffer, which is the same output `render` produces.
    fn render_shared(&self, width: usize) -> Rc<Vec<String>> {
        Rc::new(self.render(width))
    }

    /// The children whose output is exactly this component's output in order, if it only
    /// concatenates them.
    ///
    /// A renderer that receives children compares their rendered lines by identity between frames,
    /// so a frame that changes one part never copies the lines of the parts that stayed the same, and
    /// a nested container is descended instead of being concatenated. `None` means the component's
    /// output cannot be split that way and is rendered as one block.
    fn frame_children(&self) -> Option<Vec<SharedComponent>> {
        None
    }

    /// Whether this component can take focus.
    ///
    /// The original detects this with a `"focused" in component` type guard against a separate
    /// `Focusable` interface. Rust cannot downcast between sibling trait objects on stable, so the
    /// same capability is a pair of defaulted methods on this trait: a component that wants focus
    /// overrides both, and everything else keeps the defaults.
    fn is_focusable(&self) -> bool {
        false
    }

    /// Whether this component currently has focus.
    fn is_focused(&self) -> bool {
        false
    }

    /// Set the focused flag. Called by the renderer on focus changes.
    fn set_focused(&mut self, _focused: bool) {}

    /// Downcast hook so the renderer can recover a component's concrete type when it needs to read
    /// or write type-specific state (scroll position, editor cursor) without the trait exposing
    /// every such method.
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// The layout node this component contributes to the tree, for containers and scroll views.
    ///
    /// The original detects this by calling the `LAYOUT_NODE` symbol method on the component. A
    /// defaulted method returning `None` is the Rust equivalent: leaf components keep the default
    /// and the layout walker treats them as having intrinsic size.
    fn layout_node(&self) -> Option<crate::layout_node::LayoutNode> {
        None
    }

    /// Content width inside a scroll viewport, excluding any scrollbar.
    fn scroll_content_width(&self, width: usize) -> usize {
        width
    }

    /// Shared handle to this component, for components that must call back into the renderer.
    ///
    /// The original solves this with object references: a component holds the `TUI` and calls
    /// `tui.requestRender()`. Rust needs the ownership spelled out, so interactive components own
    /// such a handle and every component can expose one through `shared`, which is the only place
    /// the reference cycle is created.
    fn shared(&self) -> Option<SharedComponent> {
        None
    }
}

/// Shared ownership of a mounted component.
///
/// Components needing callbacks are constructed as `Rc<RefCell<T>>` and registered through this
/// alias, which is what lets the runner mutate a child while the tree holds it.
pub type SharedComponent = Rc<RefCell<dyn Component>>;

/// Zero-width APC sequence marking where the hardware cursor belongs.
pub const CURSOR_MARKER: &str = "\x1b_pi:c\x07";

/// Start of the region drawn as a fake cursor.
pub const FAKE_CURSOR_START: &str = "\x1b_pi:fc\x07";

/// End of the region drawn as a fake cursor.
pub const FAKE_CURSOR_END: &str = "\x1b_pi:/fc\x07";

/// Wrap text in fake-cursor markers.
pub fn render_fake_cursor(text: &str) -> String {
    format!("{FAKE_CURSOR_START}{text}{FAKE_CURSOR_END}")
}

/// Bounds of a rendered layout region, used to translate mouse coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bounds {
    pub x: isize,
    pub y: isize,
    pub width: usize,
    pub height: usize,
}

impl Bounds {
    /// Whether a point falls inside these bounds.
    pub fn contains(&self, x: isize, y: isize) -> bool {
        x >= self.x
            && x < self.x + self.width as isize
            && y >= self.y
            && y < self.y + self.height as isize
    }
}
