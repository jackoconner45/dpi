// First-time analytics opt-in dialog, ported from
// `modes/interactive/components/first-time-setup.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::keybindings::get_keybindings;

use crate::config::DEFAULT_APP_NAME;
use crate::modes::interactive::components::dpi_logo::{
    dpi_logo_lines, dpi_wordmark, supports_dpi_logo,
};
use crate::modes::interactive::components::keybinding_hints::{
    key_hint_active, raw_key_hint_active,
};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;

/// Question shown in the first-time setup dialog.
pub const FIRST_TIME_SETUP_QUESTION: &str = "Opt-in to anonymous usage data sharing?";

const ANALYTICS_OPTIONS: [(bool, &str); 2] =
    [(true, "Share anonymous usage data"), (false, "Don't share")];

/// Result returned when submitting the first-time setup dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FirstTimeSetupResult {
    /// Whether the user opted in to anonymous usage sharing.
    pub share_analytics: bool,
}

/// First-time setup dialog asking for anonymous telemetry consent.
pub struct FirstTimeSetupComponent {
    analytics_index: usize,
    on_submit: Box<dyn FnMut(FirstTimeSetupResult)>,
    on_cancel: Box<dyn FnMut()>,
    container: Container,
}

impl FirstTimeSetupComponent {
    /// Creates a new first-time setup prompt.
    pub fn new(
        on_submit: Box<dyn FnMut(FirstTimeSetupResult)>,
        on_cancel: Box<dyn FnMut()>,
    ) -> Self {
        let mut comp = Self {
            analytics_index: 0,
            on_submit,
            on_cancel,
            container: Container::new(),
        };
        comp.update();
        comp
    }

    fn update(&mut self) {
        self.container.clear();
        let theme = current_theme();
        self.container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let logo = if supports_dpi_logo() {
            dpi_logo_lines().join("\n")
        } else {
            dpi_wordmark()
        };
        self.container
            .add_child(Rc::new(RefCell::new(Text::new(logo, 1, 0, None))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let welcome = theme.fg(
            "accent",
            &theme.bold(&format!(
                "Welcome to {DEFAULT_APP_NAME}, the minimal coding agent."
            )),
        );
        self.container
            .add_child(Rc::new(RefCell::new(Text::new(welcome, 1, 0, None))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        self.container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("text", FIRST_TIME_SETUP_QUESTION),
            1,
            0,
            None,
        ))) as SharedComponent);
        let body = "Opting in stores a tracking identifier in settings.json and enables anonymous\nusage analytics. This helps us to better debug, reproduce, and resolve issues\nand bugs within dpi. You can observe what is shared using /privacy and make\nchanges anytime in settings.json.";
        self.container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("muted", body),
            1,
            0,
            None,
        ))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        for (i, (_, label_text)) in ANALYTICS_OPTIONS.iter().enumerate() {
            let selected = i == self.analytics_index;
            let prefix = if selected {
                theme.fg("accent", "→ ")
            } else {
                "  ".to_owned()
            };
            let label = if selected {
                theme.fg("accent", label_text)
            } else {
                theme.fg("text", label_text)
            };
            self.container.add_child(Rc::new(RefCell::new(Text::new(
                format!("{prefix}{label}"),
                1,
                0,
                None,
            ))) as SharedComponent);
        }

        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let hints = format!(
            "{}  {}  {}",
            raw_key_hint_active("↑↓", "navigate"),
            key_hint_active("tui.select.confirm", "finish"),
            key_hint_active("tui.select.cancel", "skip setup")
        );
        self.container
            .add_child(Rc::new(RefCell::new(Text::new(hints, 1, 0, None))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
    }

    fn move_selection(&mut self, delta: isize) {
        let next = (self.analytics_index as isize + delta)
            .clamp(0, (ANALYTICS_OPTIONS.len() - 1) as isize) as usize;
        self.analytics_index = next;
        self.update();
    }
}

impl Component for FirstTimeSetupComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.up") || data == "k" {
            self.move_selection(-1);
        } else if kb.matches(data, "tui.select.down") || data == "j" {
            self.move_selection(1);
        } else if kb.matches(data, "tui.select.confirm") || data == "\n" {
            (self.on_submit)(FirstTimeSetupResult {
                share_analytics: ANALYTICS_OPTIONS[self.analytics_index].0,
            });
        } else if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
        }
    }

    fn invalidate(&mut self) {
        self.update();
        self.container.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn navigates_and_submits_opt_in_choice() {
        let result = Rc::new(Cell::new(None));
        let capture = Rc::clone(&result);
        let mut comp =
            FirstTimeSetupComponent::new(Box::new(move |r| capture.set(Some(r))), Box::new(|| {}));
        assert!(
            comp.render(80)
                .join("\n")
                .contains(FIRST_TIME_SETUP_QUESTION)
        );
        comp.handle_input("j");
        comp.handle_input("\n");
        assert_eq!(
            result.get(),
            Some(FirstTimeSetupResult {
                share_analytics: false
            })
        );
    }
}
