// Collapsible compaction summary card, ported from
// `modes/interactive/components/compaction-summary-message.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{
    Component, MouseButton, MouseEvent, MouseEventType, MouseResult, SharedComponent,
};
use dpi_tui::components::basic::{Box as TuiBox, Container, Spacer, Styler, Text};
use dpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme};
use dpi_tui::components::mouse_region::MouseRegion;

use crate::extensions::markdown::{
    MarkdownMessageType, MarkdownTransformContext, MarkdownTransformer,
};
use crate::messages::CompactionSummaryMessage;
use crate::modes::interactive::components::keybinding_hints::key_text;
use crate::modes::interactive::components::markdown_transform::apply_markdown_transformers;
use crate::modes::interactive::theme::theme::{current_theme, markdown_theme_arc};

fn format_thousands(n: i64) -> String {
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    let formatted: String = out.chars().rev().collect();
    if neg {
        format!("-{formatted}")
    } else {
        formatted
    }
}

/// Collapsible view of a [`CompactionSummaryMessage`].
pub struct CompactionSummaryMessageComponent {
    expanded: Rc<RefCell<bool>>,
    message: CompactionSummaryMessage,
    markdown_theme: MarkdownTheme,
    markdown_transformers: Vec<MarkdownTransformer>,
    message_id: Option<String>,
    timestamp: Option<String>,
    output_pad: usize,
    box_comp: TuiBox,
}

impl CompactionSummaryMessageComponent {
    /// Create a compaction summary card.
    #[must_use]
    pub fn new(
        message: CompactionSummaryMessage,
        markdown_theme: Option<MarkdownTheme>,
        output_pad: usize,
        markdown_transformers: Vec<MarkdownTransformer>,
        message_id: Option<String>,
        timestamp: Option<String>,
    ) -> Self {
        let theme = current_theme();
        let md_theme =
            markdown_theme.unwrap_or_else(|| markdown_theme_arc(std::sync::Arc::clone(&theme)));
        let bg_theme = std::sync::Arc::clone(&theme);
        let bg: Styler = Rc::new(move |t| bg_theme.bg("customMessageBg", t));
        let mut comp = Self {
            expanded: Rc::new(RefCell::new(false)),
            message,
            markdown_theme: md_theme,
            markdown_transformers,
            message_id,
            timestamp,
            output_pad,
            box_comp: TuiBox::new(output_pad, 1, Some(bg)),
        };
        comp.update_display();
        comp
    }

    /// Expand or collapse the summary body.
    pub fn set_expanded(&mut self, expanded: bool) {
        *self.expanded.borrow_mut() = expanded;
        self.update_display();
    }

    /// Update horizontal box padding.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        self.output_pad = output_pad;
        self.box_comp.set_padding_x(output_pad);
    }

    fn update_display(&mut self) {
        self.box_comp.clear();
        let theme = current_theme();
        let bg_theme = std::sync::Arc::clone(&theme);
        self.box_comp
            .set_bg(Some(Rc::new(move |t| bg_theme.bg("customMessageBg", t))));
        let mut content = Container::new();

        let token_str = format_thousands(self.message.tokens_before);
        let label = theme.fg("customMessageLabel", "\x1b[1m[compaction]\x1b[22m");
        content.add_child(Rc::new(RefCell::new(Text::new(label, 0, 0, None))) as SharedComponent);
        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);

        if *self.expanded.borrow() {
            let header = format!("**Compacted from {token_str} tokens**\n\n");
            let transformers = self.markdown_transformers.clone();
            let message_id = self.message_id.clone();
            let timestamp = self.timestamp.clone();
            let transform = Rc::new(move |markdown: &str, available_width: usize| -> String {
                let body = apply_markdown_transformers(
                    markdown,
                    &MarkdownTransformContext {
                        message_type: MarkdownMessageType::Summary,
                        is_streaming: false,
                        available_width,
                        message_id: message_id.clone(),
                        timestamp: timestamp.clone(),
                    },
                    &transformers,
                );
                format!("{header}{body}")
            });
            let fg_theme = std::sync::Arc::clone(&theme);
            let md = Markdown::new(
                self.message.summary.clone(),
                0,
                0,
                self.markdown_theme.clone(),
                Some(DefaultTextStyle {
                    color: Some(Rc::new(move |text| fg_theme.fg("customMessageText", text))),
                    ..DefaultTextStyle::default()
                }),
                MarkdownOptions {
                    transform: Some(transform),
                    ..MarkdownOptions::default()
                },
            );
            content.add_child(Rc::new(RefCell::new(md)) as SharedComponent);
        } else {
            let line = format!(
                "{}{}{}",
                theme.fg(
                    "customMessageText",
                    &format!("Compacted from {token_str} tokens (")
                ),
                theme.fg("dim", &key_text("app.tools.expand")),
                theme.fg("customMessageText", " to expand)")
            );
            content
                .add_child(Rc::new(RefCell::new(Text::new(line, 0, 0, None))) as SharedComponent);
        }

        let expanded_flag = Rc::clone(&self.expanded);
        let region = MouseRegion::new(
            Rc::new(RefCell::new(content)) as SharedComponent,
            Box::new(move |event: MouseEvent| {
                if event.kind == MouseEventType::Click && event.button == MouseButton::Left {
                    let next = !*expanded_flag.borrow();
                    *expanded_flag.borrow_mut() = next;
                    Some(MouseResult::handled())
                } else {
                    None
                }
            }),
        );
        self.box_comp
            .add_child(Rc::new(RefCell::new(region)) as SharedComponent);
    }
}

impl Component for CompactionSummaryMessageComponent {
    fn render(&self, width: usize) -> Vec<String> {
        self.box_comp.render(width)
    }

    fn invalidate(&mut self) {
        self.box_comp.invalidate();
        self.update_display();
    }

    fn handle_mouse(&mut self, event: MouseEvent) -> MouseResult {
        let before = *self.expanded.borrow();
        let res = self.box_comp.handle_mouse(event);
        if *self.expanded.borrow() != before {
            self.update_display();
        }
        res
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
    fn renders_token_count_and_toggles_expansion() {
        let msg = CompactionSummaryMessage {
            summary: "Summary text".to_owned(),
            tokens_before: 12_345,
            timestamp: JsNumber::new(0.0),
        };
        let mut comp = CompactionSummaryMessageComponent::new(msg, None, 1, Vec::new(), None, None);
        assert!(
            comp.render(80)
                .join("\n")
                .contains("Compacted from 12,345 tokens")
        );
        comp.set_expanded(true);
        assert!(comp.render(80).join("\n").contains("Summary text"));
    }
}
