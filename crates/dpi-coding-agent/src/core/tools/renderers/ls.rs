// Presentation for the ls tool.
//
// `core/tools/renderers/ls.ts`. The only renderer whose call shows its path through
// `renderToolPath` with an empty fallback of `.`: listing nothing means the current directory, so the
// header reads `ls .` rather than `ls ...`.

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::core::tools::render_utils::{render_tool_path, str};
use crate::core::tools::renderers::index::{
    RenderEnv, details_number, details_object, more_lines_hint, text_lines, trimmed_output,
};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::theme::theme::Theme;
use crate::truncate::{DEFAULT_MAX_BYTES, format_size};

/// How many result lines a collapsed view shows.
pub const LS_PREVIEW_LINES: usize = 20;

/// `formatLsCall`: the header line.
#[must_use]
pub fn format_ls_call(
    arguments: &JsonValue,
    theme: &'static Theme,
    cwd: &str,
    capabilities: &dpi_tui::terminal_image::TerminalCapabilities,
) -> String {
    let limit = arguments.get("limit").and_then(|value| match value {
        JsonValue::Number(number) => Some(number.get()),
        _ => None,
    });
    let path_display = render_tool_path(
        str(arguments.get("path")).as_deref(),
        theme,
        cwd,
        capabilities,
        Some("."),
    );
    let mut text = format!(
        "{} {path_display}",
        theme.fg("toolTitle", &theme.bold("ls"))
    );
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

/// `formatLsResult`: the result body.
#[must_use]
pub fn format_ls_result(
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
            LS_PREVIEW_LINES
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
    text.push_str(&format_ls_warnings(result, env));
    text
}

/// The `[Truncated: ...]` footer, or empty when nothing was cut.
#[must_use]
pub fn format_ls_warnings(result: &AgentToolResult, env: RenderEnv) -> String {
    let theme = env.theme;
    let entry_limit = details_number(result, "entryLimitReached");
    let truncation = details_object(result).and_then(|details| details.get("truncation"));
    let truncated = truncation
        .and_then(|value| value.get("truncated"))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false);
    if entry_limit.is_none() && !truncated {
        return String::new();
    }
    let mut warnings: Vec<String> = Vec::new();
    if let Some(limit) = entry_limit {
        warnings.push(format!(
            "{} entries limit",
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

/// The ls renderer, `lsRenderers`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LsRenderers;

impl ToolRenderer for LsRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        let text = format_ls_call(
            &context.arguments,
            env.theme,
            &context.cwd,
            &env.capabilities,
        );
        Box::new(move || text_lines(&text))
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let text = format_ls_result(result, options, RenderEnv::detect(), context.show_images);
        Box::new(move || text_lines(&text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;
    use dpi_tui::terminal_image::TerminalCapabilities;

    fn capabilities() -> TerminalCapabilities {
        TerminalCapabilities {
            images: None,
            true_color: false,
            hyperlinks: false,
        }
    }

    fn env() -> RenderEnv {
        RenderEnv {
            theme: default_theme(),
            capabilities: capabilities(),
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
    fn an_absent_path_renders_as_a_dot() {
        let rendered = plain(&format_ls_call(
            &JsonValue::Null,
            default_theme(),
            "/work",
            &capabilities(),
        ));
        assert!(rendered.contains("ls ."), "got {rendered:?}");
        assert!(!rendered.contains("[invalid arg]"), "got {rendered:?}");
    }

    fn plain(text: &str) -> String {
        crate::ansi::strip_ansi(text)
    }

    #[test]
    fn a_wrong_typed_path_is_flagged() {
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("path", JsonValue::from(7i64));
        let rendered = plain(&format_ls_call(
            &JsonValue::Object(arguments),
            default_theme(),
            "/work",
            &capabilities(),
        ));
        assert!(rendered.contains("[invalid arg]"), "got {rendered:?}");
    }

    #[test]
    fn the_limit_is_shown_in_parentheses() {
        let mut arguments = dpi_ai_core::JsonObject::new();
        arguments.insert("limit", JsonValue::from(20i64));
        let rendered = plain(&format_ls_call(
            &JsonValue::Object(arguments),
            default_theme(),
            "/work",
            &capabilities(),
        ));
        assert!(rendered.contains(" (limit 20)"), "got {rendered:?}");
    }

    #[test]
    fn a_collapsed_result_shows_twenty_entries() {
        let body: Vec<String> = (1..=25).map(|index| format!("e{index}")).collect();
        let result = result(&body.join("\n"), None);
        let rendered = format_ls_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert!(rendered.contains("e20"), "got {rendered:?}");
        assert!(!rendered.contains("e21"), "got {rendered:?}");
        assert!(rendered.contains("... (5 more lines,"), "got {rendered:?}");
    }

    #[test]
    fn the_footer_names_the_entry_limit() {
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("entryLimitReached", JsonValue::from(500i64));
        let result = result("a.txt", Some(JsonValue::Object(details)));
        let rendered = format_ls_result(&result, ToolRenderResultOptions::default(), env(), false);
        assert!(
            rendered.contains("[Truncated: 500 entries limit]"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn no_details_means_no_footer() {
        assert_eq!(format_ls_warnings(&result("a", None), env()), "");
    }
}
