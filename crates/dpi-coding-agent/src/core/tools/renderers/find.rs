// Presentation for the find tool.
//
// `core/tools/renderers/find.ts`. The call header is `find <pattern> in <path> (limit N)`; the result is
// the first twenty lines (all of them when expanded) plus a truncation footer. Like grep, the collapsed
// limit is a logical line count: find does not go through the visual-line preview.

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::core::tools::render_utils::{invalid_arg_text, shorten_path, str};
use crate::core::tools::renderers::index::{
    RenderEnv, details_number, details_object, more_lines_hint, text_lines, trimmed_output,
};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::theme::theme::Theme;
use crate::truncate::{DEFAULT_MAX_BYTES, format_size};

/// How many result lines a collapsed view shows.
pub const FIND_PREVIEW_LINES: usize = 20;

/// `formatFindCall`: the header line.
///
/// The pattern is not wrapped in slashes - that is grep's spelling - and the limit is in parentheses.
#[must_use]
pub fn format_find_call(arguments: &JsonValue, theme: &'static Theme) -> String {
    let pattern = str(arguments.get("pattern"));
    let raw_path = str(arguments.get("path"));
    let path = raw_path.map(|raw_path| {
        if raw_path.is_empty() {
            ".".to_owned()
        } else {
            shorten_path(Some(&raw_path))
        }
    });
    let limit = arguments.get("limit").and_then(|value| match value {
        JsonValue::Number(number) => Some(number.get()),
        _ => None,
    });
    let invalid_arg = invalid_arg_text(theme);
    let mut text = format!(
        "{} {}",
        theme.fg("toolTitle", &theme.bold("find")),
        match &pattern {
            Some(pattern) => theme.fg("accent", pattern),
            None => invalid_arg.clone(),
        }
    );
    text.push_str(&theme.fg(
        "toolOutput",
        &format!(" in {}", path.as_deref().unwrap_or(invalid_arg.as_str())),
    ));
    if let Some(limit) = limit {
        text.push_str(&theme.fg(
            "toolOutput",
            &format!(
                " (limit {})",
                crate::core::tools::grep::format_js_number(limit)
            ),
        ));
    }
    text
}

/// `formatFindResult`: the result body.
#[must_use]
pub fn format_find_result(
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
            FIND_PREVIEW_LINES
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
    text.push_str(&format_find_warnings(result, env));
    text
}

/// The `[Truncated: ...]` footer, or empty when nothing was cut.
#[must_use]
pub fn format_find_warnings(result: &AgentToolResult, env: RenderEnv) -> String {
    let theme = env.theme;
    let result_limit = details_number(result, "resultLimitReached");
    let truncation = details_object(result).and_then(|details| details.get("truncation"));
    let truncated = truncation
        .and_then(|value| value.get("truncated"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    if result_limit.is_none() && !truncated {
        return String::new();
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(limit) = result_limit {
        warnings.push(format!(
            "{} results limit",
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
    format!(
        "\n{}",
        theme.fg("warning", &format!("[Truncated: {}]", warnings.join(", ")))
    )
}

/// The find renderer, `findRenderers`.
#[derive(Clone, Copy, Debug, Default)]
pub struct FindRenderers;

impl ToolRenderer for FindRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let text = format_find_call(&context.arguments, RenderEnv::detect().theme);
        Box::new(move || text_lines(&text))
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let text = format_find_result(result, options, RenderEnv::detect(), context.show_images);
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

    fn result(text: &str, details: Option<JsonValue>) -> AgentToolResult {
        AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new(text).into()],
            details,
            ..AgentToolResult::default()
        }
    }

    #[test]
    fn the_call_shows_the_pattern_the_path_and_the_limit() {
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("pattern", "**/*.rs");
        arguments.insert("path", "/home/user/work");
        arguments.insert("limit", JsonValue::from(10i64));
        let rendered = format_find_call(&JsonValue::Object(arguments), default_theme());
        assert!(rendered.contains("**/*.rs"), "got {rendered:?}");
        assert!(rendered.contains(" in "), "got {rendered:?}");
        assert!(rendered.contains("work"), "got {rendered:?}");
        assert!(rendered.contains(" (limit 10)"), "got {rendered:?}");
    }

    #[test]
    fn an_absent_pattern_is_empty_and_a_missing_path_is_the_cwd() {
        // `str(undefined)` is the empty string, so the pattern renders as nothing at all; a missing path
        // renders as `.`, because the tool lists the current directory.
        let rendered = plain(&format_find_call(&JsonValue::Null, default_theme()));
        assert!(!rendered.contains("[invalid arg]"), "got {rendered:?}");
        assert!(rendered.contains(" in ."), "got {rendered:?}");

        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("pattern", JsonValue::from(7i64));
        let rendered = plain(&format_find_call(
            &JsonValue::Object(arguments),
            default_theme(),
        ));
        assert!(rendered.contains("[invalid arg]"), "got {rendered:?}");
    }

    fn plain(text: &str) -> String {
        crate::ansi::strip_ansi(text)
    }

    #[test]
    fn a_collapsed_result_shows_twenty_lines() {
        let body: Vec<String> = (1..=25).map(|index| format!("f{index}.rs")).collect();
        let result = result(&body.join("\n"), None);
        let rendered =
            format_find_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert!(rendered.contains("f20.rs"), "got {rendered:?}");
        assert!(!rendered.contains("f21.rs"), "got {rendered:?}");
        assert!(rendered.contains("... (5 more lines,"), "got {rendered:?}");
    }

    #[test]
    fn the_footer_names_the_result_limit_and_the_byte_limit() {
        let mut truncation = dpi_ai_core::JsonObject::new();
        truncation.insert("truncated", true);
        truncation.insert("maxBytes", JsonValue::from(51_200i64));
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("resultLimitReached", JsonValue::from(1000i64));
        details.insert("truncation", JsonValue::Object(truncation));
        let result = result("a.ts", Some(JsonValue::Object(details)));
        let rendered =
            format_find_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert!(
            rendered.contains("[Truncated: 1000 results limit, 50.0KB limit]"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn no_details_means_no_footer() {
        let result = result("a.ts", None);
        assert_eq!(format_find_warnings(&result, env()), "");
    }

    #[test]
    fn an_empty_output_has_no_body() {
        let result = result("", None);
        assert_eq!(
            format_find_result(&result, ToolRenderResultOptions::default(), env(), false),
            ""
        );
    }
}
