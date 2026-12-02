// The interactive mode's leaf components: the ones that need nothing but `dpi-tui` and the theme.
//
// These are the pieces of the transcript frame that carry no session state - a themed line, a border,
// a spinner's frame, the keybinding hints, the logo. Grouping the leaves in one module is deliberate:
// each is a handful of lines whose whole behaviour is a `render`, and a file per spinner frame would
// be structure for its own sake. The components that carry state (a message, a tool execution, a
// selector) each get their own file.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dpi_tui::component::Component;
use dpi_tui::components::basic::{Styler, Text};

use crate::modes::interactive::theme::theme::{Theme, current_theme};

/// A line of text rebuilt from a closure whenever the theme changes.
///
/// `dpi-tui`'s `Text` keeps whatever colours its string was built with, so a theme change would leave it
/// stale. This rebuilds on `invalidate`, which the UI performs on every theme change - the original's
/// `ThemedText` for the same reason.
///
/// `Component::render` takes `&self`, so the text lives behind a `RefCell`: the render path is the only
/// thing that rebuilds it, and nothing else holds a borrow across that call.
///
/// The closure must produce the same content each time apart from colour: anything that changes must be
/// a value the closure reads, and the caller must `invalidate` after changing it.
pub struct ThemedText {
    build: Rc<dyn Fn() -> String>,
    text: RefCell<Text>,
    stale: Cell<bool>,
    padding_x: usize,
    padding_y: usize,
}

impl ThemedText {
    /// A line built by `build`, with the original's default padding of one cell on each side.
    #[must_use]
    pub fn new(build: Rc<dyn Fn() -> String>) -> Self {
        Self::with_padding(build, 1, 1)
    }

    /// The same, with explicit padding.
    #[must_use]
    pub fn with_padding(build: Rc<dyn Fn() -> String>, padding_x: usize, padding_y: usize) -> Self {
        Self {
            build,
            text: RefCell::new(Text::new(String::new(), padding_x, padding_y, None)),
            stale: Cell::new(true),
            padding_x,
            padding_y,
        }
    }
}

impl Component for ThemedText {
    fn render(&self, width: usize) -> Vec<String> {
        if self.stale.get() {
            self.stale.set(false);
            // Build outside the borrow, so a `build` that reads this component cannot re-enter it.
            let built = (self.build)();
            let mut text = self.text.borrow_mut();
            *text = Text::new(built, self.padding_x, self.padding_y, None);
        }
        self.text.borrow().render(width)
    }

    fn invalidate(&mut self) {
        self.stale.set(true);
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// A horizontal rule that fills the viewport width.
///
/// The original takes the colour as a function so an extension can pass its own; the default is the
/// theme's `border` token. Precomputing the styler keeps `render` to a repeat and a call.
pub struct DynamicBorder {
    color: Styler,
}

impl DynamicBorder {
    /// A border in `theme`'s `border` token.
    #[must_use]
    pub fn new(theme: &'static Theme) -> Self {
        Self {
            color: Rc::new(move |text: &str| theme.fg("border", text)),
        }
    }

    /// A border using the current runtime active theme.
    #[must_use]
    pub fn from_active_theme() -> Self {
        Self::themed(current_theme())
    }

    /// A border bound to an `Arc<Theme>`.
    #[must_use]
    pub fn themed(theme: std::sync::Arc<Theme>) -> Self {
        Self {
            color: Rc::new(move |text: &str| theme.fg("border", text)),
        }
    }

    /// A border in a caller's own style, which is what an extension passes.
    #[must_use]
    pub fn with_style(color: Styler) -> Self {
        Self { color }
    }
}

impl Component for DynamicBorder {
    fn render(&self, width: usize) -> Vec<String> {
        // A zero-width viewport still draws one cell: the original's `Math.max(1, width)`.
        let rule = "─".repeat(width.max(1));
        vec![(self.color)(&rule)]
    }

    fn invalidate(&mut self) {
        // Nothing cached to drop.
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_themed_line_rebuilds_once_per_invalidation() {
        let builds = Rc::new(std::cell::Cell::new(0));
        let counter = Rc::clone(&builds);
        let mut line = ThemedText::with_padding(
            Rc::new(move || {
                counter.set(counter.get() + 1);
                "hello".to_owned()
            }),
            0,
            0,
        );
        line.render(20);
        line.render(20);
        assert_eq!(builds.get(), 1, "a second render reuses the built text");
        line.invalidate();
        line.render(20);
        assert_eq!(builds.get(), 2, "invalidation rebuilds once");
    }

    #[test]
    fn a_border_fills_the_width_and_never_empties() {
        let border = DynamicBorder::new(crate::modes::interactive::theme::theme::default_theme());
        assert_eq!(border.render(4)[0].matches('─').count(), 4);
        // A zero width still produces one cell, as the original's `Math.max(1, width)` does.
        assert_eq!(border.render(0)[0].matches('─').count(), 1);
    }
}
