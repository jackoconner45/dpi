// Collapsible skill invocation badge/body component, ported from
// `modes/interactive/components/skill-invocation-message.ts`.

use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;

use dpi_tui::component::{
    Component, MouseButton, MouseEvent, MouseEventType, MouseResult, SharedComponent,
};
use dpi_tui::components::basic::{Box as TuiBox, Container, Styler, Text};
use dpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme};
use dpi_tui::components::mouse_region::MouseRegion;

use crate::core::agent_session::skill::ParsedSkillBlock;
use crate::extensions::markdown::{
    MarkdownMessageType, MarkdownTransformContext, MarkdownTransformer,
};
use crate::modes::interactive::components::keybinding_hints::key_text;
use crate::modes::interactive::components::markdown_transform::apply_markdown_transformers;
use crate::modes::interactive::theme::theme::{current_theme, markdown_theme_arc};

/// Renders an expanded skill block in either collapsed or expanded form.
pub struct SkillInvocationMessageComponent {
    expanded: Rc<RefCell<bool>>,
    skill_block: ParsedSkillBlock,
    markdown_theme: MarkdownTheme,
    markdown_transformers: Vec<MarkdownTransformer>,
    message_id: Option<String>,
    timestamp: Option<String>,
    box_comp: TuiBox,
}

impl SkillInvocationMessageComponent {
    /// Creates a new skill invocation badge component.
    #[must_use]
    pub fn new(
        skill_block: ParsedSkillBlock,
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
            skill_block,
            markdown_theme: md_theme,
            markdown_transformers,
            message_id,
            timestamp,
            box_comp: TuiBox::new(output_pad, 1, Some(bg)),
        };
        comp.update_display();
        comp
    }

    /// Expand or collapse the skill markdown content.
    pub fn set_expanded(&mut self, expanded: bool) {
        *self.expanded.borrow_mut() = expanded;
        self.update_display();
    }

    /// Update horizontal padding.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        self.box_comp.set_padding_x(output_pad);
    }

    fn update_display(&mut self) {
        self.box_comp.clear();
        let theme = current_theme();
        let bg_theme = std::sync::Arc::clone(&theme);
        self.box_comp
            .set_bg(Some(Rc::new(move |t| bg_theme.bg("customMessageBg", t))));
        let mut content = Container::new();

        if *self.expanded.borrow() {
            let label = theme.fg("customMessageLabel", "\x1b[1m[skill]\x1b[22m");
            content
                .add_child(Rc::new(RefCell::new(Text::new(label, 0, 0, None))) as SharedComponent);
            let header = format!("**{}**\n\n", self.skill_block.name);
            let transformers = self.markdown_transformers.clone();
            let message_id = self.message_id.clone();
            let timestamp = self.timestamp.clone();
            let transform = Rc::new(move |markdown: &str, available_width: usize| -> String {
                let body = apply_markdown_transformers(
                    markdown,
                    &MarkdownTransformContext {
                        message_type: MarkdownMessageType::Custom,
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
                self.skill_block.content.clone(),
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
                theme.fg("customMessageLabel", "\x1b[1m[skill]\x1b[22m "),
                theme.fg("customMessageText", &self.skill_block.name),
                theme.fg(
                    "dim",
                    &format!(" ({} to expand)", key_text("app.tools.expand"))
                )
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

impl Component for SkillInvocationMessageComponent {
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
    use super::*;

    #[test]
    fn renders_skill_badge_and_expands() {
        let block = ParsedSkillBlock {
            name: "review".to_owned(),
            location: "/tmp/review/SKILL.md".to_owned(),
            content: "Carefully inspect code.".to_owned(),
            user_message: None,
        };
        let mut comp = SkillInvocationMessageComponent::new(block, None, 1, Vec::new(), None, None);
        assert!(comp.render(80).join("\n").contains("review"));
        comp.set_expanded(true);
        assert!(
            comp.render(80)
                .join("\n")
                .contains("Carefully inspect code.")
        );
    }
}
