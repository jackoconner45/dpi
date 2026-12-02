// Generic string option selector for extensions, ported from
// `modes/interactive/components/extension-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::keybindings::get_keybindings;

use crate::modes::interactive::components::countdown_timer::Countdown;
use crate::modes::interactive::components::keybinding_hints::{
    key_hint_active, raw_key_hint_active,
};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;
use crate::modes::interactive::theme::theme_controller::ThemeTuiHost;

const MAX_VISIBLE: usize = 10;

/// Options configuring [`ExtensionSelectorComponent`].
#[derive(Clone, Default)]
pub struct ExtensionSelectorOptions {
    /// Optional countdown timeout in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Optional TUI host used to request redraws on timer ticks.
    pub ui: Option<Rc<dyn ThemeTuiHost>>,
    /// Optional callback fired when `app.tools.expand` is pressed.
    pub on_toggle_tools_expanded: Option<Rc<dyn Fn()>>,
    /// Optional description displayed below the title.
    pub description: Option<String>,
}

/// Interactive bordered list selector backing `ctx.ui.select()` and `ctx.ui.confirm()`.
pub struct ExtensionSelectorComponent {
    options: Vec<String>,
    selected_index: usize,
    list_container: Rc<RefCell<Container>>,
    on_select: Box<dyn FnMut(&str)>,
    on_cancel: Box<dyn FnMut()>,
    title_text: Rc<RefCell<Text>>,
    base_title: String,
    countdown: Option<Countdown>,
    ui: Option<Rc<dyn ThemeTuiHost>>,
    on_toggle_tools_expanded: Option<Rc<dyn Fn()>>,
    container: Container,
}

impl ExtensionSelectorComponent {
    /// Creates an option selector for `title` and `options`.
    pub fn new(
        title: &str,
        options: Vec<String>,
        on_select: Box<dyn FnMut(&str)>,
        on_cancel: Box<dyn FnMut()>,
        opts: ExtensionSelectorOptions,
    ) -> Self {
        let theme = current_theme();
        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let title_text = Rc::new(RefCell::new(Text::new(
            theme.fg("accent", &theme.bold(title)),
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

        let list_container = Rc::new(RefCell::new(Container::new()));
        container.add_child(Rc::clone(&list_container) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            format!(
                "{}  {}  {}",
                raw_key_hint_active("↑↓", "navigate"),
                key_hint_active("tui.select.confirm", "select"),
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
            options,
            selected_index: 0,
            list_container,
            on_select,
            on_cancel,
            title_text,
            base_title: title.to_owned(),
            countdown,
            ui: opts.ui,
            on_toggle_tools_expanded: opts.on_toggle_tools_expanded,
            container,
        };
        comp.refresh_countdown_title();
        comp.update_list();
        comp
    }

    /// Advances an active timeout countdown by one second, cancelling on expiry.
    pub fn tick_countdown(&mut self) {
        let Some(countdown) = self.countdown.as_mut() else {
            return;
        };
        if countdown.is_expired() {
            return;
        }
        let remaining = countdown.tick();
        self.refresh_countdown_title();
        if remaining == 0 {
            (self.on_cancel)();
        }
    }

    fn refresh_countdown_title(&self) {
        let Some(countdown) = &self.countdown else {
            return;
        };
        let theme = current_theme();
        self.title_text.borrow_mut().set_text(theme.fg(
            "accent",
            &theme.bold(&format!("{} ({}s)", self.base_title, countdown.remaining())),
        ));
        if let Some(ui) = &self.ui {
            ui.request_render(false);
        }
    }

    fn update_list(&self) {
        let mut list = self.list_container.borrow_mut();
        list.clear();
        let theme = current_theme();
        let max_start = self.options.len().saturating_sub(MAX_VISIBLE);
        let start_index = self
            .selected_index
            .saturating_sub(MAX_VISIBLE / 2)
            .min(max_start);
        let end_index = (start_index + MAX_VISIBLE).min(self.options.len());

        for i in start_index..end_index {
            let opt = &self.options[i];
            let selected = i == self.selected_index;
            let text = if selected {
                format!("{}{}", theme.fg("accent", "→ "), theme.fg("accent", opt))
            } else {
                format!("  {}", theme.fg("text", opt))
            };
            list.add_child(Rc::new(RefCell::new(Text::new(text, 1, 0, None))) as SharedComponent);
        }

        if start_index > 0 || end_index < self.options.len() {
            list.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg(
                    "muted",
                    &format!("  ({}/{})", self.selected_index + 1, self.options.len()),
                ),
                0,
                0,
                None,
            ))) as SharedComponent);
        }
    }
}

impl Component for ExtensionSelectorComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "app.tools.expand") {
            if let Some(toggle) = &self.on_toggle_tools_expanded {
                toggle();
            }
        } else if kb.matches(data, "tui.select.up") || data == "k" {
            self.selected_index = self.selected_index.saturating_sub(1);
            self.update_list();
        } else if kb.matches(data, "tui.select.down") || data == "j" {
            if !self.options.is_empty() {
                self.selected_index = (self.selected_index + 1).min(self.options.len() - 1);
                self.update_list();
            }
        } else if kb.matches(data, "tui.select.confirm") || data == "\n" {
            if let Some(selected) = self.options.get(self.selected_index) {
                (self.on_select)(selected);
            }
        } else if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
        }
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
    fn navigates_and_confirms_option() {
        let picked = Rc::new(RefCell::new(None));
        let cap = Rc::clone(&picked);
        let mut comp = ExtensionSelectorComponent::new(
            "Choose action",
            vec!["Allow".to_owned(), "Deny".to_owned()],
            Box::new(move |s| *cap.borrow_mut() = Some(s.to_owned())),
            Box::new(|| {}),
            ExtensionSelectorOptions::default(),
        );
        comp.handle_input("j");
        comp.handle_input("\n");
        assert_eq!(picked.borrow().as_deref(), Some("Deny"));
    }
}
