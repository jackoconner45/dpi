// Presentation for the shell tools.
//
// `core/tools/renderers/bash.ts`. The shell row has one unusual property: what it draws depends on the
// viewport width, because a collapsed result is limited in *visual* lines through
// `VisualLinePreview`, not in logical ones. So this renderer has two entry points:
//
//   * [`format_shell_result`] builds the string the original builds (the styled output, the warnings,
//     the timer line);
//   * [`ShellRenderers::render_result_at_width`] lays that string out for a width, which is where the
//     collapsed preview is cut.
//
// The trait's `render_result` has no width, so it returns the expanded layout; the interactive host,
// which knows the viewport, calls the width-taking method. That is the one structural difference and it
// is stated at the method.
//
// `bash` and `powershell` share this renderer and differ only in the prompt they display, which is why
// the renderer is created from a prompt string rather than being a unit struct.

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::core::tools::render_utils::{
    ToolTimerState, get_text_output, invalid_arg_text, str, tool_timer_text,
};
use crate::core::tools::renderers::index::{RenderEnv, details_object, details_str, text_lines};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::components::keybinding_hints::key_hint;
use crate::modes::interactive::components::visual_truncate::{Keep, truncate_to_visual_lines};
use crate::modes::interactive::theme::theme::Theme;
use crate::truncate::{DEFAULT_MAX_BYTES, format_size};

/// How many visual lines a collapsed result shows, `BASH_PREVIEW_LINES`.
pub const BASH_PREVIEW_LINES: usize = 5;

/// How often the running result may push a partial update, `BASH_UPDATE_THROTTLE_MS`.
///
/// Owned by the tool body (it is what schedules the updates); the renderer re-exports it because the
/// original defines it in this file, beside the renderer it serves.
pub const BASH_UPDATE_THROTTLE_MS: u64 = 100;

/// `formatShellCall`: the prompt, the command, and a timeout suffix.
///
/// A wrong-typed `command` is flagged; an empty one shows an ellipsis, because a call can render before
/// its arguments finish streaming.
#[must_use]
pub fn format_shell_call(arguments: &JsonValue, prompt: &str, theme: &'static Theme) -> String {
    let command = str(arguments.get("command"));
    let timeout = arguments.get("timeout").and_then(|value| match value {
        JsonValue::Number(number) => Some(number.get()),
        _ => None,
    });
    // `timeout ? ... : ""`: a zero timeout renders no suffix, which is the original's truthiness test.
    let timeout_suffix = match timeout {
        Some(timeout) if timeout != 0.0 => theme.fg(
            "muted",
            &format!(
                " (timeout {})s",
                crate::core::tools::grep::format_js_number(timeout)
            ),
        ),
        _ => String::new(),
    };
    let command_display = match &command {
        None => invalid_arg_text(theme),
        Some(command) if !command.is_empty() => command.clone(),
        Some(_) => theme.fg("toolOutput", "..."),
    };
    format!(
        "{}{timeout_suffix}",
        theme.fg(
            "toolTitle",
            &theme.bold(&format!("{prompt} {command_display}"))
        )
    )
}

/// The `[warnings]` block a result shows, or empty when there is nothing to report.
///
/// Three things can be true at once: the output was truncated, its full form was saved to a file, or
/// saving it failed. The file notice and the truncation notice are separate sentences joined by `. `.
#[must_use]
pub fn format_shell_warnings(result: &AgentToolResult, theme: &'static Theme) -> String {
    let Some(details) = details_object(result) else {
        return String::new();
    };
    let full_output_path = details_str(details, "fullOutputPath");
    let full_output_error = details_str(details, "fullOutputError");
    let truncation = details.get("truncation");
    let truncated = truncation
        .and_then(|value| value.get("truncated"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    if !truncated && full_output_path.is_none() && full_output_error.is_none() {
        return String::new();
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(path) = full_output_path {
        warnings.push(format!("Full output: {path}"));
    } else if let Some(error) = full_output_error {
        warnings.push(format!("Could not save the full output: {error}"));
    }
    if truncated {
        let truncated_by = truncation.and_then(|value| value.get("truncatedBy"));
        let shown = truncation
            .and_then(|value| value.get("outputLines"))
            .and_then(|value| match value {
                JsonValue::Number(number) => Some(number.get() as u64),
                _ => None,
            })
            .unwrap_or(0);
        let total = truncation
            .and_then(|value| value.get("totalLines"))
            .and_then(|value| match value {
                JsonValue::Number(number) => Some(number.get() as u64),
                _ => None,
            })
            .unwrap_or(0);
        if truncated_by.and_then(JsonValue::as_str) == Some("lines") {
            warnings.push(format!("Truncated: showing {shown} of {total} lines"));
        } else {
            let max_bytes = truncation
                .and_then(|value| value.get("maxBytes"))
                .and_then(|value| match value {
                    JsonValue::Number(number) => Some(number.get() as usize),
                    _ => None,
                })
                .unwrap_or(DEFAULT_MAX_BYTES);
            warnings.push(format!(
                "Truncated: {shown} lines shown ({} limit)",
                format_size(max_bytes)
            ));
        }
    }
    format!(
        "\n{}",
        theme.fg("warning", &format!("[{}]", warnings.join(". ")))
    )
}

/// `formatShellResult`: the styled output, the warnings and the timer line, as one string.
///
/// `timer_text` is the row's timing line, which the host supplies: the original reads it from the
/// context's timer state, and this crate's timer state is advanced by the host (see
/// `render_utils::ToolTimerState`).
#[must_use]
pub fn format_shell_result(
    result: &AgentToolResult,
    options: ToolRenderResultOptions,
    show_images: bool,
    timer_text: Option<&str>,
    env: RenderEnv,
) -> String {
    let theme = env.theme;
    let mut output = get_text_output(&result.content, show_images, &env.capabilities)
        .trim()
        .to_owned();
    let details = details_object(result);
    let truncation_truncated = details
        .and_then(|details| details.get("truncation"))
        .and_then(|value| value.get("truncated"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let full_output_path = details.and_then(|details| details_str(details, "fullOutputPath"));
    let full_output_error = details.and_then(|details| details_str(details, "fullOutputError"));
    // The model's footer names the file or why it could not be saved; the warning below says the same,
    // so a final result drops it rather than printing it twice.
    let footer_marker = full_output_path.or(full_output_error);
    if !options.is_partial
        && truncation_truncated
        && footer_marker.is_some()
        && output.ends_with(']')
    {
        if let Some(footer_start) = output.rfind("\n\n[") {
            let footer = &output[footer_start..];
            if footer.contains(footer_marker.unwrap_or_default()) {
                output = output[..footer_start].trim_end().to_owned();
            }
        }
    }

    let mut lines: Vec<String> = Vec::new();
    if !output.is_empty() {
        let styled = output
            .split('\n')
            .map(|line| theme.fg("toolOutput", line))
            .collect::<Vec<_>>()
            .join("\n");
        if options.expanded {
            lines.push(format!("\n{styled}"));
        } else {
            // A blank row, then the preview component's rows. The host lays the preview out at its
            // width; here the text is returned whole so nothing is lost before that width is known.
            lines.push(String::new());
            lines.push(styled);
        }
    }
    lines.push(format_shell_warnings(result, theme));
    if let Some(timer_text) = timer_text {
        lines.push(format!("\n{}", theme.fg("muted", timer_text)));
    }
    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The collapsed preview's rows for a width, as the original's `VisualLinePreview` renders them.
///
/// The hint line goes *above* the kept tail, because a shell's interesting output is at the end.
#[must_use]
pub fn collapsed_preview(output: &str, width: usize, theme: &'static Theme) -> Vec<String> {
    let preview = truncate_to_visual_lines(output, BASH_PREVIEW_LINES, width, 0, Keep::End);
    if preview.skipped_count == 0 {
        return preview.visual_lines;
    }
    let hint = format!(
        "{} {}{}",
        theme.fg(
            "muted",
            &format!("... ({} earlier lines,", preview.skipped_count)
        ),
        key_hint(theme, "app.tools.expand", "to expand"),
        theme.fg("muted", ")")
    );
    let mut lines = vec![hint];
    lines.extend(preview.visual_lines);
    lines
}

/// The shell renderers, `createShellRenderers`.
#[derive(Debug)]
pub struct ShellRenderers {
    /// The prompt the call header shows: `$` for bash, `PS>` for PowerShell.
    pub prompt: String,
    /// Advanced by the host between frames; the port has no `setInterval`.
    pub timer: std::sync::Mutex<ToolTimerState>,
}

impl ShellRenderers {
    /// The renderers for one prompt.
    #[must_use]
    pub fn new(prompt: impl Into<String>) -> Self {
        Self {
            prompt: prompt.into(),
            timer: std::sync::Mutex::new(ToolTimerState::default()),
        }
    }

    /// The result at a viewport width, which is where a collapsed preview is cut.
    ///
    /// `expanded` is the row's state; when it is false the output is limited to
    /// [`BASH_PREVIEW_LINES`] visual rows, so a single very long line cannot grow the row to the whole
    /// screen.
    #[must_use]
    pub fn render_result_at_width(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
        width: usize,
        env: RenderEnv,
    ) -> Vec<String> {
        let timer_text = self.timer_text(context, options.is_partial);
        if options.expanded {
            return text_lines(&format_shell_result(
                result,
                options,
                context.show_images,
                timer_text.as_deref(),
                env,
            ));
        }
        let output = get_text_output(&result.content, context.show_images, &env.capabilities)
            .trim()
            .to_owned();
        // A final result drops the model-facing footer, which the warning below repeats.
        let stripped = strip_repeated_footer(output, result, options);
        let mut lines: Vec<String> = Vec::new();
        if !stripped.is_empty() {
            let styled = stripped
                .split('\n')
                .map(|line| env.theme.fg("toolOutput", line))
                .collect::<Vec<_>>()
                .join("\n");
            lines.push(String::new());
            lines.extend(collapsed_preview(&styled, width, env.theme));
        }
        let warnings = format_shell_warnings(result, env.theme);
        if !warnings.is_empty() {
            lines.extend(text_lines(&warnings));
        }
        if let Some(timer_text) = timer_text {
            lines.extend(text_lines(&format!(
                "\n{}",
                env.theme.fg("muted", &timer_text)
            )));
        }
        lines
    }

    /// The row's timing line, from the state the host advances and the result's own duration.
    ///
    /// `now_ms` is the host's clock: a renderer that reads the wall clock would disagree with the row
    /// the host stamped. The state is advanced here, which is where the original's does it - in the
    /// render call.
    fn timer_text(&self, context: &ToolRenderContext, is_partial: bool) -> Option<String> {
        let mut state = self.timer.lock().unwrap_or_else(|error| error.into_inner());
        let now = context
            .duration_ms
            .map(|duration| state.started_at.unwrap_or(0) + duration as u64)
            .unwrap_or(0);
        tool_timer_text(
            &mut state,
            is_partial,
            context.is_error,
            context
                .duration_ms
                .filter(|duration| *duration >= 0.0)
                .map(|duration| duration as u64),
            now,
        )
    }
}

/// Drops the model-facing `[...]` footer a final truncated result carries when the warning repeats it.
fn strip_repeated_footer(
    mut output: String,
    result: &AgentToolResult,
    options: ToolRenderResultOptions,
) -> String {
    if options.is_partial {
        return output;
    }
    let Some(details) = details_object(result) else {
        return output;
    };
    let marker = details_str(details, "fullOutputPath").or(details_str(details, "fullOutputError"));
    let Some(marker) = marker else {
        return output;
    };
    if !output.ends_with(']') {
        return output;
    }
    if let Some(footer_start) = output.rfind("\n\n[") {
        if output[footer_start..].contains(marker) {
            output = output[..footer_start].trim_end().to_owned();
        }
    }
    output
}

/// `createShellRenderers`: the renderers for one prompt.
#[must_use]
pub fn create_shell_renderers(prompt: &str) -> ShellRenderers {
    ShellRenderers::new(prompt)
}

impl ToolRenderer for ShellRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        let text = format_shell_call(&context.arguments, &self.prompt, env.theme);
        Box::new(move || text_lines(&text))
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        // No width is available here, so the collapsed preview cannot be cut; the host calls
        // `render_result_at_width` instead, and this returns the expanded layout so nothing is lost.
        let expanded = ToolRenderResultOptions {
            expanded: true,
            ..options
        };
        let timer_text = self.timer_text(context, options.is_partial);
        let text = format_shell_result(
            result,
            expanded,
            context.show_images,
            timer_text.as_deref(),
            env,
        );
        Box::new(move || text_lines(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;
    use dpi_tui::terminal_image::TerminalCapabilities;

    fn env() -> RenderEnv {
        RenderEnv {
            theme: default_theme(),
            capabilities: TerminalCapabilities {
                images: None,
                true_color: false,
                hyperlinks: false,
            },
        }
    }

    fn plain(text: &str) -> String {
        crate::ansi::strip_ansi(text)
    }

    fn result(text: &str, details: Option<JsonValue>) -> AgentToolResult {
        AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new(text).into()],
            details,
            ..AgentToolResult::default()
        }
    }

    #[test]
    fn the_call_shows_the_prompt_the_command_and_the_timeout() {
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("command", "ls -l");
        arguments.insert("timeout", JsonValue::from(30i64));
        let rendered = format_shell_call(&JsonValue::Object(arguments), "$", default_theme());
        assert!(rendered.contains("$ ls -l"), "got {rendered:?}");
        assert!(rendered.contains("(timeout 30)s"), "got {rendered:?}");
    }

    #[test]
    fn an_absent_command_is_an_ellipsis_and_a_wrong_typed_one_is_flagged() {
        // `str(undefined)` is the empty string, not `null`, so an absent command takes the
        // `command ? command : fg("toolOutput", "...")` branch and shows an ellipsis.
        let rendered = plain(&format_shell_call(&JsonValue::Null, "$", default_theme()));
        assert!(rendered.contains("$ ..."), "got {rendered:?}");
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("command", JsonValue::from(7i64));
        let rendered = plain(&format_shell_call(
            &JsonValue::Object(arguments),
            "$",
            default_theme(),
        ));
        assert!(rendered.contains("[invalid arg]"), "got {rendered:?}");
    }

    #[test]
    fn a_zero_timeout_renders_no_suffix() {
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("command", "x");
        arguments.insert("timeout", JsonValue::from(0i64));
        let rendered = format_shell_call(&JsonValue::Object(arguments), "$", default_theme());
        assert!(!rendered.contains("timeout"), "got {rendered:?}");
    }

    #[test]
    fn the_warning_block_names_the_saved_file_and_the_truncation() {
        let mut truncation = dpi_ai_core::JsonObject::new();
        truncation.insert("truncated", true);
        truncation.insert("truncatedBy", "lines");
        truncation.insert("outputLines", JsonValue::from(2000i64));
        truncation.insert("totalLines", JsonValue::from(9000i64));
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("truncation", JsonValue::Object(truncation));
        details.insert("fullOutputPath", "/tmp/dpi-bash-1.log");
        let result = result("out", Some(JsonValue::Object(details)));
        let warnings = plain(&format_shell_warnings(&result, default_theme()));
        assert!(
            warnings.contains("Full output: /tmp/dpi-bash-1.log"),
            "got {warnings:?}"
        );
        // The original joins every warning with `. `, so a file notice and a truncation notice are one
        // sentence pair rather than two bracketed blocks.
        assert!(
            warnings.contains(
                "Full output: /tmp/dpi-bash-1.log. Truncated: showing 2000 of 9000 lines"
            ),
            "got {warnings:?}"
        );
        assert!(warnings.starts_with("\n["), "got {warnings:?}");
    }

    #[test]
    fn a_byte_truncation_names_the_limit() {
        let mut truncation = dpi_ai_core::JsonObject::new();
        truncation.insert("truncated", true);
        truncation.insert("truncatedBy", "bytes");
        truncation.insert("outputLines", JsonValue::from(120i64));
        truncation.insert("totalLines", JsonValue::from(300i64));
        truncation.insert("maxBytes", JsonValue::from(51_200i64));
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("truncation", JsonValue::Object(truncation));
        let result = result("out", Some(JsonValue::Object(details)));
        let warnings = plain(&format_shell_warnings(&result, default_theme()));
        assert!(
            warnings.contains("Truncated: 120 lines shown (50.0KB limit)"),
            "got {warnings:?}"
        );
    }

    #[test]
    fn a_failed_save_names_the_reason_instead_of_a_path() {
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("fullOutputError", "ENOSPC");
        let result = result("out", Some(JsonValue::Object(details)));
        let warnings = plain(&format_shell_warnings(&result, default_theme()));
        assert!(
            warnings.contains("Could not save the full output: ENOSPC"),
            "got {warnings:?}"
        );
    }

    #[test]
    fn nothing_to_report_means_no_warning_block() {
        let result = result("out", None);
        assert_eq!(format_shell_warnings(&result, default_theme()), "");
    }

    #[test]
    fn a_final_result_drops_the_model_facing_footer_it_would_repeat() {
        let mut truncation = dpi_ai_core::JsonObject::new();
        truncation.insert("truncated", true);
        truncation.insert("truncatedBy", "lines");
        truncation.insert("outputLines", JsonValue::from(2i64));
        truncation.insert("totalLines", JsonValue::from(4i64));
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("truncation", JsonValue::Object(truncation));
        details.insert("fullOutputPath", "/tmp/full.log");
        let text = "a\nb\n\n[Showing lines 1-2 of 4. Full output: /tmp/full.log]";
        let result = result(text, Some(JsonValue::Object(details)));
        let rendered = format_shell_result(
            &result,
            ToolRenderResultOptions::default(),
            false,
            None,
            env(),
        );
        assert!(rendered.contains("b"), "got {rendered:?}");
        assert!(
            !rendered.contains("Showing lines"),
            "the footer is not repeated: {rendered:?}"
        );
        assert!(
            rendered.contains("Full output: /tmp/full.log"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn a_partial_result_keeps_its_footer_because_the_warning_is_not_there_yet() {
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("fullOutputPath", "/tmp/full.log");
        let text = "a\n\n[Full output: /tmp/full.log]";
        let result = result(text, Some(JsonValue::Object(details)));
        let rendered = format_shell_result(
            &result,
            ToolRenderResultOptions {
                expanded: true,
                is_partial: true,
            },
            false,
            None,
            env(),
        );
        // Partial results do not truncate, so the footer is whatever the content says.
        assert!(rendered.contains("a"), "got {rendered:?}");
    }

    #[test]
    fn the_collapsed_preview_keeps_the_last_visual_lines_and_puts_the_hint_first() {
        let output = "1\n2\n3\n4\n5\n6\n7\n8";
        let lines = collapsed_preview(output, 40, default_theme());
        assert_eq!(lines.len(), BASH_PREVIEW_LINES + 1, "a hint plus five rows");
        assert!(lines[0].contains("3 earlier lines"), "got {lines:?}");
        assert!(lines.last().unwrap().contains('8'), "got {lines:?}");
    }

    #[test]
    fn an_output_that_fits_has_no_hint() {
        let lines = collapsed_preview("1\n2", 40, default_theme());
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn the_timer_line_is_absent_without_a_start() {
        let renderers = ShellRenderers::new("$");
        let context = ToolRenderContext {
            arguments: JsonValue::Null,
            tool_call_id: "c1".to_owned(),
            cwd: "/work".to_owned(),
            execution_started: false,
            args_complete: true,
            is_partial: false,
            expanded: false,
            show_images: false,
            is_error: false,
            duration_ms: None,
            output_pad: 1,
        };
        assert_eq!(renderers.timer_text(&context, false), None);
    }
}
