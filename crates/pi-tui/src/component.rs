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

/// A normalized mouse event, in absolute layout coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseEvent {
    pub kind: MouseEventType,
    pub button: MouseButton,
    /// Absolute column within the layout.
    pub x: isize,
    /// Absolute row within the layout.
    pub y: isize,
    /// Wheel delta for `Wheel` events, in lines; positive is up.
    pub delta: isize,
    /// Width the event was dispatched with, so handlers can clamp without re-measuring.
    pub width: usize,
}

/// How a component consumed a mouse event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MouseResult {
    /// The component handled the event and it must not reach the parent.
    pub handled: bool,
    /// The component changed and the renderer should repaint.
    pub changed: bool,
}

impl MouseResult {
    /// An event that was consumed and needs a repaint.
    pub fn handled() -> Self {
        Self {
            handled: true,
            changed: true,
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

    /// Downcast hook so the renderer can recover a component's concrete type when it needs to read
    /// or write type-specific state (focus, scroll position) without the trait exposing every such
    /// method.
    fn as_any_mut(&mut self) -> &mut dyn Any;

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

/// A component that can take focus and show a hardware cursor.
///
/// A focused component emits [`CURSOR_MARKER`] where the terminal cursor belongs, and the renderer
/// moves the real cursor there so IME candidate windows land in the right place.
pub trait Focusable: Component {
    /// Whether the component currently has focus. Set by the renderer on focus changes.
    fn is_focused(&self) -> bool;

    /// Set the focused flag.
    fn set_focused(&mut self, focused: bool);
}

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
