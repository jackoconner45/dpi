// A loader with a border, shown while a turn is in flight.
//
// Ported from `bordered-loader.ts`. The original composes a `Text` inside a rounded `Box`; the frame's
// colour is the theme's `borderAccent`, which is what makes it read as "working" rather than decoration.

use std::cell::RefCell;

use dpi_tui::component::Component;

use crate::modes::interactive::theme::theme::Theme;

/// A loader with a border, shown while a turn is in flight.
///
/// The original composes a `Text` inside a `Box` with a rounded frame; the frame's colour is the
/// theme's `borderAccent`, which is what makes it read as "working" rather than as decoration.
pub struct BorderedLoader {
    theme: &'static Theme,
    label: RefCell<String>,
    frame: usize,
}

impl BorderedLoader {
    /// A loader showing `label`.
    #[must_use]
    pub fn new(theme: &'static Theme, label: impl Into<String>) -> Self {
        Self {
            theme,
            label: RefCell::new(label.into()),
            frame: 0,
        }
    }

    /// Replaces the label, which the interactive mode does as a turn progresses.
    pub fn set_label(&self, label: impl Into<String>) {
        *self.label.borrow_mut() = label.into();
    }
}

impl Component for BorderedLoader {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = self.theme;
        let label = self.label.borrow();
        // One line inside a rounded frame: `╭─ label ─...─╮`, then `╰─...─╯`.
        let inner = width.saturating_sub(2);
        let title = format!(" {} ", label.trim());
        let title_width = dpi_tui::width::visible_width(&title);
        let fill = inner.saturating_sub(title_width + 1);
        let top = theme.fg("borderAccent", &format!("╭─{title}{}╮", "─".repeat(fill)));
        let bottom = theme.fg("borderAccent", &format!("╰{}╯", "─".repeat(inner)));
        vec![top, bottom]
    }

    fn invalidate(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    #[test]
    fn a_bordered_loader_draws_a_frame_around_its_label() {
        let loader = BorderedLoader::new(default_theme(), "working");
        let lines = loader.render(30);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("working"), "got {:?}", lines[0]);
        assert!(lines[0].contains('\u{256d}') && lines[0].contains('\u{256e}'));
        assert!(lines[1].contains('\u{2570}') && lines[1].contains('\u{256f}'));
    }

    #[test]
    fn a_too_narrow_frame_does_not_panic() {
        let loader = BorderedLoader::new(default_theme(), "a very long label indeed");
        let lines = loader.render(2);
        assert_eq!(lines.len(), 2);
    }
}
