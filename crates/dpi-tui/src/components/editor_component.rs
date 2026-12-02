// The custom-editor contract, ported from editor-component.ts.
//
// The original is an interface extending `Component` with optional properties: callbacks the host
// assigns, and capabilities an editor may or may not implement. Rust traits have no optional
// properties, so the callbacks are setters (the host assigns them, the editor invokes them) and the
// optional capabilities are defaulted methods. `onSubmit`/`onChange` are required because an editor
// that silently dropped the host's callback would lose submissions.
//
// `setAutocompleteProvider` is not part of this trait. The editor owns the provider through
// [`crate::components::editor::Editor::set_autocomplete_provider`], which is where the built-in
// editor consumes it, so a custom editor that wants completion accepts one itself.

use crate::component::Component;

use super::style::Painter;

/// An editor the prompt host can mount in place of the built-in one.
///
/// Implementations are `Component`s: `handle_input` (from the base trait) receives raw terminal
/// input and `render` produces the prompt lines.
pub trait EditorComponent: Component {
    /// The current text content.
    fn get_text(&self) -> String;

    /// Replace the text content.
    fn set_text(&mut self, text: &str);

    /// Register the submission callback.
    fn set_on_submit(&mut self, callback: Box<dyn FnMut(&str)>);

    /// Register the text-change callback.
    fn set_on_change(&mut self, callback: Box<dyn FnMut(&str)>);

    /// Add text to the up/down history.
    fn add_to_history(&mut self, _text: &str) {}

    /// Insert text at the cursor without submitting.
    fn insert_text_at_cursor(&mut self, _text: &str) {}

    /// The text with markers expanded, e.g. paste placeholders. Defaults to [`Self::get_text`].
    fn get_expanded_text(&self) -> String {
        self.get_text()
    }

    /// Set the border painter.
    fn set_border_color(&mut self, _color: Option<Painter>) {}

    /// Set horizontal padding.
    fn set_padding_x(&mut self, _padding: usize) {}

    /// Set the maximum number of visible autocomplete rows.
    fn set_autocomplete_max_visible(&mut self, _max_visible: usize) {}

    /// Set the completion provider, taking ownership: it is the editor's only source of suggestions.
    fn set_autocomplete_provider(
        &mut self,
        _provider: Box<dyn crate::autocomplete::AutocompleteProvider>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::any::Any;

    /// A minimal editor: the parts this trait requires, nothing else.
    struct BareEditor {
        text: String,
        submitted: Vec<String>,
    }

    impl Component for BareEditor {
        fn render(&self, width: usize) -> Vec<String> {
            vec![format!("{:<width$}", self.text)]
        }

        fn handle_input(&mut self, data: &str) {
            self.text.push_str(data);
        }

        fn invalidate(&mut self) {}

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    impl EditorComponent for BareEditor {
        fn get_text(&self) -> String {
            self.text.clone()
        }

        fn set_text(&mut self, text: &str) {
            self.text = text.to_string();
        }

        fn set_on_submit(&mut self, _callback: Box<dyn FnMut(&str)>) {}

        fn set_on_change(&mut self, _callback: Box<dyn FnMut(&str)>) {}
    }

    #[test]
    fn an_editor_only_needs_the_required_methods() {
        let mut editor = BareEditor {
            text: "hi".to_string(),
            submitted: Vec::new(),
        };
        assert_eq!(editor.get_text(), "hi");
        assert_eq!(editor.get_expanded_text(), "hi");
        editor.set_text("there");
        assert_eq!(editor.render(5), vec!["there".to_string()]);
        editor.insert_text_at_cursor("ignored");
        editor.set_padding_x(2);
        editor.set_border_color(None);
        assert_eq!(editor.submitted.len(), 0);
    }
}
