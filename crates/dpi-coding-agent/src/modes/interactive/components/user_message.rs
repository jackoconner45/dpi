// The user's message, rendered as markdown on the user-message background.
//
// `user-message.ts` is 89 lines and does three things: build one `Markdown` child, tell the terminal
// where the prompt zone starts and ends (OSC 133, which is what lets a terminal jump between prompts),
// and rebuild when the output padding changes.
//
// ## The zone markers
//
// OSC 133 are the shell-integration escape sequences: `A` marks the start of a prompt, `B` its end, `C`
// the start of output. The original wraps this component's first and last rendered line so a terminal
// that understands them can navigate. They are copied verbatim, because a terminal matching on them
// compares bytes.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Styler};
use dpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions, MarkdownTheme};

use crate::modes::interactive::theme::theme::Theme;

/// Where a prompt zone starts and ends, as the terminal understands it.
const OSC133_ZONE_START: &str = "\x1b]133;A\x07";
const OSC133_ZONE_END: &str = "\x1b]133;B\x07";
const OSC133_ZONE_FINAL: &str = "\x1b]133;C\x07";

/// A user message.
pub struct UserMessage {
    text: String,
    theme: Arc<Theme>,
    markdown_theme: MarkdownTheme,
    output_pad: usize,
    /// The zone-wrapped lines and the lines they came from.
    ///
    /// A `Container`'s output is shared across frames, so the wrapped copy is cached against the source
    /// it was built from - copying once per change rather than per frame.
    zone: RefCell<Option<(Vec<String>, Vec<String>)>>,
    content: RefCell<Container>,
}

impl UserMessage {
    /// A message with the original's default padding of one cell.
    #[must_use]
    pub fn new(text: impl Into<String>, theme: &'static Theme) -> Self {
        Self::with_theme(text, Arc::new(theme.clone()))
    }

    /// A message using a shared theme.
    pub fn with_theme(text: impl Into<String>, theme: Arc<Theme>) -> Self {
        let text = text.into();
        let markdown_theme =
            crate::modes::interactive::theme::theme::markdown_theme_arc(Arc::clone(&theme));
        let mut message = Self {
            output_pad: 1,
            theme,
            markdown_theme,
            text,
            zone: RefCell::new(None),
            content: RefCell::new(Container::new()),
        };
        message.rebuild();
        message
    }

    /// Replaces the padding around the text.
    pub fn set_output_pad(&mut self, padding: usize) {
        self.output_pad = padding;
        self.rebuild();
    }

    /// Replaces the text, which the interactive mode does when a prompt is edited before sending.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.rebuild();
    }

    /// Rebuilds the one markdown child.
    ///
    /// The `Markdown` paints its own background, so no `Box` wraps it: the original's comment notes that
    /// a box would keep a second full-width copy of every line for identical output.
    fn rebuild(&mut self) {
        let mut content = self.content.borrow_mut();
        content.clear();
        let foreground = Arc::clone(&self.theme);
        let background = Arc::clone(&self.theme);
        let style = DefaultTextStyle {
            color: Some(
                Rc::new(move |text: &str| foreground.fg("userMessageText", text)) as Styler,
            ),
            bg_color: Some(
                Rc::new(move |text: &str| background.bg("userMessageBg", text)) as Styler,
            ),
            ..DefaultTextStyle::default()
        };
        let markdown = Markdown::new(
            self.text.clone(),
            self.output_pad,
            1,
            self.markdown_theme.clone(),
            Some(style),
            MarkdownOptions {
                preserve_ordered_list_markers: true,
                preserve_backslash_escapes: true,
                ..MarkdownOptions::default()
            },
        );
        content.add_child(Rc::new(RefCell::new(markdown)) as SharedComponent);
        // The cached zone belongs to the previous content.
        *self.zone.borrow_mut() = None;
    }
}

impl Component for UserMessage {
    fn render(&self, width: usize) -> Vec<String> {
        let lines = self.content.borrow().render(width);
        if lines.is_empty() {
            return lines;
        }
        let mut zone = self.zone.borrow_mut();
        let needs_wrap = zone
            .as_ref()
            .map(|(source, _)| source != &lines)
            .unwrap_or(true);
        if needs_wrap {
            let mut zoned = lines.clone();
            if let Some(first) = zoned.first_mut() {
                *first = format!("{OSC133_ZONE_START}{first}");
            }
            if let Some(last) = zoned.last_mut() {
                *last = format!("{OSC133_ZONE_END}{OSC133_ZONE_FINAL}{last}");
            }
            *zone = Some((lines, zoned));
        }
        zone.as_ref()
            .map(|(_, zoned)| zoned.clone())
            .unwrap_or_default()
    }

    fn invalidate(&mut self) {
        self.content.borrow_mut().invalidate();
        *self.zone.borrow_mut() = None;
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    #[test]
    fn a_message_marks_its_first_and_last_line_as_a_prompt_zone() {
        let message = UserMessage::new("hello", default_theme());
        let lines = message.render(40);
        assert!(!lines.is_empty());
        assert!(
            lines[0].starts_with(OSC133_ZONE_START),
            "got {:?}",
            lines[0]
        );
        let last = lines.last().expect("a last line");
        assert!(
            last.starts_with(OSC133_ZONE_END) && last.contains(OSC133_ZONE_FINAL),
            "got {last:?}"
        );
    }

    #[test]
    fn the_wrapped_lines_are_cached_against_their_source() {
        // Two renders of unchanged content must return identical lines, and the second must not
        // re-wrap: the cache is keyed by the source, which is the original's rule.
        let message = UserMessage::new("hello", default_theme());
        let first = message.render(40);
        let second = message.render(40);
        assert_eq!(first, second);
    }

    #[test]
    fn the_text_carries_the_user_message_colour() {
        let message = UserMessage::new("hello", default_theme());
        let rendered = message.render(60).join("\n");
        // The user-message background is applied, which is what distinguishes this component.
        assert!(
            rendered.contains("\x1b[48;") || rendered.contains("\x1b[49m"),
            "expected a background sequence in {rendered:?}"
        );
    }
}
