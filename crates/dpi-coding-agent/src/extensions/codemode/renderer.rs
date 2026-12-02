// Presentation for the codemode tool, ported from `extensions/codemode/renderer.ts`.
//
// The call shows the script; the result lists the nested tool calls with their status as they run and
// the cost of its model calls, followed by the script output without its "Script completed" header and
// the time the script is running (`Elapsed`) or took (`Took`), like a bash row. Nested calls are not
// separate tool rows, because they never reach the model as tool calls.
//
// Two details the original comments on and this port keeps:
//
//   * The script's code includes its `// @options:` line, so the options show as part of the script.
//   * The collapsed output preview limits *wrapped* lines, not logical ones: script output is often one
//     long JSON line, so limiting logical lines would leave a preview taller than the space allowed.
//
// ## Shape
//
// The port's renderer contract has no width, so - as with the shell renderers - both halves are public:
// the `format_*` function builds the text the original builds, and the width-taking method lays it out.
// The trait implementation returns the expanded layout, which is what a host that already knows its
// viewport overrides with `render_result_at_width`.
//
// ## The one behaviour that is absent
//
// The original keeps a `CodeHighlighter` in the row's state so progress redraws reuse the highlighting.
// Here the highlighting runs per frame (`highlight_code`), which is the same text at the cost of one
// re-highlight per redraw; the crate's highlighter is the plain code-block colour because
// `highlight.js` is not ported (see `core::tools::renderers::index`).

use std::sync::Mutex;

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::core::tools::render_utils::{
    ToolTimerState, get_text_output, replace_tabs, str, tool_timer_text,
};
use crate::core::tools::renderers::index::{RenderEnv, details_object, details_str, text_lines};
use crate::extensions::codemode::tool::{CodemodeNestedCall, CodemodeNestedCallStatus};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::components::keybinding_hints::key_hint;
use crate::modes::interactive::components::visual_truncate::{Keep, VisualLinePreview};
use crate::modes::interactive::theme::theme::Theme;
use dpi_tui::component::Component;

/// Logical lines of the script a collapsed call shows.
pub const CODE_PREVIEW_LINES: usize = 10;

/// Nested calls a collapsed result shows, counted from the end.
pub const CALL_PREVIEW_COUNT: usize = 8;

/// Visual lines of output a collapsed result shows.
pub const OUTPUT_PREVIEW_LINES: usize = 5;

/// Characters of a nested call's arguments a collapsed row keeps.
pub const COLLAPSED_ARGS_CHARS: usize = 80;

/// The header the sandbox's output block starts with, which the renderer drops.
///
/// `^Script (completed|failed)\nWall time [\d.]+ seconds\nOutput:\n$`.
fn is_script_header(text: &str) -> bool {
    let Some(rest) = text
        .strip_prefix("Script completed\n")
        .or_else(|| text.strip_prefix("Script failed\n"))
    else {
        return false;
    };
    let Some(rest) = rest.strip_prefix("Wall time ") else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(" seconds\nOutput:\n") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
}

/// The `... (N more <noun>, <key> to expand)` hint of a collapsed preview.
#[must_use]
pub fn expand_hint(theme: &'static Theme, hidden: usize, noun: &str) -> String {
    format!(
        "{} {}{}",
        theme.fg("muted", &format!("... ({hidden} more {noun},")),
        key_hint(theme, "app.tools.expand", "to expand"),
        theme.fg("muted", ")")
    )
}

/// A duration as `240ms` below a second, then `4.2s`.
#[must_use]
pub fn format_duration(ms: Option<f64>) -> String {
    let Some(ms) = ms else {
        return String::new();
    };
    if ms < 1000.0 {
        format!("{}ms", ms.round() as i64)
    } else {
        format!("{:.1}s", ms / 1000.0)
    }
}

/// Cents for larger amounts, two significant digits for the fractions of a cent that classifier calls
/// cost.
#[must_use]
pub fn format_cost(cost: f64) -> String {
    if cost >= 0.01 {
        format!("${cost:.2}")
    } else {
        format!("${}", two_significant_digits(cost))
    }
}

/// `Number.prototype.toPrecision(2)`, for the amounts below a cent.
///
/// A cent-level cost is a small decimal, so two significant digits are its first two non-zero digits and
/// the exponent spelling JavaScript falls back to is out of reach for a price.
fn two_significant_digits(value: f64) -> String {
    if value == 0.0 || !value.is_finite() {
        return format!("{value}");
    }
    let magnitude = value.abs().log10().floor() as i32;
    let decimals = (1 - magnitude).max(0) as usize;
    let rounded = format!("{value:.decimals$}");
    if rounded.contains('.') {
        rounded
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_owned()
    } else {
        rounded
    }
}

/// The status glyph of a nested call.
#[must_use]
pub fn status_icon(call: &CodemodeNestedCall, theme: &'static Theme) -> String {
    match call.status {
        CodemodeNestedCallStatus::Running => theme.fg("warning", "…"),
        CodemodeNestedCallStatus::Ok => theme.fg("success", "✓"),
        CodemodeNestedCallStatus::Error | CodemodeNestedCallStatus::Aborted => {
            theme.fg("error", "✗")
        }
        CodemodeNestedCallStatus::Cancelled => theme.fg("muted", "⊘"),
    }
}

/// One nested call's row: the glyph, the tool, its arguments, its duration and its cost.
#[must_use]
pub fn format_call(call: &CodemodeNestedCall, theme: &'static Theme, expanded: bool) -> String {
    let args = if !expanded && call.args.chars().count() > COLLAPSED_ARGS_CHARS {
        format!(
            "{}...",
            call.args
                .chars()
                .take(COLLAPSED_ARGS_CHARS - 3)
                .collect::<String>()
        )
    } else {
        call.args.clone()
    };
    let duration = format_duration(call.duration_ms);
    let mut line = format!(
        "{} {}",
        status_icon(call, theme),
        theme.fg("toolTitle", &call.name)
    );
    if !args.is_empty() {
        line.push(' ');
        line.push_str(&theme.fg("muted", &args));
    }
    if !duration.is_empty() {
        line.push(' ');
        line.push_str(&theme.fg("dim", &duration));
    }
    if let Some(cost) = call.cost.filter(|cost| *cost != 0.0) {
        line.push(' ');
        line.push_str(&theme.fg("dim", &format_cost(cost)));
    }
    if expanded {
        if let Some(error) = call.error.as_ref() {
            line.push_str(&format!(
                "\n    {}",
                theme.fg(
                    "error",
                    &error.split('\n').collect::<Vec<_>>().join("\n    ")
                )
            ));
        }
    }
    line
}

/// The nested-call block of a result: the rows, the earlier-calls hint, and the model-call total.
#[must_use]
pub fn format_calls(
    calls: &[CodemodeNestedCall],
    theme: &'static Theme,
    expanded: bool,
) -> Vec<String> {
    if calls.is_empty() {
        return Vec::new();
    }
    let shown: Vec<&CodemodeNestedCall> = if expanded {
        calls.iter().collect()
    } else {
        calls
            .iter()
            .skip(calls.len().saturating_sub(CALL_PREVIEW_COUNT))
            .collect()
    };
    let mut lines: Vec<String> = Vec::new();
    if shown.len() < calls.len() {
        lines.push(format!(
            "{} {}{}",
            theme.fg(
                "muted",
                &format!("... ({} earlier calls,", calls.len() - shown.len())
            ),
            key_hint(theme, "app.tools.expand", "to expand"),
            theme.fg("muted", ")")
        ));
    }
    lines.extend(shown.iter().map(|call| format_call(call, theme, expanded)));
    // Collapsed rows hide earlier calls, so the total covers every call.
    let priced: Vec<f64> = calls.iter().filter_map(|call| call.cost).collect();
    if priced.len() > 1 {
        let total: f64 = priced.iter().sum();
        lines.push(theme.fg("muted", &format!("Model calls: {}", format_cost(total))));
    }
    lines
}

/// The script output a result shows: everything but the sandbox's header, trimmed.
#[must_use]
pub fn script_output(
    result: &AgentToolResult,
    theme: &'static Theme,
    is_error: bool,
    show_images: bool,
    env: RenderEnv,
) -> Option<String> {
    let has_header = result
        .content
        .first()
        .and_then(|block| match block {
            dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.as_str()),
            dpi_ai_core::content::UserContentBlock::Image(_) => None,
        })
        .is_some_and(is_script_header);
    let content = if has_header {
        result.content[1..].to_vec()
    } else {
        result.content.clone()
    };
    let output = get_text_output(&content, show_images, &env.capabilities)
        .trim()
        .to_owned();
    if output.is_empty() {
        return None;
    }
    let color = if is_error { "error" } else { "toolOutput" };
    Some(
        replace_tabs(&output)
            .split('\n')
            .map(|line| theme.fg(color, line))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The `codemode` renderers, `codemodeRenderers`.
#[derive(Debug, Default)]
pub struct CodemodeRenderers {
    /// Advanced by the host between frames; the port has no `setInterval`.
    timer: Mutex<ToolTimerState>,
}

impl CodemodeRenderers {
    /// The renderers for one codemode row.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The call, as lines: the title, and the script previewed or the script whole.
    #[must_use]
    pub fn render_call_at_width(
        &self,
        context: &ToolRenderContext,
        width: usize,
        env: RenderEnv,
    ) -> Vec<String> {
        // `startToolTimer(context)`: the call render is what starts the row's clock, which is why a
        // result rendered without one has no timing line.
        self.timer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .start(context.execution_started, 0);
        let theme = env.theme;
        let title = theme.fg("toolTitle", &theme.bold("codemode"));
        let Some(code) = str(context.arguments.get("code")) else {
            return vec![format!("{title} {}", theme.fg("error", "[invalid arg]"))];
        };
        let mut lines = vec![title];
        if code.is_empty() {
            return lines;
        }
        let script: String = code.replace('\r', "");
        let highlighted = crate::core::tools::renderers::index::highlight_code(
            &replace_tabs(script.trim_end()),
            Some("javascript"),
            theme,
        )
        .join("\n");
        if context.expanded {
            lines.extend(text_lines(&highlighted));
            return lines;
        }
        let preview = VisualLinePreview::new(
            highlighted,
            CODE_PREVIEW_LINES,
            Keep::Start,
            move |hidden| expand_hint(theme, hidden, "lines"),
        );
        lines.extend(preview.render(width));
        lines
    }

    /// The result, as lines: the calls, the output and the timer.
    #[must_use]
    pub fn render_result_at_width(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
        width: usize,
        env: RenderEnv,
    ) -> Vec<String> {
        let theme = env.theme;
        let timer_text = self.timer_text(context, options.is_partial, context.is_error);
        let calls: Vec<CodemodeNestedCall> = details_object(result)
            .and_then(|details| details.get("calls"))
            .and_then(JsonValue::as_array)
            .map(|calls| calls.iter().filter_map(read_call).collect())
            .unwrap_or_default();
        let full_output_path = details_object(result)
            .and_then(|details| details_str(details, "fullOutputPath"))
            .map(str::to_owned);

        let mut lines: Vec<String> = Vec::new();
        let call_lines = format_calls(&calls, theme, options.expanded);
        if !call_lines.is_empty() {
            lines.push(String::new());
            lines.extend(call_lines);
        }
        // A partial result has no output yet: the sandbox reports its output once.
        let output = if options.is_partial {
            None
        } else {
            script_output(result, theme, context.is_error, context.show_images, env)
        };
        if let Some(output) = output {
            lines.push(String::new());
            if options.expanded {
                lines.extend(text_lines(&output));
            } else {
                let preview = VisualLinePreview::new(
                    output,
                    OUTPUT_PREVIEW_LINES,
                    Keep::Start,
                    move |hidden| expand_hint(theme, hidden, "lines"),
                );
                lines.extend(preview.render(width));
                // The collapsed preview hides the truncation notice at the end, so name the file here.
                if let Some(path) = full_output_path {
                    lines.push(theme.fg("muted", &format!("Full output: {path}")));
                }
            }
        }
        if let Some(timer_text) = timer_text {
            lines.push(String::new());
            lines.push(theme.fg("muted", &timer_text));
        }
        lines
    }

    /// Whether the host is expected to tick the row, which the timer state answers.
    #[must_use]
    pub fn is_ticking(&self) -> bool {
        self.timer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .interval_running
    }

    /// The row's timing line, from the state the host advances and the result's own duration.
    fn timer_text(
        &self,
        context: &ToolRenderContext,
        is_partial: bool,
        is_error: bool,
    ) -> Option<String> {
        let mut state = self.timer.lock().unwrap_or_else(|error| error.into_inner());
        let now = context
            .duration_ms
            .map(|duration| state.started_at.unwrap_or(0) + duration as u64)
            .unwrap_or(0);
        tool_timer_text(
            &mut state,
            is_partial,
            is_error,
            context.duration_ms.map(|duration| duration as u64),
            now,
        )
    }
}

/// One nested call, read back from the details a transcript recorded.
fn read_call(value: &JsonValue) -> Option<CodemodeNestedCall> {
    let object = value.as_object()?;
    let status = match object.get("status").and_then(JsonValue::as_str) {
        Some("running") => CodemodeNestedCallStatus::Running,
        Some("ok") => CodemodeNestedCallStatus::Ok,
        Some("error") => CodemodeNestedCallStatus::Error,
        Some("cancelled") => CodemodeNestedCallStatus::Cancelled,
        Some("aborted") => CodemodeNestedCallStatus::Aborted,
        _ => return None,
    };
    Some(CodemodeNestedCall {
        id: object.get("id").and_then(JsonValue::as_str)?.to_owned(),
        name: object.get("name").and_then(JsonValue::as_str)?.to_owned(),
        args: object
            .get("args")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned(),
        status,
        duration_ms: object
            .get("durationMs")
            .and_then(JsonValue::as_number)
            .map(dpi_ai_core::JsNumber::get),
        error: object
            .get("error")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        cost: object
            .get("cost")
            .and_then(JsonValue::as_number)
            .map(dpi_ai_core::JsNumber::get),
    })
}

impl ToolRenderer for CodemodeRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        // A row's renderer is not given a width, so the trait draws the expanded layout; a host that
        // knows its viewport calls `render_call_at_width`.
        let lines = self.render_call_at_width(context, usize::MAX, RenderEnv::detect());
        Box::new(move || lines.clone())
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let expanded = ToolRenderResultOptions {
            expanded: true,
            ..options
        };
        let lines =
            self.render_result_at_width(result, expanded, context, usize::MAX, RenderEnv::detect());
        Box::new(move || lines.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::codemode::tool::{CodemodeNestedCall, CodemodeToolDetails};
    use crate::modes::interactive::theme::theme::default_theme;
    use dpi_ai_core::TextContent;
    use dpi_ai_core::content::UserContentBlock;

    fn call(status: CodemodeNestedCallStatus) -> CodemodeNestedCall {
        CodemodeNestedCall {
            id: "c/1".to_owned(),
            name: "read".to_owned(),
            args: "{\"path\":\"a.ts\"}".to_owned(),
            status,
            duration_ms: Some(4_400.0),
            ..CodemodeNestedCall::default()
        }
    }

    fn result(content: Vec<UserContentBlock>, details: CodemodeToolDetails) -> AgentToolResult {
        AgentToolResult {
            content,
            details: Some(details.to_json()),
            ..AgentToolResult::default()
        }
    }

    #[test]
    fn the_sandbox_header_is_recognised() {
        assert!(is_script_header(
            "Script completed\nWall time 0.4 seconds\nOutput:\n"
        ));
        assert!(is_script_header(
            "Script failed\nWall time 12.5 seconds\nOutput:\n"
        ));
        assert!(!is_script_header("Script completed\nOutput:\n"));
        assert!(!is_script_header(
            "Script completed\nWall time 0.4 seconds\nOutput:\nmore"
        ));
        assert!(!is_script_header("something else"));
    }

    #[test]
    fn a_duration_switches_form_at_a_second() {
        assert_eq!(format_duration(None), "");
        assert_eq!(format_duration(Some(240.4)), "240ms");
        assert_eq!(format_duration(Some(4_200.0)), "4.2s");
    }

    #[test]
    fn a_cost_switches_to_two_significant_digits_below_a_cent() {
        assert_eq!(format_cost(1.234), "$1.23");
        assert_eq!(format_cost(0.01), "$0.01");
        assert_eq!(format_cost(0.0042), "$0.0042");
        assert_eq!(format_cost(0.000123), "$0.00012");
    }

    #[test]
    fn a_call_row_carries_its_status_duration_and_cost() {
        let theme = default_theme();
        let mut entry = call(CodemodeNestedCallStatus::Ok);
        entry.cost = Some(0.02);
        let line = format_call(&entry, theme, false);
        assert!(line.contains('✓'));
        assert!(line.contains("read"));
        assert!(line.contains("4.4s"), "got {line}");
        assert!(line.contains("$0.02"));
    }

    #[test]
    fn a_collapsed_row_cuts_its_arguments() {
        let theme = default_theme();
        let mut entry = call(CodemodeNestedCallStatus::Ok);
        entry.args = "x".repeat(200);
        let collapsed = format_call(&entry, theme, false);
        assert!(collapsed.contains("..."));
        let expanded = format_call(&entry, theme, true);
        assert!(expanded.contains(&"x".repeat(200)));
    }

    #[test]
    fn only_an_expanded_row_shows_the_error_text() {
        let theme = default_theme();
        let mut entry = call(CodemodeNestedCallStatus::Error);
        entry.error = Some("one\ntwo".to_owned());
        assert!(!crate::ansi::strip_ansi(&format_call(&entry, theme, false)).contains("one"));
        let expanded = crate::ansi::strip_ansi(&format_call(&entry, theme, true));
        assert!(expanded.contains("\n    one\n    two"), "got {expanded}");
    }

    #[test]
    fn a_collapsed_result_names_the_earlier_calls_it_hides() {
        let theme = default_theme();
        let calls: Vec<CodemodeNestedCall> = (0..10)
            .map(|_| call(CodemodeNestedCallStatus::Ok))
            .collect();
        let lines = format_calls(&calls, theme, false);
        assert!(lines[0].contains("2 earlier calls"), "got {lines:?}");
        assert_eq!(lines.len(), 1 + CALL_PREVIEW_COUNT);
        let expanded = format_calls(&calls, theme, true);
        assert_eq!(expanded.len(), 10);
    }

    #[test]
    fn the_model_call_total_covers_every_call() {
        let theme = default_theme();
        let mut calls: Vec<CodemodeNestedCall> = (0..10)
            .map(|_| call(CodemodeNestedCallStatus::Ok))
            .collect();
        calls[0].cost = Some(0.02);
        calls[9].cost = Some(0.03);
        let lines = format_calls(&calls, theme, false);
        let last = lines.last().expect("a total");
        assert!(last.contains("Model calls: $0.05"), "got {last}");
    }

    #[test]
    fn one_priced_call_gets_no_total_line() {
        let theme = default_theme();
        let mut calls = vec![call(CodemodeNestedCallStatus::Ok)];
        calls[0].cost = Some(0.02);
        assert_eq!(format_calls(&calls, theme, false).len(), 1);
    }

    #[test]
    fn the_output_block_drops_the_header_and_trims() {
        let theme = default_theme();
        let env = RenderEnv::default();
        let result = result(
            vec![
                UserContentBlock::Text(TextContent::new(
                    "Script completed\nWall time 0.4 seconds\nOutput:\n",
                )),
                UserContentBlock::Text(TextContent::new("the value\n")),
            ],
            CodemodeToolDetails::default(),
        );
        assert_eq!(
            script_output(&result, theme, false, false, env)
                .as_deref()
                .map(crate::ansi::strip_ansi)
                .as_deref(),
            Some("the value")
        );
    }

    #[test]
    fn a_result_with_no_header_keeps_all_its_text() {
        let theme = default_theme();
        let env = RenderEnv::default();
        let result = result(
            vec![UserContentBlock::Text(TextContent::new("plain output"))],
            CodemodeToolDetails::default(),
        );
        assert_eq!(
            script_output(&result, theme, false, false, env)
                .as_deref()
                .map(crate::ansi::strip_ansi)
                .as_deref(),
            Some("plain output")
        );
    }

    #[test]
    fn an_empty_output_is_no_block() {
        let theme = default_theme();
        let env = RenderEnv::default();
        let result = result(
            vec![UserContentBlock::Text(TextContent::new(
                "Script completed\nWall time 0.4 seconds\nOutput:\n",
            ))],
            CodemodeToolDetails::default(),
        );
        assert_eq!(script_output(&result, theme, false, false, env), None);
    }

    #[test]
    fn a_recorded_call_is_read_back_field_by_field() {
        let details = CodemodeToolDetails {
            calls: vec![call(CodemodeNestedCallStatus::Cancelled)],
            full_output_path: None,
        };
        let value = details.to_json();
        let read = read_call(
            &value
                .get("calls")
                .and_then(JsonValue::as_array)
                .expect("calls")[0],
        )
        .expect("a call");
        assert_eq!(read.status, CodemodeNestedCallStatus::Cancelled);
        assert_eq!(read.duration_ms, Some(4_400.0));
    }
}
