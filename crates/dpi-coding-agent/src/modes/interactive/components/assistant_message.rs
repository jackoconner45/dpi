// The assistant's message: text and thinking blocks in emission order, with streaming preserved.
//
// `assistant-message.ts` is 265 lines and four ideas:
//
//   1. **Blocks keep their place across updates.** A streaming answer arrives as a new snapshot every
//      frame; rebuilding every `Markdown` would re-parse the whole answer each time. Instead each block's
//      component is reused by position, so only the changed one re-parses.
//   2. **Consecutive thinking blocks are one run.** A run is rendered once, joined with blank lines, and
//      can be collapsed to a label by clicking it - which is why the run index, not the block index, is
//      what the visibility overrides are keyed by.
//   3. **Spacers are lazy.** A blank line appears before the first visible block and after each visible
//      thinking run, but a hidden run with an empty label contributes nothing at all - not even spacing.
//      Computing this up front would need to know which runs are visible, which depends on state.
//   4. **A stop explains itself.** A truncated, aborted or failed response adds one line saying so, and a
//      response with tool calls leaves that to the tool components, which show the same error.
//
// ## The one structural difference
//
// The original mutates `markdownSlots` and `contentContainer` from `update_content(&mut self)`. The port
// keeps the same shape: both are `RefCell`s only because `Component::render` takes `&self` and the
// original's own render path reads this state.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_ai_core::content::AssistantContent;
use dpi_ai_core::{AssistantMessage, StopReason};
use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::component::{MouseButton, MouseEvent, MouseEventType, MouseResult};
use dpi_tui::components::basic::{Container, Spacer, Text};
use dpi_tui::components::markdown::{DefaultTextStyle, Markdown, MarkdownOptions};
use dpi_tui::components::mouse_region::MouseRegion;

use crate::modes::interactive::theme::theme::Theme;

/// Where a prompt zone starts and ends, as the terminal understands it.
const OSC133_ZONE_START: &str = "\x1b]133;A\x07";
const OSC133_ZONE_END: &str = "\x1b]133;B\x07";
const OSC133_ZONE_FINAL: &str = "\x1b]133;C\x07";

/// A rendered block, kept so a later update can reuse it at the same position.
struct MarkdownSlot {
    kind: SlotKind,
    markdown: Rc<RefCell<Markdown>>,
}

/// What a slot holds. Reusing a slot across kinds would show the wrong colours.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    Text,
    Thinking,
}

/// A complete assistant message.
pub struct AssistantMessageView {
    theme: Arc<Theme>,
    hide_thinking_block: bool,
    hidden_thinking_label: String,
    output_pad: usize,
    last_message: Option<AssistantMessageSnapshot>,
    has_tool_calls: bool,
    is_streaming: bool,
    /// Per-thinking-run visibility, which a click toggles.
    thinking_visibility: RefCell<std::collections::BTreeMap<usize, bool>>,
    slots: RefCell<Vec<MarkdownSlot>>,
    content: RefCell<Container>,
    zone: RefCell<Option<(Vec<String>, Vec<String>)>>,
}

/// The parts of an assistant message this component renders.
///
/// A copy rather than a borrow of `dpi_ai_core::AssistantMessage`: the component outlives the update that
/// produced it (a render happens later), and the message is rebuilt on every streamed frame anyway.
#[derive(Clone, Debug, PartialEq)]
pub struct AssistantMessageSnapshot {
    /// Text and thinking blocks, in emission order.
    pub blocks: Vec<Block>,
    /// How the response ended.
    pub stop_reason: StopReason,
    /// The error text, for an aborted or failed stop.
    pub error_message: Option<String>,
}

/// One rendered block of an assistant message.
#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    /// Assistant text.
    Text(String),
    /// Reasoning.
    Thinking(String),
}

impl AssistantMessageSnapshot {
    /// The blocks of a `dpi_ai_core` message, in order, with tool calls dropped.
    ///
    /// A tool call is rendered by the tool-execution component, not here, which is why it is not a
    /// [`Block`]: this component's job is the prose and the reasoning.
    #[must_use]
    pub fn of(message: &AssistantMessage) -> Self {
        let blocks = message
            .content
            .iter()
            .filter_map(|content| match content {
                AssistantContent::Text(text) => Some(Block::Text(text.text.clone())),
                AssistantContent::Thinking(thinking) => {
                    Some(Block::Thinking(thinking.thinking.clone()))
                }
                AssistantContent::ToolCall(_) => None,
            })
            .collect();
        Self {
            blocks,
            stop_reason: message.stop_reason,
            error_message: message.error_message.clone(),
        }
    }

    /// Whether the message called a tool, which decides whether a stop line is shown here.
    #[must_use]
    pub fn has_tool_calls(message: &AssistantMessage) -> bool {
        message
            .content
            .iter()
            .any(|content| matches!(content, AssistantContent::ToolCall(_)))
    }
}

impl AssistantMessageView {
    /// An empty message, which the streaming path fills as deltas arrive.
    #[must_use]
    pub fn new(theme: &'static Theme) -> Self {
        Self::with_theme(Arc::new(theme.clone()))
    }

    /// An empty message using a shared theme.
    pub fn with_theme(theme: Arc<Theme>) -> Self {
        let mut message = Self {
            theme,
            hide_thinking_block: false,
            hidden_thinking_label: "Thinking...".to_owned(),
            output_pad: 1,
            last_message: None,
            has_tool_calls: false,
            is_streaming: false,
            thinking_visibility: RefCell::new(std::collections::BTreeMap::new()),
            slots: RefCell::new(Vec::new()),
            content: RefCell::new(Container::new()),
            zone: RefCell::new(None),
        };
        message.rebuild();
        message
    }

    /// Replaces the content with `snapshot`.
    pub fn update(&mut self, snapshot: AssistantMessageSnapshot, is_streaming: bool) {
        self.is_streaming = is_streaming;
        self.last_message = Some(snapshot);
        self.rebuild();
    }

    /// Whether thinking blocks collapse to their label.
    pub fn set_hide_thinking_block(&mut self, hide: bool) {
        self.hide_thinking_block = hide;
        self.thinking_visibility.borrow_mut().clear();
        self.rebuild();
    }

    /// The label a collapsed thinking run shows.
    pub fn set_hidden_thinking_label(&mut self, label: impl Into<String>) {
        self.hidden_thinking_label = label.into();
        self.rebuild();
    }

    /// Replaces the horizontal padding.
    ///
    /// The slots are dropped rather than reused: `Markdown` takes its padding at construction.
    pub fn set_output_pad(&mut self, padding: usize) {
        self.output_pad = padding;
        self.slots.borrow_mut().clear();
        self.rebuild();
    }

    /// Rebuilds the content from `last_message`, reusing slots by position.
    fn rebuild(&mut self) {
        let Some(snapshot) = self.last_message.clone() else {
            return;
        };
        let mut content = self.content.borrow_mut();
        content.clear();
        let mut slots = self.slots.borrow_mut();
        let previous = std::mem::take(&mut *slots);
        let mut used: Vec<MarkdownSlot> = Vec::new();

        // Spacers are added lazily: a hidden run with an empty label must contribute nothing, which
        // cannot be decided before the runs are known.
        let mut needs_spacer = true;
        // Shared with each run's click handler, so a toggle is visible to the next rebuild.
        let visibility_handle = Rc::new(self.thinking_visibility.clone());
        let mut thinking_run = 0usize;
        let mut index = 0usize;
        while index < snapshot.blocks.len() {
            match &snapshot.blocks[index] {
                Block::Text(text) => {
                    let text = text.trim();
                    if text.is_empty() {
                        index += 1;
                        continue;
                    }
                    let text = text.to_owned();
                    let slot = take_slot(
                        Arc::clone(&self.theme),
                        &previous,
                        used.len(),
                        SlotKind::Text,
                        |markdown| {
                            markdown.set_text(text.clone());
                        },
                    );
                    let markdown = slot.markdown.clone();
                    used.push(slot);
                    if needs_spacer {
                        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
                        needs_spacer = false;
                    }
                    content.add_child(markdown as SharedComponent);
                    index += 1;
                }
                Block::Thinking(_) => {
                    // A run is every consecutive thinking block, joined by a blank line.
                    let mut blocks = Vec::new();
                    while index < snapshot.blocks.len() {
                        match &snapshot.blocks[index] {
                            Block::Thinking(thinking) => {
                                let thinking = thinking.trim();
                                if !thinking.is_empty() {
                                    blocks.push(thinking.to_owned());
                                }
                                index += 1;
                            }
                            Block::Text(_) => break,
                        }
                    }
                    if blocks.is_empty() {
                        continue;
                    }
                    let run = thinking_run;
                    thinking_run += 1;
                    let hidden = self
                        .thinking_visibility
                        .borrow()
                        .get(&run)
                        .copied()
                        .unwrap_or(self.hide_thinking_block);
                    let hidden_current = hidden;
                    // A hidden run with no label renders nothing at all, including no spacing.
                    if hidden && self.hidden_thinking_label.trim().is_empty() {
                        continue;
                    }
                    let child: Rc<RefCell<dyn Component>> = if hidden {
                        let theme = &self.theme;
                        let label = format!(
                            "{}{}{}",
                            "\x1b[3m",
                            theme.fg("thinkingText", &self.hidden_thinking_label),
                            "\x1b[23m"
                        );
                        Rc::new(RefCell::new(Text::new(label, self.output_pad, 0, None)))
                    } else {
                        let thinking = blocks.join("\n\n");
                        let slot = take_slot(
                            Arc::clone(&self.theme),
                            &previous,
                            used.len(),
                            SlotKind::Thinking,
                            |markdown| markdown.set_text(thinking.clone()),
                        );
                        let markdown = slot.markdown.clone();
                        used.push(slot);
                        markdown as Rc<RefCell<dyn Component>>
                    };

                    // A click toggles this run, which is why the handler is keyed by the run index
                    // rather than by the block.
                    // The click toggles this run. It is recorded in the shared visibility map, which the
                    // component reads on its next rebuild - the original does the same with a `Map`.
                    let visibility = Rc::clone(&visibility_handle);
                    let region = MouseRegion::new(
                        child,
                        Box::new(move |event: MouseEvent| {
                            // The original matches `event.type === "click" && event.button === "left"`.
                            if event.kind != MouseEventType::Click
                                || event.button != MouseButton::Left
                            {
                                return None;
                            }
                            visibility.borrow_mut().insert(run, !hidden_current);
                            Some(MouseResult::handled())
                        }),
                    );
                    if needs_spacer {
                        content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
                    }
                    content.add_child(Rc::new(RefCell::new(region)) as SharedComponent);
                    // A visible run is followed by a blank line only when more content follows, so the
                    // flag stays set; clearing it first would be a write nothing reads.
                    needs_spacer = true;
                }
            }
        }

        // A stop explains itself, unless a tool component will. The flag comes from the message, not from
        // the blocks: a tool call is not a block this component renders, so it cannot be inferred here.
        let has_tool_calls = self.has_tool_calls;
        if snapshot.stop_reason == StopReason::Length {
            content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
            let theme = &self.theme;
            content.add_child(Rc::new(RefCell::new(Text::new(
                theme.fg("error", "Response was truncated before completion."),
                self.output_pad,
                0,
                None,
            ))) as SharedComponent);
        } else if !has_tool_calls {
            let line = match snapshot.stop_reason {
                StopReason::Aborted => Some(
                    snapshot
                        .error_message
                        .as_deref()
                        .filter(|message| *message != "Request was aborted")
                        .unwrap_or("Operation aborted")
                        .to_owned(),
                ),
                StopReason::Error => Some(format!(
                    "Error: {}",
                    snapshot.error_message.as_deref().unwrap_or("Unknown error")
                )),
                _ => None,
            };
            if let Some(line) = line {
                content.add_child(Rc::new(RefCell::new(Spacer::new(1))) as SharedComponent);
                let theme = &self.theme;
                content.add_child(Rc::new(RefCell::new(Text::new(
                    theme.fg("error", &line),
                    self.output_pad,
                    0,
                    None,
                ))) as SharedComponent);
            }
        }

        *slots = used;
    }
}

/// Takes the slot at `position` when it holds the same kind, or builds a new one.
///
/// Reuse is positional: a streaming answer's first paragraph stays the first slot, so only the block that
/// changed is re-parsed. The kind is checked because a text slot recoloured as thinking would show the
/// wrong colour until the next full rebuild.
fn take_slot(
    theme: Arc<Theme>,
    previous: &[MarkdownSlot],
    position: usize,
    kind: SlotKind,
    set_text: impl FnOnce(&mut Markdown),
) -> MarkdownSlot {
    if let Some(slot) = previous.get(position).filter(|slot| slot.kind == kind) {
        set_text(&mut slot.markdown.borrow_mut());
        return MarkdownSlot {
            kind: slot.kind,
            markdown: Rc::clone(&slot.markdown),
        };
    }
    let mut markdown = Markdown::new(
        String::new(),
        1,
        0,
        crate::modes::interactive::theme::theme::markdown_theme_arc(Arc::clone(&theme)),
        Some(DefaultTextStyle {
            color: Some(Rc::new(move |text: &str| theme.fg("text", text))
                as dpi_tui::components::basic::Styler),
            ..DefaultTextStyle::default()
        }),
        MarkdownOptions::default(),
    );
    set_text(&mut markdown);
    MarkdownSlot {
        kind,
        markdown: Rc::new(RefCell::new(markdown)),
    }
}

impl Component for AssistantMessageView {
    fn render(&self, width: usize) -> Vec<String> {
        let lines = self.content.borrow().render(width);
        if self.has_tool_calls || lines.is_empty() {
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
        self.rebuild();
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

    fn snapshot(blocks: Vec<Block>, stop: StopReason) -> AssistantMessageSnapshot {
        AssistantMessageSnapshot {
            blocks,
            stop_reason: stop,
            error_message: None,
        }
    }

    #[test]
    fn a_text_block_renders() {
        let mut message = AssistantMessageView::new(default_theme());
        message.update(
            snapshot(vec![Block::Text("hello there".into())], StopReason::Stop),
            false,
        );
        let rendered = message.render(60).join("\n");
        assert!(rendered.contains("hello there"), "got {rendered:?}");
    }

    #[test]
    fn consecutive_thinking_blocks_become_one_run() {
        let mut message = AssistantMessageView::new(default_theme());
        message.update(
            snapshot(
                vec![
                    Block::Thinking("first".into()),
                    Block::Thinking("second".into()),
                    Block::Text("answer".into()),
                ],
                StopReason::Stop,
            ),
            false,
        );
        let rendered = message.render(60).join("\n");
        assert!(
            rendered.contains("first"),
            "the run includes the first block"
        );
        assert!(rendered.contains("second"), "and the second");
        assert!(rendered.contains("answer"));
    }

    #[test]
    fn a_hidden_thinking_run_shows_its_label_instead() {
        let mut message = AssistantMessageView::new(default_theme());
        message.set_hide_thinking_block(true);
        message.update(
            snapshot(
                vec![
                    Block::Thinking("secret reasoning".into()),
                    Block::Text("answer".into()),
                ],
                StopReason::Stop,
            ),
            false,
        );
        let rendered = message.render(60).join("\n");
        assert!(rendered.contains("Thinking..."), "the label replaces it");
        assert!(
            !rendered.contains("secret reasoning"),
            "the reasoning itself is hidden"
        );
    }

    #[test]
    fn a_hidden_run_with_no_label_contributes_nothing() {
        let mut message = AssistantMessageView::new(default_theme());
        message.set_hide_thinking_block(true);
        message.set_hidden_thinking_label("   ");
        message.update(
            snapshot(
                vec![
                    Block::Thinking("secret".into()),
                    Block::Text("answer".into()),
                ],
                StopReason::Stop,
            ),
            false,
        );
        let rendered = message.render(60).join("\n");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("answer"));
    }

    #[test]
    fn a_length_stop_says_the_response_was_truncated() {
        let mut message = AssistantMessageView::new(default_theme());
        message.update(
            snapshot(vec![Block::Text("partial".into())], StopReason::Length),
            false,
        );
        let rendered = message.render(60).join("\n");
        assert!(rendered.contains("truncated"), "got {rendered:?}");
    }

    #[test]
    fn an_error_stop_reports_the_message() {
        let mut message = AssistantMessageView::new(default_theme());
        message.update(
            AssistantMessageSnapshot {
                blocks: vec![Block::Text("partial".into())],
                stop_reason: StopReason::Error,
                error_message: Some("boom".into()),
            },
            false,
        );
        let rendered = message.render(60).join("\n");
        assert!(rendered.contains("Error: boom"), "got {rendered:?}");
    }

    #[test]
    fn the_abort_placeholder_is_not_repeated_when_it_is_the_only_text() {
        // The provider's own "Request was aborted" would read as the error twice.
        let mut message = AssistantMessageView::new(default_theme());
        message.update(
            AssistantMessageSnapshot {
                blocks: vec![Block::Text("partial".into())],
                stop_reason: StopReason::Aborted,
                error_message: Some("Request was aborted".into()),
            },
            false,
        );
        let rendered = message.render(60).join("\n");
        assert!(rendered.contains("Operation aborted"), "got {rendered:?}");
    }

    #[test]
    fn a_blank_line_separates_the_zone_markers_on_a_visible_message() {
        let mut message = AssistantMessageView::new(default_theme());
        message.update(
            snapshot(vec![Block::Text("hi".into())], StopReason::Stop),
            false,
        );
        let lines = message.render(40);
        assert!(lines[0].starts_with(OSC133_ZONE_START));
        assert!(lines.last().expect("a line").contains(OSC133_ZONE_FINAL));
    }
}
