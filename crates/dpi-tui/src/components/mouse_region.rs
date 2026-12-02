// Adds mouse handling to a component without changing what it renders, ported from
// components/mouse-region.ts.
//
// The original dispatches to the child first and only calls the handler when the child returned
// nothing. Rust's `handle_mouse` reports "ignored" instead of returning nothing, which is the same
// signal, so the mapping is direct.

use crate::component::{Component, MouseEvent, MouseResult, SharedComponent};
use crate::layout_node::LayoutNode;
use std::any::Any;

/// A mouse handler that runs when the wrapped component did not handle the event.
pub type MouseRegionHandler = Box<dyn FnMut(MouseEvent) -> Option<MouseResult>>;

/// Wraps a component with a fallback mouse handler.
pub struct MouseRegion {
    child: SharedComponent,
    on_mouse: MouseRegionHandler,
}

impl MouseRegion {
    /// A region around `child` whose fallback handler is `on_mouse`.
    pub fn new(child: SharedComponent, on_mouse: MouseRegionHandler) -> Self {
        Self { child, on_mouse }
    }

    /// The wrapped component.
    pub fn child(&self) -> &SharedComponent {
        &self.child
    }
}

impl Component for MouseRegion {
    fn render(&self, width: usize) -> Vec<String> {
        self.child.borrow().render(width)
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        let result = self.child.borrow_mut().handle_mouse(event);
        if result.handled {
            result
        } else {
            (self.on_mouse)(event).unwrap_or_default()
        }
    }

    fn invalidate(&mut self) {
        self.child.borrow_mut().invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    fn layout_node(&self) -> Option<LayoutNode> {
        self.child.borrow().layout_node()
    }

    fn scroll_content_width(&self, width: usize) -> usize {
        self.child.borrow().scroll_content_width(width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::MouseEventType;
    use crate::components::basic::Text;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    fn press() -> MouseEvent {
        MouseEvent::new(
            MouseEventType::Press,
            crate::component::MouseButton::Left,
            1,
            2,
        )
    }

    #[test]
    fn renders_through_to_the_child() {
        let child: SharedComponent = Rc::new(RefCell::new(Text::new("hello", 0, 0, None)));
        let region = MouseRegion::new(child, Box::new(|_| None));
        assert_eq!(region.render(10), vec!["hello     ".to_string()]);
    }

    #[test]
    fn handler_runs_only_when_the_child_ignored_the_event() {
        let calls = Rc::new(Cell::new(0));
        let child: SharedComponent = Rc::new(RefCell::new(Text::new("hello", 0, 0, None)));
        let counted = Rc::clone(&calls);
        let mut region = MouseRegion::new(
            child,
            Box::new(move |_| {
                counted.set(counted.get() + 1);
                Some(MouseResult::handled())
            }),
        );
        assert!(region.handle_mouse(press()).handled);
        assert_eq!(calls.get(), 1);

        // An unhandled handler result stays unhandled for the parent.
        let mut region = MouseRegion::new(
            Rc::new(RefCell::new(Text::new("x", 0, 0, None))),
            Box::new(|_| None),
        );
        assert!(!region.handle_mouse(press()).handled);
    }
}
