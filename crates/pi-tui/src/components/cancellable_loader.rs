// A loader that can be cancelled with Escape, ported from components/cancellable-loader.ts.
//
// The original carries an `AbortController` so async work can observe cancellation through a
// `signal`. Rust has no portable abort signal in this crate yet, so the loader records the abort in
// `aborted()` and calls `on_abort`, and the work that was started is expected to poll that flag (or
// hold its own cancellation channel). The observable input behaviour - Escape aborts once - is the
// same.

use crate::component::{Component, MouseEvent, MouseResult};
use crate::keybindings::get_keybindings;
use crate::render_handle::RenderHandle;
use std::any::Any;

use super::loader::{Loader, LoaderIndicator};
use super::style::Painter;

/// A [`Loader`] that reports Escape as a cancellation.
pub struct CancellableLoader {
    loader: Loader,
    aborted: bool,
    /// Called when the user presses Escape.
    pub on_abort: Option<Box<dyn FnMut()>>,
}

impl CancellableLoader {
    /// A cancellable loader with the same options as [`Loader::new`].
    pub fn new(
        render_handle: Option<RenderHandle>,
        spinner_color: Painter,
        message_color: Painter,
        message: impl Into<String>,
        indicator: Option<LoaderIndicator>,
    ) -> Self {
        Self {
            loader: Loader::new(
                render_handle,
                spinner_color,
                message_color,
                message,
                indicator,
            ),
            aborted: false,
            on_abort: None,
        }
    }

    /// Whether Escape has been pressed.
    pub fn aborted(&self) -> bool {
        self.aborted
    }

    /// The wrapped loader, for reading messages and frame state.
    pub fn loader(&self) -> &Loader {
        &self.loader
    }

    /// Begin animating from the host's clock.
    pub fn start(&mut self, now_ms: u64) {
        self.loader.start(now_ms);
    }

    /// Stop animating.
    pub fn stop(&mut self) {
        self.loader.stop();
    }

    /// Replace the message.
    pub fn set_message(&mut self, message: impl Into<String>) {
        self.loader.set_message(message);
    }

    /// Replace the spinner and restart the animation.
    pub fn set_indicator(&mut self, indicator: Option<LoaderIndicator>, now_ms: u64) {
        self.loader.set_indicator(indicator, now_ms);
    }

    /// Advance frames whose deadline has passed.
    pub fn tick(&mut self, now_ms: u64) {
        self.loader.tick(now_ms);
    }

    /// Absolute time the next frame is due.
    pub fn next_deadline(&self) -> Option<u64> {
        self.loader.next_deadline()
    }

    /// Stop the animation; the original's `dispose`.
    pub fn dispose(&mut self) {
        self.loader.stop();
    }
}

impl Component for CancellableLoader {
    fn render(&self, width: usize) -> Vec<String> {
        self.loader.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        if get_keybindings().matches(data, "tui.select.cancel") {
            self.aborted = true;
            if let Some(on_abort) = self.on_abort.as_mut() {
                on_abort();
            }
        }
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        self.loader.handle_mouse(event)
    }

    fn invalidate(&mut self) {
        self.loader.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    fn loader() -> CancellableLoader {
        CancellableLoader::new(
            None,
            Rc::new(|text| text.to_string()),
            Rc::new(|text| text.to_string()),
            "Working...",
            None,
        )
    }

    #[test]
    fn escape_aborts_once_and_invokes_the_callback() {
        let mut loader = loader();
        let calls = Rc::new(std::cell::Cell::new(0));
        {
            let calls = Rc::clone(&calls);
            loader.on_abort = Some(Box::new(move || calls.set(calls.get() + 1)));
        }
        loader.handle_input("\x1b");
        loader.handle_input("\x1b");
        assert!(loader.aborted());
        assert_eq!(calls.get(), 2, "the original calls onAbort on every Escape");
    }

    #[test]
    fn other_keys_do_not_abort() {
        let mut loader = loader();
        loader.handle_input("a");
        assert!(!loader.aborted());
    }
}
