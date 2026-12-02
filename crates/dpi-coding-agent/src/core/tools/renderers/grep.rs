// Presentation for the grep tool.
//
// `core/tools/renderers/grep.ts`. Two functions: the call header (`grep /pattern/ in path (glob) limit
// N`) and the result view (the first fifteen lines, or all of them when expanded, plus a truncation
// footer). Both are built as one styled string, which is what the original hands to a `Text`.
//
// The collapsed view's line count is a *logical* line count, not a visual one: unlike the shell
// renderer, grep does not go through `VisualLinePreview`. That is the original's choice and it is kept.

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::core::tools::render_utils::{invalid_arg_text, shorten_path, str};
use crate::core::tools::renderers::index::{
    RenderEnv, details_bool, details_number, details_object, more_lines_hint, text_lines,
    trimmed_output,
};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::theme::theme::Theme;
use crate::truncate::{DEFAULT_MAX_BYTES, format_size};

/// How many result lines a collapsed view shows.
pub const GREP_PREVIEW_LINES: usize = 15;

/// `formatGrepCall`: the header line.
#[must_use]
pub fn format_grep_call(arguments: &JsonValue, theme: &'static Theme) -> String {
    let pattern = str(arguments.get("pattern"));
    let raw_path = str(arguments.get("path"));
    let path = raw_path.map(|raw_path| {
        if raw_path.is_empty() {
            ".".to_owned()
        } else {
            shorten_path(Some(&raw_path))
        }
    });
    let glob = str(arguments.get("glob")).filter(|glob| !glob.is_empty());
    let limit = arguments.get("limit").and_then(|value| match value {
        JsonValue::Number(number) => Some(number.get()),
        _ => None,
    });
    let invalid_arg = invalid_arg_text(theme);
    let mut text = format!(
        "{} {}",
        theme.fg("toolTitle", &theme.bold("grep")),
        match &pattern {
            // The empty pattern keeps its slashes; only a wrong-typed one is flagged.
            Some(pattern) => theme.fg("accent", &format!("/{pattern}/")),
            None => invalid_arg.clone(),
        }
    );
    text.push_str(&theme.fg(
        "toolOutput",
        &format!(" in {}", path.as_deref().unwrap_or(invalid_arg.as_str())),
    ));
    if let Some(glob) = glob {
        text.push_str(&theme.fg("toolOutput", &format!(" ({glob})")));
    }
    if let Some(limit) = limit {
        text.push_str(&theme.fg(
            "toolOutput",
            &format!(
                " limit {}",
                crate::core::tools::grep::format_js_number(limit)
            ),
        ));
    }
    text
}

/// `formatGrepResult`: the result body.
#[must_use]
pub fn format_grep_result(
    result: &AgentToolResult,
    options: ToolRenderResultOptions,
    env: RenderEnv,
    show_images: bool,
) -> String {
    let output = trimmed_output(result, show_images, env);
    let theme = env.theme;
    let mut text = String::new();
    if !output.is_empty() {
        let lines: Vec<&str> = output.split('\n').collect();
        let max_lines = if options.expanded {
            lines.len()
        } else {
            GREP_PREVIEW_LINES
        };
        let display = &lines[..max_lines.min(lines.len())];
        let remaining = lines.len().saturating_sub(max_lines);
        text.push('\n');
        text.push_str(
            &display
                .iter()
                .map(|line| theme.fg("toolOutput", line))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        if remaining > 0 {
            text.push_str(&more_lines_hint(remaining, theme));
        }
    }
    text.push_str(&format_grep_warnings(result, env));
    text
}

/// The `[Truncated: ...]` footer, or empty when nothing was cut.
#[must_use]
pub fn format_grep_warnings(result: &AgentToolResult, env: RenderEnv) -> String {
    let theme = env.theme;
    let match_limit = details_number(result, "matchLimitReached");
    let truncation = details_object(result).and_then(|details| details.get("truncation"));
    let truncated = truncation
        .and_then(|value| value.get("truncated"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    let lines_truncated = details_bool(result, "linesTruncated");
    if match_limit.is_none() && !truncated && !lines_truncated {
        return String::new();
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(limit) = match_limit {
        warnings.push(format!(
            "{} matches limit",
            crate::core::tools::grep::format_js_number(limit)
        ));
    }
    if truncated {
        let max_bytes = truncation
            .and_then(|value| value.get("maxBytes"))
            .and_then(|value| match value {
                JsonValue::Number(number) => Some(number.get()),
                _ => None,
            })
            .map_or(DEFAULT_MAX_BYTES, |value| value as usize);
        warnings.push(format!("{} limit", format_size(max_bytes)));
    }
    if lines_truncated {
        warnings.push("some lines truncated".to_owned());
    }
    format!(
        "\n{}",
        theme.fg("warning", &format!("[Truncated: {}]", warnings.join(", ")))
    )
}

/// The grep renderer, which the tool definition carries.
#[derive(Clone, Copy, Debug, Default)]
pub struct GrepRenderers;

impl ToolRenderer for GrepRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let text = format_grep_call(&context.arguments, RenderEnv::detect().theme);
        Box::new(move || text_lines(&text))
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let text = format_grep_result(result, options, RenderEnv::detect(), context.show_images);
        Box::new(move || text_lines(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;
    use dpi_tui::terminal_image::TerminalCapabilities;

    fn number(value: i64) -> JsonValue {
        JsonValue::Number(dpi_ai_core::JsNumber::from(value))
    }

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

    fn result(text: &str, details: Option<JsonValue>) -> AgentToolResult {
        AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new(text).into()],
            details,
            ..AgentToolResult::default()
        }
    }

    #[test]
    fn the_call_names_the_pattern_the_path_the_glob_and_the_limit() {
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("pattern", "fn main");
        arguments.insert("path", "/home/user/src");
        arguments.insert("glob", "*.rs");
        arguments.insert("limit", number(5));
        let rendered = format_grep_call(&JsonValue::Object(arguments), default_theme());
        // The path is shortened against HOME, so only the tail is asserted.
        assert!(rendered.contains("/fn main/"), "got {rendered:?}");
        assert!(rendered.contains(" in "), "got {rendered:?}");
        assert!(rendered.contains("src"), "got {rendered:?}");
        assert!(rendered.contains(" (*.rs)"), "got {rendered:?}");
        assert!(rendered.contains(" limit 5"), "got {rendered:?}");
    }

    #[test]
    fn an_absent_pattern_keeps_its_slashes_and_a_wrong_typed_one_is_flagged() {
        // `str(undefined)` is the empty string, not `null`, so an absent pattern takes the accent branch
        // and reads as `//`. Only a value of the wrong type is flagged.
        let rendered = plain(&format_grep_call(&JsonValue::Null, default_theme()));
        assert!(rendered.contains("//"), "got {rendered:?}");
        assert!(!rendered.contains("[invalid arg]"), "got {rendered:?}");

        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("pattern", JsonValue::from(7i64));
        let rendered = plain(&format_grep_call(
            &JsonValue::Object(arguments),
            default_theme(),
        ));
        assert!(rendered.contains("[invalid arg]"), "got {rendered:?}");
    }

    fn plain(text: &str) -> String {
        crate::ansi::strip_ansi(text)
    }

    #[test]
    fn an_absent_path_renders_as_the_current_directory() {
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("pattern", "x");
        let rendered = format_grep_call(&JsonValue::Object(arguments), default_theme());
        assert!(rendered.contains(" in ."), "got {rendered:?}");
    }

    #[test]
    fn a_collapsed_result_shows_fifteen_lines_and_counts_the_rest() {
        let output: Vec<String> = (1..=20).map(|index| format!("line {index}")).collect();
        let result = result(&output.join("\n"), None);
        let rendered =
            format_grep_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert!(rendered.starts_with('\n'));
        assert!(rendered.contains("line 15"), "got {rendered:?}");
        assert!(!rendered.contains("line 16"), "got {rendered:?}");
        assert!(rendered.contains("... (5 more lines,"), "got {rendered:?}");
        assert!(rendered.contains("to expand"), "got {rendered:?}");
    }

    #[test]
    fn an_expanded_result_shows_every_line() {
        let output: Vec<String> = (1..=20).map(|index| format!("line {index}")).collect();
        let result = result(&output.join("\n"), None);
        let rendered = format_grep_result(
            &result,
            ToolRenderResultOptions {
                expanded: true,
                is_partial: false,
            },
            env(),
            false,
        );
        assert!(rendered.contains("line 20"));
        assert!(!rendered.contains("more lines"));
    }

    #[test]
    fn the_footer_lists_every_truncation_it_was_told_about() {
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("matchLimitReached", number(100));
        details.insert("linesTruncated", true);
        let mut truncation = dpi_ai_core::JsonObject::new();
        truncation.insert("truncated", true);
        truncation.insert("maxBytes", number(51_200));
        details.insert("truncation", JsonValue::Object(truncation));
        let result = result("a match", Some(JsonValue::Object(details)));
        let rendered =
            format_grep_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert!(
            rendered.contains("[Truncated: 100 matches limit, 50.0KB limit, some lines truncated]"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn without_details_there_is_no_footer() {
        let result = result("a match", None);
        let rendered =
            format_grep_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert!(!rendered.contains("[Truncated"), "got {rendered:?}");
    }

    #[test]
    fn an_empty_output_has_no_body_at_all() {
        let result = result("", None);
        let rendered =
            format_grep_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert_eq!(rendered, "");
    }
}
