// The handle a component holds to ask its renderer for a frame.
//
// The original components hold the `TUI` object and call `tui.requestRender()`. Rust cannot give a
// mounted component a `&mut TUI` (the component tree owns it) or a strong `Rc` (that would be a
// reference cycle), so the call is expressed as a weak callback back to whoever mounted the
// component. This is the same shape as the staged renderer's `RenderHandle` in docs/staging/tui.rs;
// that one can add the content/view distinction because it can reach `TuiBase`, while components
// only ever need "a frame is due".

use std::rc::Rc;

/// A weak request-a-frame callback, held by any component that changes outside `render`.
#[derive(Clone)]
pub struct RenderHandle {
    request: Rc<dyn Fn()>,
}

impl RenderHandle {
    /// A handle that calls `request` whenever a frame is needed.
    ///
    /// A strong `Rc` of the closure is kept rather than a `Weak`: the closure itself must be weak
    /// towards the renderer (the host builds it from `Rc::downgrade`), otherwise dropping the
    /// renderer would leave the closure alive through this handle and the component alive through
    /// the renderer.
    pub fn new(request: Rc<dyn Fn()>) -> Self {
        Self { request }
    }

    /// Ask the renderer for a frame.
    pub fn request_render(&self) {
        (self.request)();
    }
}

impl std::fmt::Debug for RenderHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RenderHandle")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn request_render_calls_the_callback() {
        let count = Rc::new(Cell::new(0));
        let handle = {
            let count = Rc::clone(&count);
            RenderHandle::new(Rc::new(move || count.set(count.get() + 1)))
        };
        handle.request_render();
        handle.request_render();
        assert_eq!(count.get(), 2);
    }
}
