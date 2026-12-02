// Coding-agent custom editor wrapping `dpi_tui::components::editor::Editor` with app keybindings
// and optional top-border status embedding, ported from `modes/interactive/components/custom-editor.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use dpi_tui::EditorComponent;
use dpi_tui::component::Component;
use dpi_tui::components::editor::{
    ConfirmResult, Editor, EditorOptions, EditorTheme, TopBorderRenderer,
};
use dpi_tui::width::visible_width;

use crate::core::keybindings::KeybindingsManager;
use crate::modes::interactive::components::status_indicator::StatusIndicator;

/// Editor configuration extending [`EditorOptions`] with top-border status embedding.
#[derive(Clone, Copy, Debug, Default)]
pub struct CustomEditorOptions {
    /// Underlying `dpi-tui` editor options (`padding_x`, `autocomplete_max_visible`).
    pub editor: EditorOptions,
    /// When `true`, renders working/compaction/retry status inside the editor's top border.
    pub embed_working_status: bool,
}

/// Extension shortcut handler callback (`true` consumes the keystroke).
pub type ExtensionShortcutHandler = Box<dyn FnMut(&str) -> bool>;

/// Interactive prompt editor dispatching extension shortcuts and coding-agent keybindings.
pub struct CustomEditor {
    editor: Editor,
    keybindings: Rc<RefCell<KeybindingsManager>>,
    working_status_indicator: Option<Rc<RefCell<StatusIndicator>>>,
    embed_working_status: bool,
    action_handlers: BTreeMap<String, Box<dyn FnMut()>>,
    /// Handler for `app.interrupt` when autocomplete is closed.
    pub on_escape: Option<Box<dyn FnMut()>>,
    /// Handler for `app.exit` (`Ctrl+D`) when editor buffer is empty.
    pub on_ctrl_d: Option<Box<dyn FnMut()>>,
    /// Handler for `app.clipboard.pasteImage`.
    pub on_paste_image: Option<Box<dyn FnMut()>>,
    /// Extension shortcut interceptor; returning `true` consumes the keystroke.
    pub on_extension_shortcut: Option<ExtensionShortcutHandler>,
}

impl CustomEditor {
    /// Creates a new custom editor with `keybindings` and optional status embedding.
    #[must_use]
    pub fn new(
        theme: EditorTheme,
        keybindings: Rc<RefCell<KeybindingsManager>>,
        options: CustomEditorOptions,
    ) -> Self {
        let mut custom = Self {
            editor: Editor::new(theme, options.editor),
            keybindings,
            working_status_indicator: None,
            embed_working_status: options.embed_working_status,
            action_handlers: BTreeMap::new(),
            on_escape: None,
            on_ctrl_d: None,
            on_paste_image: None,
            on_extension_shortcut: None,
        };
        custom.sync_top_border_renderer();
        custom
    }

    /// Borrow the underlying [`Editor`] immutably.
    #[must_use]
    pub fn editor(&self) -> &Editor {
        &self.editor
    }

    /// Borrow the underlying [`Editor`] mutably.
    pub fn editor_mut(&mut self) -> &mut Editor {
        &mut self.editor
    }

    /// Whether status is embedded into the editor's top border.
    #[must_use]
    pub fn embed_working_status(&self) -> bool {
        self.embed_working_status
    }

    /// Update the embedded working status indicator (or `None` to show the plain rule).
    pub fn set_working_status_indicator(
        &mut self,
        indicator: Option<Rc<RefCell<StatusIndicator>>>,
    ) {
        self.working_status_indicator = indicator;
        self.sync_top_border_renderer();
    }

    /// Register or replace a handler for an app action (e.g. `"app.model.cycleForward"`).
    pub fn on_action(&mut self, action: impl Into<String>, handler: Box<dyn FnMut()>) {
        self.action_handlers.insert(action.into(), handler);
    }

    fn sync_top_border_renderer(&mut self) {
        if !self.embed_working_status {
            self.editor.set_top_border_renderer(None);
            return;
        }
        let Some(indicator_rc) = self.working_status_indicator.as_ref().map(Rc::clone) else {
            self.editor.set_top_border_renderer(None);
            return;
        };
        let renderer: TopBorderRenderer = Rc::new(
            move |width: usize, hidden_line_count: usize, border_color: &dyn Fn(&str) -> String| {
                if width == 0 {
                    return String::new();
                }
                let indicator = indicator_rc.borrow();
                let mut status = indicator.render_in_border(width.saturating_sub(5).max(1));
                let mut status_width = visible_width(&status);
                if status_width == 0 {
                    let rule = if hidden_line_count > 0 {
                        format!("↑ {hidden_line_count} more ")
                    } else {
                        "─".repeat(width)
                    };
                    return border_color(&rule);
                }

                let overflow_label =
                    (hidden_line_count > 0).then(|| format!(" ↑ {hidden_line_count} more "));
                let overflow_label_width = overflow_label.as_deref().map_or(0, visible_width);
                let overflow_start = width.saturating_sub(overflow_label_width) / 2;
                let can_fit_overflow = |sw: usize| -> bool {
                    overflow_label.is_some()
                        && overflow_label_width + 2 <= width
                        && overflow_start >= 4 + sw
                };

                if overflow_label.is_some() && !can_fit_overflow(status_width) {
                    status = indicator.render_spinner_in_border(width);
                    status_width = visible_width(&status);
                }

                if let Some(label) = &overflow_label
                    && can_fit_overflow(status_width)
                {
                    let left_block = 4 + status_width;
                    let mid_dashes = overflow_start.saturating_sub(left_block);
                    let right_dashes = width.saturating_sub(overflow_start + overflow_label_width);
                    return format!(
                        "{}{}{}",
                        border_color("── "),
                        status,
                        border_color(&format!(
                            " {}{label}{}",
                            "─".repeat(mid_dashes),
                            "─".repeat(right_dashes)
                        ))
                    );
                }

                if width >= status_width + 5 {
                    let right_dashes = width.saturating_sub(status_width + 4);
                    return format!(
                        "{}{}{}",
                        border_color("── "),
                        status,
                        border_color(&format!(" {}", "─".repeat(right_dashes)))
                    );
                }

                status = indicator.render_spinner_in_border(width);
                status_width = visible_width(&status);
                let prefix_width = width.saturating_sub(status_width).min(3);
                let suffix_width = width.saturating_sub(prefix_width + status_width);
                format!(
                    "{}{}{}",
                    border_color(&"─".repeat(prefix_width)),
                    status,
                    border_color(&"─".repeat(suffix_width))
                )
            },
        );
        self.editor.set_top_border_renderer(Some(renderer));
    }
}

impl Component for CustomEditor {
    fn render(&self, width: usize) -> Vec<String> {
        self.editor.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        if let Some(shortcut) = self.on_extension_shortcut.as_mut()
            && shortcut(data)
        {
            return;
        }

        let kb = Rc::clone(&self.keybindings);
        if self.editor.is_showing_autocomplete()
            && (kb.borrow().matches(data, "tui.select.pageUp")
                || kb.borrow().matches(data, "tui.select.pageDown"))
        {
            self.editor.handle_input(data);
            return;
        }

        if kb.borrow().matches(data, "app.clipboard.pasteImage") {
            if let Some(cb) = self.on_paste_image.as_mut() {
                cb();
            }
            return;
        }

        if kb.borrow().matches(data, "app.interrupt") {
            if !self.editor.is_showing_autocomplete() {
                if let Some(cb) = self.on_escape.as_mut() {
                    cb();
                    return;
                }
                if let Some(cb) = self.action_handlers.get_mut("app.interrupt") {
                    cb();
                    return;
                }
            }
            self.editor.handle_input(data);
            return;
        }

        if kb.borrow().matches(data, "app.exit") && self.editor.get_text().is_empty() {
            if let Some(cb) = self.on_ctrl_d.as_mut() {
                cb();
            } else if let Some(cb) = self.action_handlers.get_mut("app.exit") {
                cb();
            }
            return;
        }

        if kb.borrow().matches(data, "tui.editor.historyPrevious")
            || kb.borrow().matches(data, "tui.editor.historyNext")
        {
            self.editor.handle_input(data);
            return;
        }

        if kb.borrow().matches(data, "app.message.followUp")
            && self.action_handlers.contains_key("app.message.followUp")
        {
            if self.editor.confirm_autocomplete() == ConfirmResult::Applied {
                return;
            }
            if let Some(cb) = self.action_handlers.get_mut("app.message.followUp") {
                cb();
            }
            return;
        }

        let matched_action = self
            .action_handlers
            .keys()
            .find(|action| {
                action.as_str() != "app.interrupt"
                    && action.as_str() != "app.exit"
                    && action.as_str() != "app.message.followUp"
                    && kb.borrow().matches(data, action)
            })
            .cloned();
        if let Some(action) = matched_action
            && let Some(cb) = self.action_handlers.get_mut(&action)
        {
            cb();
            return;
        }

        self.editor.handle_input(data);
    }

    fn is_focusable(&self) -> bool {
        self.editor.is_focusable()
    }

    fn is_focused(&self) -> bool {
        self.editor.is_focused()
    }

    fn set_focused(&mut self, focused: bool) {
        self.editor.set_focused(focused);
    }

    fn invalidate(&mut self) {
        self.editor.invalidate();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use crate::core::keybindings::NodePlatform;
    use crate::resolve_config_value::EnvValues;

    use super::*;

    #[test]
    fn dispatches_registered_app_action_and_empty_ctrl_d() {
        let kb = Rc::new(RefCell::new(KeybindingsManager::new(
            NodePlatform::Linux,
            &EnvValues::new(),
            Vec::new(),
            None,
        )));
        let mut ed = CustomEditor::new(EditorTheme::default(), kb, CustomEditorOptions::default());
        let exited = Rc::new(Cell::new(false));
        let exited_flag = Rc::clone(&exited);
        ed.on_ctrl_d = Some(Box::new(move || exited_flag.set(true)));
        ed.handle_input("\x04");
        assert!(exited.get());

        ed.handle_input("x");
        let exited2 = Rc::new(Cell::new(false));
        let exited2_flag = Rc::clone(&exited2);
        ed.on_ctrl_d = Some(Box::new(move || exited2_flag.set(true)));
        ed.handle_input("\x04");
        assert!(!exited2.get());
    }

    #[test]
    fn app_actions_follow_the_configured_key() {
        let kb = Rc::new(RefCell::new(KeybindingsManager::new(
            NodePlatform::Linux,
            &EnvValues::new(),
            vec![(
                "app.clear".to_owned(),
                vec![dpi_tui::keys::KeyId::parse("ctrl+k").unwrap()],
            )],
            None,
        )));
        let mut editor =
            CustomEditor::new(EditorTheme::default(), kb, CustomEditorOptions::default());
        let clears = Rc::new(Cell::new(0));
        let count = Rc::clone(&clears);
        editor.on_action("app.clear", Box::new(move || count.set(count.get() + 1)));
        editor.handle_input("\x03");
        assert_eq!(clears.get(), 0);
        editor.handle_input("\x0b");
        assert_eq!(clears.get(), 1);
    }
}
