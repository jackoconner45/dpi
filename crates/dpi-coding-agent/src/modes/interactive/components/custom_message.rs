// Renders an extension-injected custom message, ported from `modes/interactive/components/custom-message.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_ai_core::content::UserContentBlock;
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Box as TuiBox, Container, Spacer, Styler, Text};
use dpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme};

use crate::extensions::markdown::{MarkdownMessageType, MarkdownTransformer};
use crate::messages::{CustomMessage, MessageContent};
use crate::modes::interactive::components::markdown_transform::apply_markdown_transformers;
use crate::modes::interactive::theme::theme::{Theme, current_theme, markdown_theme_arc};

/// Optional custom extension message renderer callback.
pub type CustomMessageRenderer =
    Rc<dyn Fn(&CustomMessage, bool, usize, &Theme) -> Option<SharedComponent>>;

/// Transcript component displaying a [`CustomMessage`].
pub struct CustomMessageComponent {
    message: CustomMessage,
    custom_renderer: Option<CustomMessageRenderer>,
    markdown_theme: MarkdownTheme,
    expanded: bool,
    output_pad: usize,
    markdown_transformers: Vec<MarkdownTransformer>,
    message_id: Option<String>,
    timestamp: Option<String>,
    container: Container,
}

impl CustomMessageComponent {
    /// Creates a custom message card with optional custom renderer and markdown transformers.
    #[must_use]
    pub fn new(
        message: CustomMessage,
        custom_renderer: Option<CustomMessageRenderer>,
        markdown_theme: Option<MarkdownTheme>,
        output_pad: usize,
        markdown_transformers: Vec<MarkdownTransformer>,
        message_id: Option<String>,
        timestamp: Option<String>,
    ) -> Self {
        let theme = current_theme();
        let md_theme = markdown_theme.unwrap_or_else(|| markdown_theme_arc(theme));
        let mut comp = Self {
            message,
            custom_renderer,
            markdown_theme: md_theme,
            expanded: false,
            output_pad,
            markdown_transformers,
            message_id,
            timestamp,
            container: Container::new(),
        };
        comp.rebuild();
        comp
    }

    /// Toggles expanded display for details.
    pub fn set_expanded(&mut self, expanded: bool) {
        if self.expanded != expanded {
            self.expanded = expanded;
            self.rebuild();
        }
    }

    /// Updates horizontal padding.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        if self.output_pad != output_pad {
            self.output_pad = output_pad;
            self.rebuild();
        }
    }

    fn extract_text(&self) -> String {
        match &self.message.content {
            MessageContent::Text(s) => s.clone(),
            MessageContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    UserContentBlock::Text(t) => Some(t.text.as_str()),
                    UserContentBlock::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }

    fn rebuild(&mut self) {
        self.container.clear();
        self.container
            .add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let theme = current_theme();
        if let Some(renderer) = &self.custom_renderer
            && let Some(rendered) = renderer(&self.message, self.expanded, self.output_pad, &theme)
        {
            self.container.add_child(rendered);
            return;
        }

        let bg_theme = std::sync::Arc::clone(&theme);
        let bg: Styler = Rc::new(move |text| bg_theme.bg("customMessageBg", text));
        let mut box_comp = TuiBox::new(self.output_pad, 1, Some(bg));
        let label = theme.fg(
            "customMessageLabel",
            &format!("\x1b[1m[{}]\x1b[22m", self.message.custom_type),
        );
        box_comp.add_child(Rc::new(RefCell::new(Text::new(label, 0, 0, None))) as SharedComponent);
        box_comp.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        let fg_theme = std::sync::Arc::clone(&theme);
        let transformers = self.markdown_transformers.clone();
        let message_id = self.message_id.clone();
        let timestamp = self.timestamp.clone();
        let transform = Rc::new(move |markdown: &str, available_width: usize| -> String {
            apply_markdown_transformers(
                markdown,
                &crate::extensions::markdown::MarkdownTransformContext {
                    message_type: MarkdownMessageType::Custom,
                    is_streaming: false,
                    available_width,
                    message_id: message_id.clone(),
                    timestamp: timestamp.clone(),
                },
                &transformers,
            )
        });
        let md = Markdown::new(
            self.extract_text(),
            0,
            0,
            self.markdown_theme.clone(),
            Some(DefaultTextStyle {
                color: Some(Rc::new(move |t| fg_theme.fg("customMessageText", t))),
                ..DefaultTextStyle::default()
            }),
            MarkdownOptions {
                transform: Some(transform),
                ..MarkdownOptions::default()
            },
        );
        box_comp.add_child(Rc::new(RefCell::new(md)) as SharedComponent);
        self.container
            .add_child(Rc::new(RefCell::new(box_comp)) as SharedComponent);
    }
}

impl Component for CustomMessageComponent {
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
    use dpi_ai_core::JsNumber;

    use super::*;

    #[test]
    fn renders_custom_label_and_markdown_body() {
        let msg = CustomMessage {
            custom_type: "status-note".to_owned(),
            content: MessageContent::Text("Hello **world**".to_owned()),
            display: true,
            details: None,
            timestamp: JsNumber::new(0.0),
        };
        let comp = CustomMessageComponent::new(msg, None, None, 1, Vec::new(), None, None);
        let rendered = comp.render(80).join("\n");
        assert!(rendered.contains("[status-note]"));
        assert!(rendered.contains("Hello"));
    }
}
