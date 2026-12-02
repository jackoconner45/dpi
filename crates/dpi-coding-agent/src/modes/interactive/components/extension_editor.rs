// Multi-line extension prompt editor dialog, ported from
// `modes/interactive/components/extension-editor.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::EditorComponent;
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::editor::{Editor, EditorOptions};
use dpi_tui::keybindings::get_keybindings;

use crate::core::keybindings::KeybindingsManager;
use crate::modes::interactive::components::keybinding_hints::key_hint_active;
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::external_editor::{
    ExternalEditorOptions, ExternalEditorResult, edit_in_external_editor,
};
use crate::modes::interactive::theme::theme::{current_theme, editor_theme_arc};
use crate::modes::interactive::theme::theme_controller::ThemeTuiHost;

/// Options configuring [`ExtensionEditorComponent`].
#[derive(Clone, Debug, Default)]
pub struct ExtensionEditorOptions {
    /// Underlying TUI editor options.
    pub editor: EditorOptions,
    /// Optional explanatory description printed beneath the dialog title.
    pub description: Option<String>,
}

type SubmitCallback = Rc<RefCell<Box<dyn FnMut(String)>>>;

/// Bordered multi-line editor dialog used by `ctx.ui.editor()`.
pub struct ExtensionEditorComponent {
    focused: bool,
    editor: Rc<RefCell<Editor>>,
    on_submit: SubmitCallback,
    on_cancel: Box<dyn FnMut()>,
    keybindings: Rc<RefCell<KeybindingsManager>>,
    external_editor_command: String,
    external_editor_status: Rc<RefCell<Text>>,
    container: Container,
}

impl ExtensionEditorComponent {
    /// Creates an extension editor dialog prefilled with optional text.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        keybindings: Rc<RefCell<KeybindingsManager>>,
        title: &str,
        prefill: Option<&str>,
        on_submit: Box<dyn FnMut(String)>,
        on_cancel: Box<dyn FnMut()>,
        options: ExtensionEditorOptions,
        external_editor_command: Option<&str>,
    ) -> Self {
        let theme = current_theme();
        let command = external_editor_command
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| std::env::var("VISUAL").ok().filter(|s| !s.is_empty()))
            .or_else(|| std::env::var("EDITOR").ok().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| {
                if cfg!(target_os = "windows") {
                    "notepad".to_owned()
                } else {
                    "nano".to_owned()
                }
            });

        let mut container = Container::new();
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg("accent", title),
            1,
            0,
            None,
        ))) as SharedComponent);
        if let Some(desc) = options.description.as_deref() {
            container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            container.add_child(
                Rc::new(RefCell::new(Text::new(theme.fg("text", desc), 1, 0, None)))
                    as SharedComponent,
            );
        }
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let on_submit_rc = Rc::new(RefCell::new(on_submit));
        let mut editor = Editor::new(editor_theme_arc(theme), options.editor);
        if let Some(initial) = prefill {
            editor.set_text(initial);
        }
        {
            let submit_cb = Rc::clone(&on_submit_rc);
            editor.on_submit = Some(Box::new(move |text: &str| {
                (submit_cb.borrow_mut())(text.to_owned());
            }));
        }
        let editor = Rc::new(RefCell::new(editor));
        container.add_child(Rc::clone(&editor) as SharedComponent);

        let external_editor_status = Rc::new(RefCell::new(Text::new("", 1, 0, None)));
        container.add_child(Rc::clone(&external_editor_status) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let hint = format!(
            "{}  {}  {}  {}",
            key_hint_active("tui.input.submit", "submit"),
            key_hint_active("tui.input.newLine", "newline"),
            key_hint_active("tui.select.cancel", "cancel"),
            key_hint_active("app.editor.external", "external editor"),
        );
        container.add_child(Rc::new(RefCell::new(Text::new(hint, 1, 0, None))) as SharedComponent);
        container.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        container
            .add_child(Rc::new(RefCell::new(DynamicBorder::from_active_theme())) as SharedComponent);

        Self {
            focused: false,
            editor,
            on_submit: on_submit_rc,
            on_cancel,
            keybindings,
            external_editor_command: command,
            external_editor_status,
            container,
        }
    }

    /// Returns whether `data` requests launching the external editor.
    #[must_use]
    pub fn wants_external_editor(&self, data: &str) -> bool {
        self.keybindings
            .borrow()
            .matches(data, "app.editor.external")
    }

    /// Launch the external `$VISUAL`/`$EDITOR` command asynchronously and apply edited contents.
    pub async fn open_external_editor(
        &mut self,
        temp_root: &std::path::Path,
        ui: Option<&dyn ThemeTuiHost>,
    ) {
        let content = self.editor.borrow().get_text();
        let result = edit_in_external_editor(
            &ExternalEditorOptions {
                command: self.external_editor_command.clone(),
                content,
            },
            temp_root,
        )
        .await;
        let theme = current_theme();
        match result {
            ExternalEditorResult::Complete { content } => {
                self.external_editor_status
                    .borrow_mut()
                    .set_text(String::new());
                self.editor.borrow_mut().set_text(&content);
            }
            ExternalEditorResult::Failed { message } => {
                self.external_editor_status
                    .borrow_mut()
                    .set_text(theme.fg("warning", &message));
            }
        }
        if let Some(ui) = ui {
            ui.request_render(true);
        }
    }

    /// Current text buffer inside the editor.
    #[must_use]
    pub fn text(&self) -> String {
        self.editor.borrow().get_text()
    }
}

impl Component for ExtensionEditorComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn handle_input(&mut self, data: &str) {
        let kb = get_keybindings();
        if kb.matches(data, "tui.select.cancel") {
            (self.on_cancel)();
            return;
        }
        let _ = &self.on_submit;
        self.editor.borrow_mut().handle_input(data);
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn is_focused(&self) -> bool {
        self.focused
    }

    fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        self.editor.borrow_mut().set_focused(focused);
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
    use crate::core::keybindings::NodePlatform;
    use crate::resolve_config_value::EnvValues;

    use super::*;

    #[test]
    fn prefills_and_cancels_on_escape() {
        let kb = Rc::new(RefCell::new(KeybindingsManager::new(
            NodePlatform::Linux,
            &EnvValues::new(),
            Vec::new(),
            None,
        )));
        let cancelled = Rc::new(RefCell::new(false));
        let capture = Rc::clone(&cancelled);
        let mut comp = ExtensionEditorComponent::new(
            kb,
            "Edit Note",
            Some("initial body"),
            Box::new(|_| {}),
            Box::new(move || *capture.borrow_mut() = true),
            ExtensionEditorOptions::default(),
            None,
        );
        assert_eq!(comp.text(), "initial body");
        comp.handle_input("\x1b");
        assert!(*cancelled.borrow());
    }
}
