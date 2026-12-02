// Renders an extension's custom session entry, ported from `modes/interactive/components/custom-entry.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_ai_core::JsonValue;
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Box as TuiBox, Container, Spacer, Styler, Text};

use crate::modes::interactive::theme::theme::{Theme, current_theme};

/// Custom session entry payload handed to an extension entry renderer.
#[derive(Clone, Debug, PartialEq)]
pub struct CustomEntryViewData {
    /// Entry identifier.
    pub id: String,
    /// Parent entry identifier, if any.
    pub parent_id: Option<String>,
    /// Entry timestamp string.
    pub timestamp: String,
    /// Extension-defined entry type.
    pub custom_type: String,
    /// Arbitrary stored data.
    pub data: Option<JsonValue>,
}

/// Callback signature rendering a custom entry into a TUI component.
pub type CustomEntryRenderer =
    Rc<dyn Fn(&CustomEntryViewData, bool, &Theme) -> Result<Option<SharedComponent>, String>>;

/// Renders a custom extension entry inside the transcript.
pub struct CustomEntryComponent {
    entry: CustomEntryViewData,
    renderer: CustomEntryRenderer,
    custom_component: Option<SharedComponent>,
    expanded: bool,
    output_pad: usize,
    container: Container,
}

impl CustomEntryComponent {
    /// Create a custom entry view with an initial collapsed state.
    #[must_use]
    pub fn new(
        entry: CustomEntryViewData,
        renderer: CustomEntryRenderer,
        output_pad: usize,
    ) -> Self {
        let mut comp = Self {
            entry,
            renderer,
            custom_component: None,
            expanded: false,
            output_pad,
            container: Container::new(),
        };
        comp.rebuild();
        comp
    }

    /// Whether the renderer produced content for this entry.
    #[must_use]
    pub fn has_content(&self) -> bool {
        self.custom_component.is_some()
    }

    /// Update expanded state (`Ctrl+O`) and re-render if changed.
    pub fn set_expanded(&mut self, expanded: bool) {
        if self.expanded != expanded {
            self.expanded = expanded;
            self.rebuild();
        }
    }

    /// Update horizontal output padding and rebuild.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        self.output_pad = output_pad;
        self.rebuild();
    }

    fn rebuild(&mut self) {
        self.container.clear();
        self.custom_component = None;
        let theme = current_theme();
        let component = match (self.renderer)(&self.entry, self.expanded, &theme) {
            Ok(Some(comp)) => comp,
            Ok(None) => return,
            Err(message) => {
                let bg_theme = std::sync::Arc::clone(&theme);
                let bg: Styler = Rc::new(move |text| bg_theme.bg("customMessageBg", text));
                let mut box_comp = TuiBox::new(self.output_pad, 1, Some(bg));
                box_comp.add_child(Rc::new(RefCell::new(Text::new(
                    theme.fg(
                        "error",
                        &format!("[{}] renderer failed: {message}", self.entry.custom_type),
                    ),
                    0,
                    0,
                    None,
                ))) as SharedComponent);
                Rc::new(RefCell::new(box_comp)) as SharedComponent
            }
        };
        self.custom_component = Some(Rc::clone(&component));
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
        self.container.add_child(component);
    }
}

impl Component for CustomEntryComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.container.render(width)
    }

    fn invalidate(&mut self) {
        self.container.invalidate();
        self.rebuild();
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_when_renderer_returns_none_and_shows_errors() {
        let entry = CustomEntryViewData {
            id: "e1".to_owned(),
            parent_id: None,
            timestamp: "2026-01-01T00:00:00Z".to_owned(),
            custom_type: "my-ext".to_owned(),
            data: None,
        };
        let empty = CustomEntryComponent::new(entry.clone(), Rc::new(|_, _, _| Ok(None)), 1);
        assert!(!empty.has_content());
        assert!(empty.render(60).is_empty());

        let failed = CustomEntryComponent::new(entry, Rc::new(|_, _, _| Err("boom".to_owned())), 1);
        assert!(failed.has_content());
        assert!(
            failed
                .render(60)
                .join("\n")
                .contains("renderer failed: boom")
        );
    }
}
