//! The editor slot when an extension installs its own component, `ctx.ui.setEditorComponent()`.
//!
//! A custom editor is not just a drawing: `setEditorComponent(factory)` replaces the component that
//! owns the keystrokes, so this slot forwards input into the extension's VM (`__runInput`) and keeps
//! the built-in editor's text in step with what the component reports. Everything else in the mode -
//! submit, history, paste, the working indicator - reads the built-in editor, so a component that
//! answers `getText()` keeps the rest of the interface working unchanged.
//!
//! A component with no `getText()` owns the text itself; the slot then leaves the built-in text
//! alone, which is what the original does when its `CustomEditor` subclass keeps its own buffer.
//!
//! The slot falls through to the built-in editor whenever `setEditorComponent(undefined)` runs, and
//! draws nothing but the built-in editor when no extension ever installed one.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::{JsonObject, JsonValue};
use dpi_tui::component::{Component, SharedComponent};

use crate::core::extensions::runtime_binding::ExtensionRuntimeBinding;
use crate::extensions::js::extension_render_tree::component_from_render_tree;
use crate::modes::interactive::components::custom_editor::CustomEditor;

/// The editor slot: an extension's component when one is installed, the built-in editor otherwise.
pub struct ExtensionEditorSlot {
    built_in: Rc<RefCell<CustomEditor>>,
    extensions: Option<Arc<ExtensionRuntimeBinding>>,
}

impl ExtensionEditorSlot {
    /// A slot drawing `built_in`, whose keystrokes `extensions` may take.
    #[must_use]
    pub fn new(
        built_in: Rc<RefCell<CustomEditor>>,
        extensions: Option<Arc<ExtensionRuntimeBinding>>,
    ) -> Self {
        Self {
            built_in,
            extensions,
        }
    }

    /// Whether an extension installed a custom editor, `editorComponentFactory !== undefined`.
    fn has_custom_editor(&self) -> bool {
        self.extensions
            .as_ref()
            .is_some_and(|extensions| extensions.ui_state().contains_key("editorFactory"))
    }
}

impl Component for ExtensionEditorSlot {
    fn render(&self, width: usize) -> Vec<String> {
        if self.has_custom_editor() {
            let extensions = self.extensions.as_ref().expect("checked");
            let mut options = JsonObject::new();
            options.insert("expanded", false);
            options.insert("outputPad", 1_u64);
            options.insert("width", u64::try_from(width).unwrap_or(u64::MAX));
            if let Some(answer) = extensions.render_extension(
                "editor",
                "editor",
                &JsonValue::Null,
                &JsonValue::Object(options),
            ) && let Some(component) = component_from_render_tree(&answer)
            {
                return component.borrow().render(width);
            }
            // A custom editor that draws nothing draws nothing: the original's container holds a
            // child with no rows, it does not fall back to the built-in editor behind it.
            return Vec::new();
        }
        self.built_in.borrow().render(width)
    }

    fn handle_input(&mut self, data: &str) {
        if self.has_custom_editor()
            && let Some(extensions) = self.extensions.as_ref()
            && let Some(answer) = extensions.input_extension("editor", data)
        {
            // When the component exposes its text, it is copied across so submit, history and the
            // rest of the mode keep reading the buffer they have always read.
            if let Some(text) = answer.get("text").and_then(JsonValue::as_str) {
                self.built_in.borrow_mut().editor_mut().set_text(text);
            }
            // `handled: false` is the component declining the key - Enter, a binding it does not
            // take - and the mode still has to act on it: submit, abort, expand. The built-in editor
            // consumes those, which is what the original's editor does around a custom subclass.
            if answer
                .get("handled")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false)
            {
                return;
            }
        }
        self.built_in.borrow_mut().handle_input(data);
    }

    fn invalidate(&mut self) {
        self.built_in.borrow_mut().invalidate();
    }

    fn is_focusable(&self) -> bool {
        true
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// The editor slot as the renderer mounts it.
#[must_use]
pub fn extension_editor_component(
    built_in: Rc<RefCell<CustomEditor>>,
    extensions: Option<Arc<ExtensionRuntimeBinding>>,
) -> SharedComponent {
    Rc::new(RefCell::new(ExtensionEditorSlot::new(built_in, extensions))) as SharedComponent
}
