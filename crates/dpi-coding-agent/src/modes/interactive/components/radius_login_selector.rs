// Animated "Sign in with Radius" menu selector, ported from
// `modes/interactive/components/radius-login-selector.ts`.

use std::any::Any;
use std::cell::Cell;
use std::time::Instant;

use dpi_tui::component::Component;
use dpi_tui::components::basic::Text;

use crate::modes::interactive::components::extension_selector::{
    ExtensionSelectorComponent, ExtensionSelectorOptions,
};
use crate::modes::interactive::components::provider_brand::radius_shimmer;
use crate::modes::interactive::theme::theme::current_theme;

/// Animated `"Sign in with Radius"` option descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RadiusOption {
    /// Full menu row label (must begin with `text`).
    pub label: String,
    /// Prefix substring rendered with the animated Radius shimmer.
    pub text: String,
}

/// Top-level `/login` menu that highlights the selected Radius option with animated shimmer colors.
pub struct RadiusLoginMenuComponent {
    inner: ExtensionSelectorComponent,
    radius_option: RadiusOption,
    animation_start: Instant,
    animating: Cell<bool>,
}

impl RadiusLoginMenuComponent {
    /// Creates a login menu selector with shimmer animation on `radius_option`.
    #[must_use]
    pub fn new(
        title: &str,
        options: Vec<String>,
        radius_option: RadiusOption,
        on_select: Box<dyn FnMut(&str)>,
        on_cancel: Box<dyn FnMut()>,
    ) -> Self {
        Self {
            inner: ExtensionSelectorComponent::new(
                title,
                options,
                on_select,
                on_cancel,
                ExtensionSelectorOptions::default(),
            ),
            radius_option,
            animation_start: Instant::now(),
            animating: Cell::new(false),
        }
    }

    /// Whether the Radius option is currently selected on screen and animating.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.animating.get()
    }
}

/// Factory helper matching `createLoginMenuSelector`.
#[must_use]
pub fn create_login_menu_selector(
    title: &str,
    options: Vec<String>,
    radius_option: RadiusOption,
    on_select: Box<dyn FnMut(&str)>,
    on_cancel: Box<dyn FnMut()>,
) -> RadiusLoginMenuComponent {
    RadiusLoginMenuComponent::new(title, options, radius_option, on_select, on_cancel)
}

impl Component for RadiusLoginMenuComponent {
    fn render(&self, width: usize) -> Vec<String> {
        let mut lines = self.inner.render(width);
        let theme = current_theme();
        let needle = format!(
            "{}{}",
            theme.fg("accent", "→ "),
            theme.fg("accent", &self.radius_option.label)
        );
        let expected_line = Text::new(needle, 1, 0, None)
            .render(width)
            .into_iter()
            .next();
        let found_idx = expected_line
            .as_ref()
            .and_then(|line| lines.iter().position(|row| row == line));
        self.animating.set(found_idx.is_some());
        if let Some(idx) = found_idx {
            let elapsed = self.animation_start.elapsed().as_secs_f64() * 1000.0;
            let shimmer = radius_shimmer(&self.radius_option.text, elapsed, &theme);
            let tail = self
                .radius_option
                .label
                .get(self.radius_option.text.len()..)
                .unwrap_or("");
            let animated_line = format!("{}{shimmer}{tail}", theme.fg("accent", "→ "));
            lines[idx] = Text::new(animated_line, 1, 0, None)
                .render(width)
                .into_iter()
                .next()
                .unwrap_or_default();
        }
        lines
    }

    fn handle_input(&mut self, data: &str) {
        self.inner.handle_input(data);
    }

    fn invalidate(&mut self) {
        self.inner.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_animating_when_radius_option_is_selected() {
        let mut menu = create_login_menu_selector(
            "Sign in",
            vec![
                "Sign in with Radius (recommended)".to_owned(),
                "Other providers".to_owned(),
            ],
            RadiusOption {
                label: "Sign in with Radius (recommended)".to_owned(),
                text: "Sign in with Radius".to_owned(),
            },
            Box::new(|_| {}),
            Box::new(|| {}),
        );
        let first = menu.render(80);
        assert!(!first.is_empty());
        assert!(menu.is_animating());

        menu.handle_input("j");
        let second = menu.render(80);
        assert!(!second.is_empty());
        assert!(!menu.is_animating());
    }
}
