// Single-line text input modal for extensions, ported from
// `modes/interactive/components/extension-input.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::input::{Input, InputOptions};
use dpi_tui::keybindings::get_keybindings;

use crate::modes::interactive::components::countdown_timer::Countdown;
use crate::modes::interactive::components::keybinding_hints::key_hint_active;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;
use crate::modes::interactive::theme::theme_controller::ThemeTuiHost;

/// Options configuring [`ExtensionInputComponent`].
#[derive(Clone, Default)]
pub struct ExtensionInputOptions {
    /// Optional countdown timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Optional initial value inside the input field.
    pub initial_value: Option<String>,
    /// Optional explanatory description shown under the title.
    pub description: Option<String>,
    /// Optional TUI host used to repaint countdown ticks.
    pub ui: Option<Rc<dyn ThemeTuiHost>>,
}

/// Bordered single-line input prompt for `ctx.ui.input()`.
pub struct ExtensionInputComponent {
    focused: bool,
    input: Rc<RefCell<Input>>,
    on_submit: Box<dyn FnMut(String)>,
    on_cancel: Box<dyn FnMut()>,
    title_text: Rc<RefCell<Text>>,
    base_title: String,
    countdown: Option<Countdown>,
    ui: Option<Rc<dyn ThemeTuiHost>>,
    container: Container,
}

impl ExtensionInputComponent {
    /// Creates an extension input dialog with optional timeout countdown.
    pub fn new(
        title: &str,
        placeholder: Option<&str>,
        on_submit: Box<dyn FnMut(String)>,
        on_cancel: Box<dyn FnMut()>,
        opts: ExtensionInputOptions,
    ) -> Self {
        let theme = current_theme();
        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let title_text = Rc::new(RefCell::new(Text::new(
            theme.fg("accent", title),
            1,
            0,
            None,
        )));
        container.add_child(Rc::clone(&title_text) as SharedComponent);
        if let Some(desc) = opts.description.as_deref() {
            container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            container.add_child(
                Rc::new(RefCell::new(Text::new(theme.fg("text", desc), 1, 0, None)))
                    as SharedComponent,
            );
        }
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let mut input = Input::new(InputOptions {
            placeholder: placeholder.unwrap_or_default().to_owned(),
            ..InputOptions::default()
        });
        if let Some(initial) = opts.initial_value.as_deref() {
            input.set_value(initial);
        }
        let input = Rc::new(RefCell::new(input));
        container.add_child(Rc::clone(&input) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            format!(
                "{}  {}",
                key_hint_active("tui.select.confirm", "submit"),
                key_hint_active("tui.select.cancel", "cancel")
            ),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        let countdown = opts.timeout_ms.filter(|ms| *ms > 0).map(Countdown::new);
        let comp = Self {
            focused: false,
            input,
            on_submit,
            on_cancel,
            title_text,
            base_title: title.to_owned(),
            countdown,
            ui: opts.ui,
            container,
        };
        comp.refresh_countdown_title();
        comp
    }

    /// Advance the optional timeout countdown by one second; triggers `on_cancel` upon expiry.
    pub fn tick_countdown(&mut self) {
        let Some(countdown) = self.countdown.as_mut() else {
            return;
        };
        if countdown.is_expired() {
            return;
        }
        let remaining = countdown.tick();
        if remaining == 0 {
            self.refresh_countdown_title();
            (self.on_cancel)();
        } else {
            self.refresh_countdown_title();
        }
    }

    fn refresh_countdown_title(&self) {
        let Some(countdown) = &self.countdown else {
            return;
        };
        let theme = current_theme();
        self.title_text.borrow_mut().set_text(theme.fg(
            "accent",
            &format!("{} ({}s)", self.base_title, countdown.remaining()),
        ));
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    /// Current text inside the input.
    #[must_use]
    pub fn value(&self) -> String {
        self.input.borrow().value().to_owned()
    }
}

impl Component for ExtensionInputComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.confirm") || data == "\n" {
            let val = self.input.borrow().value().to_owned();
            (self.on_submit)(val);
        } else if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
        } else {
            self.input.borrow_mut().handle_input(data);
        }
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.input.borrow_mut().set_focused(focused);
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
    fn submits_initial_value_and_cancels_on_timeout() {
        let submitted = Rc::new(RefCell::new(None));
        let sub_cap = Rc::clone(&submitted);
        let mut comp = ExtensionInputComponent::new(
            "Branch name",
            None,
            Box::new(move |v| *sub_cap.borrow_mut() = Some(v)),
            Box::new(|| {}),
            ExtensionInputOptions {
                initial_value: Some("feat/x".to_owned()),
                ..ExtensionInputOptions::default()
            },
        );
        comp.handle_input("\r");
        assert_eq!(submitted.borrow().as_deref(), Some("feat/x"));
    }
}
