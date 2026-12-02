// User message selector for `/fork`, ported from
// `modes/interactive/components/user-message-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::keybindings::{get_keybindings, get_select_page_index};
use dpi_tui::transform::truncate_to_width;

use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;

/// Chronological user message entry presented in the `/fork` picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserMessageItem {
    /// Entry ID in the session tree.
    pub id: String,
    /// User message text.
    pub text: String,
    /// Optional timestamp string.
    pub timestamp: Option<String>,
}

/// Interactive list of user messages from which a fork can branch.
pub struct UserMessageList {
    messages: Vec<UserMessageItem>,
    selected_index: usize,
    on_select: Box<dyn FnMut(&str)>,
    on_cancel: Box<dyn FnMut()>,
    max_visible: usize,
}

impl UserMessageList {
    /// Creates a chronological message list defaulting to `initial_selected_id` or the latest entry.
    pub fn new(
        messages: Vec<UserMessageItem>,
        initial_selected_id: Option<&str>,
        on_select: Box<dyn FnMut(&str)>,
        on_cancel: Box<dyn FnMut()>,
    ) -> Self {
        let initial_index = initial_selected_id
            .and_then(|id| messages.iter().position(|m| m.id == id))
            .unwrap_or_else(|| messages.len().saturating_sub(1));
        Self {
            messages,
            selected_index: initial_index,
            on_select,
            on_cancel,
            max_visible: 10,
        }
    }

    /// Number of messages listed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// Whether the list has no messages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    /// Currently selected entry id, if any.
    #[must_use]
    pub fn selected_id(&self) -> Option<&str> {
        self.messages
            .get(self.selected_index)
            .map(|m| m.id.as_str())
    }
}

impl Component for UserMessageList {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = current_theme();
        let mut lines = Vec::new();
        if self.messages.is_empty() {
            lines.push(theme.fg("muted", "  No user messages found"));
            return lines;
        }
        let max_start = self.messages.len().saturating_sub(self.max_visible);
        let start_index = self
            .selected_index
            .saturating_sub(self.max_visible / 2)
            .min(max_start);
        let end_index = (start_index + self.max_visible).min(self.messages.len());

        for i in start_index..end_index {
            let msg = &self.messages[i];
            let selected = i == self.selected_index;
            let normalized = msg.text.replace('\n', " ");
            let normalized = normalized.trim();
            let cursor = if selected {
                theme.fg("accent", "› ")
            } else {
                "  ".to_owned()
            };
            let max_msg_width = width.saturating_sub(2);
            let truncated = truncate_to_width(normalized, max_msg_width, "...", false);
            let msg_line = if selected {
                format!("{cursor}{}", theme.bold(&truncated))
            } else {
                format!("{cursor}{truncated}")
            };
            lines.push(msg_line);
            let meta = format!("  Message {} of {}", i + 1, self.messages.len());
            lines.push(theme.fg("muted", &meta));
            lines.push(String::new());
        }

        if start_index > 0 || end_index < self.messages.len() {
            lines.push(theme.fg(
                "muted",
                &format!("  ({}/{})", self.selected_index + 1, self.messages.len()),
            ));
        }
        lines
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.up") {
            if self.messages.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index == 0 {
                self.messages.len() - 1
            } else {
                self.selected_index - 1
            };
        } else if kb.matches(data, "tui.select.down") {
            if self.messages.is_empty() {
                return;
            }
            self.selected_index = if self.selected_index + 1 >= self.messages.len() {
                0
            } else {
                self.selected_index + 1
            };
        } else if let Some(page_index) = get_select_page_index(
            kb.as_ref(),
            data,
            self.selected_index,
            self.messages.len(),
            self.max_visible,
        ) {
            if !self.messages.is_empty() {
                self.selected_index = page_index;
            }
        } else if kb.matches(data, "tui.select.confirm") {
            if let Some(selected) = self.messages.get(self.selected_index) {
                (self.on_select)(&selected.id);
            }
        } else if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
        }
    }

    fn invalidate(&mut self) {}

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Container wrapping [`UserMessageList`] with header and borders for `/fork`.
pub struct UserMessageSelectorComponent {
    container: Container,
    message_list: Rc<RefCell<UserMessageList>>,
}

impl UserMessageSelectorComponent {
    /// Creates a selector over `messages`.
    pub fn new(
        messages: Vec<UserMessageItem>,
        on_select: Box<dyn FnMut(&str)>,
        on_cancel: Box<dyn FnMut()>,
        initial_selected_id: Option<&str>,
    ) -> Self {
        let theme = current_theme();
        let mut container = Container::new();
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.bold("Fork from Message"),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg(
                "muted",
                "Select a user message to copy the active path up to that point into a new session",
            ),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let message_list = Rc::new(RefCell::new(UserMessageList::new(
            messages,
            initial_selected_id,
            on_select,
            on_cancel,
        )));
        container.add_child(Rc::clone(&message_list) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        Self {
            container,
            message_list,
        }
    }

    /// Underlying message list component.
    #[must_use]
    pub fn message_list(&self) -> &Rc<RefCell<UserMessageList>> {
        &self.message_list
    }
}

impl Component for UserMessageSelectorComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        self.message_list.borrow_mut().handle_input(data);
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
    fn defaults_to_latest_message_and_confirms_id() {
        let picked = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&picked);
        let items = vec![
            UserMessageItem {
                id: "u1".to_owned(),
                text: "First".to_owned(),
                timestamp: None,
            },
            UserMessageItem {
                id: "u2".to_owned(),
                text: "Second".to_owned(),
                timestamp: None,
            },
        ];
        let mut comp = UserMessageSelectorComponent::new(
            items,
            Box::new(move |id| *capture.borrow_mut() = Some(id.to_owned())),
            Box::new(|| {}),
            None,
        );
        comp.handle_input("\r");
        assert_eq!(picked.borrow().as_deref(), Some("u2"));
    }
}
