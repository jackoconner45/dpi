// Sign-in URL display with clickable hyperlink and clipboard copy helper, ported from
// `modes/interactive/components/auth-url.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Text};
use dpi_tui::terminal_image::hyperlink;

use crate::modes::interactive::components::keybinding_hints::key_hint_active;
use crate::modes::interactive::theme::theme::current_theme;
use crate::modes::interactive::theme::theme_controller::ThemeTuiHost;
use crate::utils::clipboard::copy_to_clipboard;

/// Displays an authentication URL with a click hint and clipboard copy status.
pub struct AuthUrlComponent {
    url: String,
    ui: Option<Rc<dyn ThemeTuiHost>>,
    container: Container,
    hint: Rc<RefCell<Text>>,
}

impl AuthUrlComponent {
    /// Creates an auth URL block and initializes its default copy hint.
    #[must_use]
    pub fn new(url: impl Into<String>, ui: Option<Rc<dyn ThemeTuiHost>>) -> Self {
        let url = url.into();
        let theme = current_theme();
        let mut container = Container::new();
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("accent", &hyperlink(&url, &url)),
            1,
            0,
            None,
        ))) as SharedComponent);
        let hint = Rc::new(RefCell::new(Text::new(String::new(), 1, 0, None)));
        container.add_child(Rc::clone(&hint) as SharedComponent);
        let component = Self {
            url,
            ui,
            container,
            hint,
        };
        component.set_hint(&key_hint_active("app.message.copy", "to copy"));
        component
    }

    /// URL shown by this component.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    fn set_hint(&self, suffix: &str) {
        let theme = current_theme();
        let click_hint = if cfg!(target_os = "macos") {
            "Cmd+click to open"
        } else {
            "Ctrl+click to open"
        };
        let text = format!(
            "{} {} {suffix}",
            theme.fg("dim", &hyperlink(click_hint, &self.url)),
            theme.fg("dim", "•")
        );
        self.hint.borrow_mut().set_text(text);
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    /// Copy the URL to the clipboard and update the hint with success or error feedback.
    pub async fn copy(&self) {
        let theme = current_theme();
        match copy_to_clipboard(&self.url).await {
            Ok(()) => self.set_hint(&theme.fg("success", "Copied URL to clipboard")),
            Err(err) => self.set_hint(&theme.fg("error", &err)),
        }
    }
}

impl Component for AuthUrlComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_url_and_copy_hint() {
        let comp = AuthUrlComponent::new("https://example.com/auth", None);
        let rendered = comp.render(80).join("\n");
        assert!(rendered.contains("https://example.com/auth"));
        assert!(rendered.contains("to copy"));
    }
}
