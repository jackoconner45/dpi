// Project folder trust selector, ported from
// `modes/interactive/components/trust-selector.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::keybindings::get_keybindings;

use crate::modes::interactive::components::keybinding_hints::{
    key_hint_active, raw_key_hint_active,
};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::theme::theme::current_theme;
use crate::trust_manager::{
    ProjectTrustOption, ProjectTrustStoreEntry, ProjectTrustUpdate, get_project_trust_options,
};

/// Result confirmed in [`TrustSelectorComponent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustSelection {
    /// Whether the project is trusted for this workspace/session.
    pub trusted: bool,
    /// Persistent `trust.json` updates to write.
    pub updates: Vec<ProjectTrustUpdate>,
}

fn format_decision(trust_path: Option<&str>, decision: Option<&ProjectTrustStoreEntry>) -> String {
    let Some(decision) = decision else {
        return "none".to_owned();
    };
    let label = if decision.decision {
        "trusted"
    } else {
        "untrusted"
    };
    if let Some(tp) = trust_path
        && decision.path != tp
    {
        return format!("{label} (inherited from {})", decision.path);
    }
    format!("{label} ({})", decision.path)
}

/// Interactive selector allowing users to change or reset folder trust settings.
pub struct TrustSelectorComponent {
    selected_index: usize,
    trust_options: Vec<ProjectTrustOption>,
    saved_decision: Option<ProjectTrustStoreEntry>,
    on_select: Box<dyn FnMut(TrustSelection)>,
    on_cancel: Box<dyn FnMut()>,
    container: Container,
    list_container: Rc<RefCell<Container>>,
}

impl TrustSelectorComponent {
    /// Creates a project trust selector for `cwd`.
    pub fn new(
        cwd: &str,
        saved_decision: Option<ProjectTrustStoreEntry>,
        project_trusted: bool,
        on_select: Box<dyn FnMut(TrustSelection)>,
        on_cancel: Box<dyn FnMut()>,
    ) -> Self {
        let theme = current_theme();
        let trust_options = get_project_trust_options(cwd, false);
        let selected_index = trust_options
            .iter()
            .position(|option| Self::is_saved_option(option, saved_decision.as_ref()))
            .unwrap_or(0);

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("accent", &theme.bold("Project trust")),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(
            Rc::new(RefCell::new(Text::new(theme.fg("muted", cwd), 1, 0, None))) as SharedComponent,
        );
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let saved_label = format!(
            "Saved decision: {}",
            format_decision(
                trust_options.first().and_then(|o| o.saved_path.as_deref()),
                saved_decision.as_ref()
            )
        );
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("muted", &saved_label),
            1,
            0,
            None,
        ))) as SharedComponent);
        let session_label = format!(
            "Current session: {}",
            if project_trusted {
                "trusted"
            } else {
                "untrusted"
            }
        );
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("muted", &session_label),
            1,
            0,
            None,
        ))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let list_container = Rc::new(RefCell::new(Container::new()));
        container.add_child(Rc::clone(&list_container) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        let hints = format!(
            "{}  {}  {}",
            raw_key_hint_active("↑↓", "navigate"),
            key_hint_active("tui.select.confirm", "save"),
            key_hint_active("tui.select.cancel", "cancel")
        );
        container.add_child(Rc::new(RefCell::new(Text::new(hints, 1, 0, None))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        let mut comp = Self {
            selected_index,
            trust_options,
            saved_decision,
            on_select,
            on_cancel,
            container,
            list_container,
        };
        comp.update_list();
        comp
    }

    fn is_saved_option(
        option: &ProjectTrustOption,
        saved: Option<&ProjectTrustStoreEntry>,
    ) -> bool {
        let (Some(saved_path), Some(decision)) = (option.saved_path.as_deref(), saved) else {
            return false;
        };
        decision.decision == option.trusted && decision.path == saved_path
    }

    fn update_list(&mut self) {
        let mut list = self.list_container.borrow_mut();
        list.clear();
        let theme = current_theme();
        for (i, option) in self.trust_options.iter().enumerate() {
            let selected = i == self.selected_index;
            let current = Self::is_saved_option(option, self.saved_decision.as_ref());
            let marker = if current {
                theme.fg("accent", "✓ ")
            } else {
                "  ".to_owned()
            };
            let prefix = if selected {
                theme.fg("accent", "→ ")
            } else {
                "  ".to_owned()
            };
            let label = if selected {
                theme.fg("accent", &option.label)
            } else {
                theme.fg("text", &option.label)
            };
            list.add_child(Rc::new(RefCell::new(Text::new(
                format!("{prefix}{marker}{label}"),
                1,
                0,
                None,
            ))) as SharedComponent);
        }
    }
}

impl Component for TrustSelectorComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.up") || data == "k" {
            self.selected_index = self.selected_index.saturating_sub(1);
            self.update_list();
        } else if kb.matches(data, "tui.select.down") || data == "j" {
            if !self.trust_options.is_empty() {
                self.selected_index = (self.selected_index + 1).min(self.trust_options.len() - 1);
                self.update_list();
            }
        } else if kb.matches(data, "tui.select.confirm") || data == "\n" {
            if let Some(selected) = self.trust_options.get(self.selected_index) {
                (self.on_select)(TrustSelection {
                    trusted: selected.trusted,
                    updates: selected.updates.clone(),
                });
            }
        } else if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
        }
    }

    fn invalidate(&mut self) {
        self.update_list();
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
    fn renders_options_and_confirms_selection() {
        let chosen = Rc::new(RefCell::new(None));
        let capture = Rc::clone(&chosen);
        let mut comp = TrustSelectorComponent::new(
            "/tmp/project",
            None,
            false,
            Box::new(move |s| *capture.borrow_mut() = Some(s)),
            Box::new(|| {}),
        );
        assert!(comp.render(80).join("\n").contains("Project trust"));
        comp.handle_input("\n");
        assert!(chosen.borrow().as_ref().is_some_and(|s| s.trusted));
    }
}
