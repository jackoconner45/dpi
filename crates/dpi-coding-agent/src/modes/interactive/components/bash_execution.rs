// A bash command's execution, streaming its output between two borders.
//
// `bash-execution.ts` is 232 lines and four ideas:
//
//   1. **Output arrives in chunks that do not align to lines.** A chunk's first piece continues the previous
//      line, which is why `append_output` appends to the last line rather than pushing a new one.
//   2. **Two different truncations.** The *context* truncation (`truncateTail` at the model's limits) decides
//      what the transcript may hold; the *preview* truncation decides how much of that fits on screen while
//      collapsed. A command can be under the preview limit and still over the context one, which is why both
//      notes can appear.
//   3. **`!!` commands are dimmed.** Their output is excluded from the model's context, and the border colour
//      says so - `dim` instead of `bashMode`.
//   4. **Collapsed output is limited in visual lines, not logical ones.** One long line would otherwise
//      wrap across the whole screen, which is why the collapsed path goes through `truncate_to_visual_lines`.
//
// The host drives two things the original owns an event loop for: the loader's frame (`tick`) and the
// command's own completion (`set_complete`).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use dpi_tui::component::{Component, SharedComponent};
use dpi_tui::components::basic::{Container, Text};
use dpi_tui::components::loader::Loader;
use dpi_tui::components::style::Painter;
use dpi_tui::render_handle::RenderHandle;

use crate::ansi::strip_ansi;
use crate::messages::BashExecutionMessage;
use crate::modes::interactive::components::keybinding_hints::{key_hint_with, key_text};
use crate::modes::interactive::components::leaves::DynamicBorder;
use crate::modes::interactive::components::visual_truncate::truncate_to_visual_lines;
use crate::modes::interactive::theme::theme::Theme;
use crate::truncate::{
    DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, TruncationOptions, TruncationResult, truncate_tail,
};

/// How many lines a collapsed command shows.
const PREVIEW_LINES: usize = 20;

/// Where a command stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BashStatus {
    /// Still running.
    Running,
    /// Finished successfully.
    Complete,
    /// The user interrupted it.
    Cancelled,
    /// Finished with a non-zero exit code.
    Error,
}

/// How a command ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BashCompletion {
    /// The exit code, when there was one.
    pub exit_code: Option<i32>,
    /// Whether the user cancelled it.
    pub cancelled: bool,
    /// The truncation the tool reported, if it truncated.
    pub truncation: Option<TruncationResult>,
    /// Where the full output was saved.
    pub full_output_path: Option<String>,
    /// Why the full output could not be saved.
    pub full_output_error: Option<String>,
}

/// A command's execution, rendering its streamed output between two borders.
pub struct BashExecution {
    command: String,
    /// Which token colours the border: `dim` for an excluded command, `bashMode` otherwise.
    color_key: &'static str,
    output_pad: usize,
    output_lines: Vec<String>,
    status: BashStatus,
    completion: BashCompletion,
    expanded: bool,
    theme: Arc<Theme>,
    loader: Loader,
    content: RefCell<Container>,
}

impl BashExecution {
    /// A command that has just started.
    ///
    /// `exclude_from_context` is the `!!` prefix: the output is hidden from the model, and the dimmer border
    /// is the only cue that it is.
    pub fn new(
        command: impl Into<String>,
        theme: Arc<Theme>,
        render_handle: Option<RenderHandle>,
        exclude_from_context: bool,
        output_pad: usize,
    ) -> Self {
        let color_key = if exclude_from_context {
            "dim"
        } else {
            "bashMode"
        };
        let spinner_theme = Arc::clone(&theme);
        let spinner: Painter =
            std::rc::Rc::new(move |text: &str| spinner_theme.fg(color_key, text));
        let message_theme = Arc::clone(&theme);
        let message_styler: Painter =
            std::rc::Rc::new(move |text: &str| message_theme.fg("muted", text));
        let loader = Loader::new(
            render_handle,
            spinner,
            message_styler,
            format!("Running... ({} to cancel)", key_text("app.interrupt")),
            None,
        );
        let mut execution = Self {
            command: command.into(),
            color_key,
            output_pad,
            output_lines: Vec::new(),
            status: BashStatus::Running,
            completion: BashCompletion::default(),
            expanded: false,
            theme,
            loader,
            content: RefCell::new(Container::new()),
        };
        execution.rebuild();
        execution
    }

    /// The raw output, which becomes the transcript message.
    #[must_use]
    pub fn output(&self) -> String {
        self.output_lines.join("\n")
    }

    /// The command that ran.
    #[must_use]
    pub fn command(&self) -> &str {
        &self.command
    }

    /// Whether the output is expanded to the full context window.
    #[must_use]
    pub fn is_expanded(&self) -> bool {
        self.expanded
    }

    /// Shows the whole output, or the preview.
    pub fn set_expanded(&mut self, expanded: bool) {
        self.expanded = expanded;
        self.rebuild();
    }

    /// Replaces the horizontal padding.
    pub fn set_output_pad(&mut self, output_pad: usize) {
        self.output_pad = output_pad;
        self.rebuild();
    }

    /// Begins the loader's animation.
    pub fn start(&mut self, now_ms: u64) {
        self.loader.start(now_ms);
    }

    /// Advances the loader's frame.
    pub fn tick(&mut self, now_ms: u64) {
        self.loader.tick(now_ms);
    }

    /// Appends a chunk of output.
    ///
    /// The chunk is unwrapped of ANSI first - a command must not be able to paint the transcript - and its
    /// carriage returns become newlines, because a progress bar writes with `\r`. The first piece continues
    /// the last line: chunks split wherever the pipe filled, not at line boundaries.
    pub fn append_output(&mut self, chunk: &str) {
        let clean = strip_ansi(chunk).replace("\r\n", "\n").replace('\r', "\n");
        let mut new_lines: Vec<&str> = clean.split('\n').collect();
        if self.output_lines.is_empty() {
            self.output_lines
                .extend(new_lines.into_iter().map(str::to_owned));
        } else {
            // The first piece belongs on the line that was already open.
            if let Some(first) = new_lines.first() {
                if let Some(last) = self.output_lines.last_mut() {
                    last.push_str(first);
                }
            }
            new_lines.remove(0);
            self.output_lines
                .extend(new_lines.into_iter().map(str::to_owned));
        }
        self.rebuild();
    }

    /// Records how the command ended and stops the spinner.
    pub fn set_complete(&mut self, completion: BashCompletion) {
        self.status = if completion.cancelled {
            BashStatus::Cancelled
        } else if completion.exit_code.is_some_and(|code| code != 0) {
            BashStatus::Error
        } else {
            BashStatus::Complete
        };
        self.completion = completion;
        self.loader.stop();
        self.rebuild();
    }

    /// Which state the command is in.
    #[must_use]
    pub fn status(&self) -> BashStatus {
        self.status
    }

    /// Rebuilds the content between the borders.
    fn rebuild(&mut self) {
        let mut content = self.content.borrow_mut();
        content.clear();

        // The context truncation decides what the transcript may hold, which is the same limit the bash tool
        // applies; the preview then decides how much of it fits on screen.
        let full_output = self.output_lines.join("\n");
        let context_truncation = truncate_tail(
            &full_output,
            TruncationOptions {
                max_lines: Some(DEFAULT_MAX_LINES),
                max_bytes: Some(DEFAULT_MAX_BYTES),
            },
        );
        let available: Vec<String> = if context_truncation.content.is_empty() {
            Vec::new()
        } else {
            context_truncation
                .content
                .split('\n')
                .map(str::to_owned)
                .collect()
        };

        let preview_visible = available.len().min(PREVIEW_LINES);
        let hidden_line_count = available.len() - preview_visible;

        // The command header.
        let theme = Arc::clone(&self.theme);
        let color_key = self.color_key;
        content.add_child(Rc::new(RefCell::new(Text::new(
            theme.fg(color_key, &theme.bold(&format!("$ {}", self.command))),
            self.output_pad,
            0,
            None,
        ))) as SharedComponent);

        if !available.is_empty() {
            if self.expanded {
                let styled = available
                    .iter()
                    .map(|line| theme.fg("muted", line))
                    .collect::<Vec<_>>()
                    .join("\n");
                content.add_child(Rc::new(RefCell::new(Text::new(
                    format!("\n{styled}"),
                    self.output_pad,
                    0,
                    None,
                ))) as SharedComponent);
            } else {
                // Only the visible tail, then truncated again by visual lines: a logical-line limit would let
                // one long line fill the screen.
                let styled = available[hidden_line_count..]
                    .iter()
                    .map(|line| theme.fg("muted", line))
                    .collect::<Vec<_>>()
                    .join("\n");
                let styled_input = format!("\n{styled}");
                content.add_child(Rc::new(RefCell::new(VisualTail::new(
                    styled_input,
                    PREVIEW_LINES,
                    self.output_pad,
                ))) as SharedComponent);
            }
        }

        // A running command's spinner is rendered by `render` rather than as a child: the loader is owned by
        // this component so it can be ticked, and a child would need a shareable handle for no benefit.
        if self.status == BashStatus::Running {
            return;
        }

        let mut status_parts: Vec<String> = Vec::new();
        if hidden_line_count > 0 {
            if self.expanded {
                status_parts.push(format!(
                    "{}{}{}",
                    theme.fg("muted", "("),
                    key_hint_with(&theme, "app.tools.expand", "to collapse"),
                    theme.fg("muted", ")")
                ));
            } else {
                status_parts.push(format!(
                    "{}{}{}",
                    theme.fg("muted", &format!("... {hidden_line_count} more lines (")),
                    key_hint_with(&theme, "app.tools.expand", "to expand"),
                    theme.fg("muted", ")")
                ));
            }
        }
        match self.status {
            BashStatus::Cancelled => status_parts.push(theme.fg("warning", "(cancelled)")),
            BashStatus::Error => status_parts.push(theme.fg(
                "error",
                &format!("(exit {})", self.completion.exit_code.unwrap_or_default()),
            )),
            _ => {}
        }
        // Either truncation triggers the note: the tool's own, or the context one this component applied.
        let was_truncated = self
            .completion
            .truncation
            .as_ref()
            .is_some_and(|result| result.truncated)
            || context_truncation.truncated;
        if was_truncated {
            status_parts.push(
                theme.fg(
                    "warning",
                    // The note is a method on the transcript message, so the same text serves the renderer and a
                    // reloaded session; building a minimal message here keeps one definition of it.
                    &BashExecutionMessage {
                        command: String::new(),
                        output: String::new(),
                        exit_code: self.completion.exit_code.map(i64::from),
                        cancelled: self.completion.cancelled,
                        truncated: true,
                        full_output_path: self.completion.full_output_path.clone(),
                        full_output_error: self.completion.full_output_error.clone(),
                        exclude_from_context: self.color_key == "dim",
                        // The note does not read the timestamp; zero is honest about that.
                        timestamp: dpi_ai_core::JsNumber::new(0.0),
                    }
                    .truncation_note(),
                ),
            );
        }
        if !status_parts.is_empty() {
            content.add_child(Rc::new(RefCell::new(Text::new(
                format!("\n{}", status_parts.join("\n")),
                self.output_pad,
                0,
                None,
            ))) as SharedComponent);
        }
    }
}

impl Component for BashExecution {
    fn render(&self, width: usize) -> Vec<String> {
        let theme = Arc::clone(&self.theme);
        let color_key = self.color_key;
        let border: Painter = std::rc::Rc::new(move |text: &str| theme.fg(color_key, text));
        let mut lines = Vec::new();
        // The original's child order: a spacer, the top border, the content, the bottom border.
        lines.push(String::new());
        lines.extend(DynamicBorder::with_style(border.clone()).render(width));
        lines.extend(self.content.borrow().render(width));
        if self.status == BashStatus::Running {
            lines.extend(self.loader.render(width));
        }
        lines.extend(DynamicBorder::with_style(border).render(width));
        lines
    }

    fn invalidate(&mut self) {
        self.rebuild();
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// The collapsed preview: styled text limited to a number of visual lines.
///
/// A small component of its own because the cache is per width and the parent rebuilds on every chunk; a
/// fresh truncation per frame would re-wrap the whole preview for each streamed line.
struct VisualTail {
    styled_input: String,
    max_visual_lines: usize,
    padding_x: usize,
    cache: RefCell<Option<(usize, Vec<String>)>>,
}

impl VisualTail {
    fn new(styled_input: String, max_visual_lines: usize, padding_x: usize) -> Self {
        Self {
            styled_input,
            max_visual_lines,
            padding_x,
            cache: RefCell::new(None),
        }
    }
}

impl Component for VisualTail {
    fn render(&self, width: usize) -> Vec<String> {
        let mut cache = self.cache.borrow_mut();
        if let Some((cached_width, lines)) = cache.as_ref() {
            if *cached_width == width {
                return lines.clone();
            }
        }
        let result = truncate_to_visual_lines(
            &self.styled_input,
            self.max_visual_lines,
            width,
            self.padding_x,
            crate::modes::interactive::components::visual_truncate::Keep::End,
        );
        *cache = Some((width, result.visual_lines.clone()));
        result.visual_lines
    }

    fn invalidate(&mut self) {
        *self.cache.borrow_mut() = None;
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    fn new_execution() -> BashExecution {
        BashExecution::new("echo hi", Arc::new(default_theme().clone()), None, false, 1)
    }

    #[test]
    fn a_fresh_command_is_running_and_shows_its_header() {
        let execution = new_execution();
        assert_eq!(execution.status(), BashStatus::Running);
        let rendered = execution.render(60).join("\n");
        assert!(rendered.contains("echo hi"), "the command is shown");
    }

    #[test]
    fn a_chunk_continuing_a_line_appends_to_it() {
        let mut execution = new_execution();
        execution.append_output("abc");
        execution.append_output("def");
        // Two chunks with no newline between them are one line, which is what a stream does.
        assert_eq!(execution.output(), "abcdef");
    }

    #[test]
    fn a_chunk_with_newlines_starts_new_lines() {
        let mut execution = new_execution();
        execution.append_output("one\ntwo\n");
        execution.append_output("three");
        assert_eq!(execution.output(), "one\ntwo\nthree");
    }

    #[test]
    fn a_carriage_return_becomes_a_newline() {
        // A progress bar writes with `\r`; each update is its own line rather than overwriting.
        let mut execution = new_execution();
        execution.append_output("10%\r50%\r100%\n");
        assert_eq!(execution.output(), "10%\n50%\n100%\n");
    }

    #[test]
    fn ansi_is_stripped_from_output() {
        // A command must not be able to paint the transcript.
        let mut execution = new_execution();
        execution.append_output("\x1b[31mred\x1b[39m");
        assert_eq!(execution.output(), "red");
    }

    #[test]
    fn a_non_zero_exit_is_an_error_and_zero_is_not() {
        let mut execution = new_execution();
        execution.set_complete(BashCompletion {
            exit_code: Some(2),
            ..BashCompletion::default()
        });
        assert_eq!(execution.status(), BashStatus::Error);

        let mut execution = new_execution();
        execution.set_complete(BashCompletion {
            exit_code: Some(0),
            ..BashCompletion::default()
        });
        assert_eq!(execution.status(), BashStatus::Complete);
    }

    #[test]
    fn cancelling_wins_over_the_exit_code() {
        // An interrupted command usually reports an exit code too; cancelled is the useful state.
        let mut execution = new_execution();
        execution.set_complete(BashCompletion {
            exit_code: Some(130),
            cancelled: true,
            ..BashCompletion::default()
        });
        assert_eq!(execution.status(), BashStatus::Cancelled);
    }

    #[test]
    fn a_missing_exit_code_counts_as_success() {
        // `exitCode !== undefined && exitCode !== null` is the original's check, so an absent code is not
        // an error.
        let mut execution = new_execution();
        execution.set_complete(BashCompletion {
            exit_code: None,
            ..BashCompletion::default()
        });
        assert_eq!(execution.status(), BashStatus::Complete);
    }

    #[test]
    fn a_large_output_reports_truncation() {
        // Over the context limit, so the context truncation fires even without the tool reporting one.
        let mut execution = new_execution();
        let many = (0..DEFAULT_MAX_LINES + 10)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        execution.append_output(&many);
        execution.set_complete(BashCompletion::default());
        let rendered = execution.render(80).join("\n");
        assert!(rendered.contains("truncated"), "got a truncation note");
    }

    #[test]
    fn a_collapsed_preview_counts_the_hidden_lines() {
        let mut execution = new_execution();
        let many = (0..PREVIEW_LINES + 5)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        execution.append_output(&many);
        execution.set_complete(BashCompletion::default());
        let rendered = execution.render(80).join("\n");
        assert!(rendered.contains("more lines"), "got {rendered:?}");
        assert!(rendered.contains("to expand"), "the key hint is shown");
    }

    #[test]
    fn expanding_shows_the_collapse_hint_instead() {
        let mut execution = new_execution();
        let many = (0..PREVIEW_LINES + 5)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        execution.append_output(&many);
        execution.set_complete(BashCompletion::default());
        execution.set_expanded(true);
        assert!(execution.is_expanded());
        let rendered = execution.render(80).join("\n");
        assert!(rendered.contains("to collapse"), "got a hint pair");
    }

    #[test]
    fn an_excluded_command_is_dimmed_and_bordered_otherwise() {
        // The colour key is the only cue that `!!` output is out of the model's context.
        let included = BashExecution::new("ls", Arc::new(default_theme().clone()), None, false, 1);
        let excluded = BashExecution::new("ls", Arc::new(default_theme().clone()), None, true, 1);
        assert_eq!(included.color_key, "bashMode");
        assert_eq!(excluded.color_key, "dim");
    }

    #[test]
    fn every_line_fits_its_width() {
        let mut execution = new_execution();
        execution.append_output(&"x".repeat(300));
        execution.set_complete(BashCompletion::default());
        for width in [20usize, 40, 80] {
            for line in execution.render(width) {
                assert!(
                    dpi_tui::width::visible_width(&line) <= width,
                    "{line:?} wider than {width}"
                );
            }
        }
    }
}
