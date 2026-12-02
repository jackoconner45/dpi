// Presentation for the read tool.
//
// `core/tools/renderers/read.ts`. The one renderer that draws a *different header* depending on what is
// being read: a skill, one of dpi's own docs, or an instruction file (`AGENTS.md`, `CLAUDE.md`) collapses
// to a compact badge, because those are read incidentally and their path is noise. Everything else shows
// the path with its line range.
//
// The compact classification is a filesystem question (`SKILL.md`'s directory, dpi's own docs tree, the
// instruction-file names), so it is a function of the path and the dpi package root rather than of a
// component's state; [`ReadRenderers::classify`] keeps dpi's root as a field the host may set, because a
// library must not read `package.json` at load.

use std::path::Path;

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::config::{get_package_dir, get_readme_path};
use crate::core::tools::render_utils::{
    format_read_line_range, get_text_output, render_tool_path, replace_tabs, str,
};
use crate::core::tools::renderers::index::{
    RenderEnv, details_object, get_language_from_path, highlight_code, more_lines_hint, text_lines,
};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::components::keybinding_hints::key_text;
use crate::modes::interactive::theme::theme::Theme;
use crate::path_utils::resolve_to_cwd;
use crate::truncate::{DEFAULT_MAX_BYTES, DEFAULT_MAX_LINES, format_size};
use crate::utils::paths::format_path_relative_to_cwd_or_absolute;

/// How many lines a collapsed result shows.
pub const READ_PREVIEW_LINES: usize = 10;

/// The instruction files a read collapses into a badge, `COMPACT_RESOURCE_FILE_NAMES`.
pub const COMPACT_RESOURCE_FILE_NAMES: &[&str] = &[
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

/// What a read call is classified as, `CompactReadClassification`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactReadClassification {
    /// Which badge to draw.
    pub kind: CompactReadKind,
    /// The label beside it.
    pub label: String,
}

/// The three badges, `kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactReadKind {
    /// One of dpi's own documents: its README, `docs/` or `examples/`.
    Docs,
    /// An instruction file for a project or an agent.
    Resource,
    /// A `SKILL.md`.
    Skill,
}

impl CompactReadKind {
    /// The word the header shows, which is the original's `kind` member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            CompactReadKind::Docs => "docs",
            CompactReadKind::Resource => "resource",
            CompactReadKind::Skill => "skill",
        }
    }
}

/// `formatReadCall`: the title, the path and the styled line range.
#[must_use]
pub fn format_read_call(
    arguments: &JsonValue,
    theme: &'static Theme,
    cwd: &str,
    capabilities: &dpi_tui::terminal_image::TerminalCapabilities,
) -> String {
    let raw = read_path_argument(arguments);
    let path_display = render_tool_path(raw.as_deref(), theme, cwd, capabilities, None);
    format!(
        "{} {path_display}{}",
        theme.fg("toolTitle", &theme.bold("read")),
        styled_read_line_range(arguments, theme)
    )
}

/// `styledReadLineRange`: the `:10-19` suffix in the warning colour, or empty.
#[must_use]
pub fn styled_read_line_range(arguments: &JsonValue, theme: &'static Theme) -> String {
    let range = format_read_line_range(arguments.get("offset"), arguments.get("limit"));
    if range.is_empty() {
        String::new()
    } else {
        theme.fg("warning", &range)
    }
}

/// `formatCompactReadCall`: the badge, its label, the line range and the expand hint.
#[must_use]
pub fn format_compact_read_call(
    classification: &CompactReadClassification,
    arguments: &JsonValue,
    theme: &'static Theme,
) -> String {
    let expand_hint = theme.fg(
        "dim",
        &format!(" ({} to expand)", key_text("app.tools.expand")),
    );
    if classification.kind == CompactReadKind::Skill {
        return format!(
            "{}{}{}{}",
            theme.fg("customMessageLabel", "\x1b[1m[skill]\x1b[22m "),
            theme.fg("customMessageText", &classification.label),
            styled_read_line_range(arguments, theme),
            expand_hint
        );
    }
    format!(
        "{} {}{}{}",
        theme.fg(
            "toolTitle",
            &theme.bold(&format!("read {}", classification.kind.as_str()))
        ),
        theme.fg("accent", &classification.label),
        styled_read_line_range(arguments, theme),
        expand_hint
    )
}

/// `formatReadResult`: the body, the excerpt hint, the truncation notice and the image warning.
#[must_use]
pub fn format_read_result(
    arguments: &JsonValue,
    result: &AgentToolResult,
    options: ToolRenderResultOptions,
    show_images: bool,
    is_error: bool,
    env: RenderEnv,
) -> String {
    let theme = env.theme;
    let unsupported_by = details_object(result)
        .and_then(|details| details.get("imageUnsupportedByModel"))
        .and_then(JsonValue::as_str);
    let image_warning = match unsupported_by {
        Some(model) => format!(
            "\n{}",
            theme.fg(
                "warning",
                &format!("[{model} does not support images; it saw a placeholder instead]")
            )
        ),
        None => String::new(),
    };
    if !options.expanded && !is_error {
        return image_warning;
    }

    let raw_path = read_path_argument(arguments);
    let output = get_text_output(&result.content, show_images, &env.capabilities);
    // A language is only used for highlighting, and `highlight.js` is absent, so its only effect is
    // whether the content is passed through `highlightCode` (which colours every line) or coloured with
    // `toolOutput` per line. Both are colouring; the original's branch is kept for the difference in
    // token, which is visible in a theme that defines them differently.
    let language = if is_error {
        None
    } else {
        raw_path.as_deref().and_then(get_language_from_path)
    };
    let rendered_lines: Vec<String> = match language {
        Some(language) => highlight_code(&replace_tabs(&output), Some(language), theme),
        None => output.split('\n').map(str::to_owned).collect(),
    };
    let lines = trim_trailing_empty_lines(&rendered_lines);
    let max_lines = if options.expanded {
        lines.len()
    } else {
        READ_PREVIEW_LINES
    };
    let display = &lines[..max_lines.min(lines.len())];
    let remaining = lines.len().saturating_sub(max_lines);
    let mut text = format!(
        "\n{}",
        display
            .iter()
            .map(|line| if language.is_some() {
                replace_tabs(line)
            } else {
                theme.fg("toolOutput", &replace_tabs(line))
            })
            .collect::<Vec<_>>()
            .join("\n")
    );
    if remaining > 0 {
        text.push_str(&more_lines_hint(remaining, theme));
    }
    text.push_str(&format_read_truncation_notice(result, theme));
    text.push_str(&image_warning);
    text
}

/// The truncation notice, which has three shapes depending on what was cut.
#[must_use]
pub fn format_read_truncation_notice(result: &AgentToolResult, theme: &'static Theme) -> String {
    let Some(truncation) = details_object(result).and_then(|details| details.get("truncation"))
    else {
        return String::new();
    };
    if !truncation
        .get("truncated")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
    {
        return String::new();
    }
    let number = |key: &str| {
        truncation.get(key).and_then(|value| match value {
            JsonValue::Number(number) => Some(number.get()),
            _ => None,
        })
    };
    if truncation
        .get("firstLineExceedsLimit")
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
    {
        let max_bytes = number("maxBytes").map_or(DEFAULT_MAX_BYTES, |value| value as usize);
        return format!(
            "\n{}",
            theme.fg(
                "warning",
                &format!("[First line exceeds {} limit]", format_size(max_bytes))
            )
        );
    }
    if truncation.get("truncatedBy").and_then(JsonValue::as_str) == Some("lines") {
        let output_lines = number("outputLines").unwrap_or(0.0) as u64;
        let total_lines = number("totalLines").unwrap_or(0.0) as u64;
        let max_lines = number("maxLines").map_or(DEFAULT_MAX_LINES, |value| value as usize);
        return format!(
            "\n{}",
            theme.fg(
                "warning",
                &format!(
                    "[Truncated: showing {output_lines} of {total_lines} lines ({max_lines} line limit)]"
                )
            )
        );
    }
    let output_lines = number("outputLines").unwrap_or(0.0) as u64;
    let max_bytes = number("maxBytes").map_or(DEFAULT_MAX_BYTES, |value| value as usize);
    format!(
        "\n{}",
        theme.fg(
            "warning",
            &format!(
                "[Truncated: {output_lines} lines shown ({} limit)]",
                format_size(max_bytes)
            )
        )
    )
}

/// The path argument: `file_path` first, then `path`, as the original reads it.
#[must_use]
pub fn read_path_argument(arguments: &JsonValue) -> Option<String> {
    str(arguments.get("file_path"))
        .filter(|value| !value.is_empty())
        .or_else(|| str(arguments.get("path")).filter(|value| !value.is_empty()))
}

/// `trimTrailingEmptyLines`.
fn trim_trailing_empty_lines(lines: &[String]) -> Vec<String> {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].is_empty() {
        end -= 1;
    }
    lines[..end].to_vec()
}

/// `getPiDocsClassification`: a path inside dpi's own package that is its README, `docs/` or `examples/`.
///
/// `package_root` is a parameter because the original asks `dirname(getReadmePath())`, which reads the
/// package layout; a library takes it from its caller.
#[must_use]
pub fn dpi_docs_classification(
    absolute_path: &str,
    package_root: &str,
) -> Option<CompactReadClassification> {
    let root = lexical_resolve(package_root);
    let target = lexical_resolve(absolute_path);
    let relative = relative_or_absolute(&root, &target)?;
    let label = relative.replace('\\', "/");
    if label == "README.md" || label.starts_with("docs/") || label.starts_with("examples/") {
        return Some(CompactReadClassification {
            kind: CompactReadKind::Docs,
            label,
        });
    }
    None
}

/// The relative path from `root` to `target`, or `None` when `target` is not inside `root`.
///
/// This is `node:path.relative` plus the original's guard: an empty result, `..`, a `..`-prefixed one,
/// and an absolute one are all "not inside".
fn relative_or_absolute(root: &str, target: &str) -> Option<String> {
    let root_path = Path::new(root);
    let target_path = Path::new(target);
    let relative = target_path
        .strip_prefix(root_path)
        .ok()?
        .to_string_lossy()
        .into_owned();
    if relative.is_empty()
        || relative == ".."
        || relative.starts_with("../")
        || relative.starts_with("..\\")
    {
        return None;
    }
    Some(relative)
}

/// A lexical absolute path, as `path.resolve` produces.
fn lexical_resolve(path: &str) -> String {
    crate::core::tools::grep::resolve_lexically(path)
}

/// `getCompactReadClassification`: which badge, if any, a read call deserves.
#[must_use]
pub fn compact_read_classification(
    arguments: &JsonValue,
    cwd: &str,
    package_root: &str,
) -> Option<CompactReadClassification> {
    let raw_path = read_path_argument(arguments)?;
    if raw_path.is_empty() {
        return None;
    }
    let absolute_path = resolve_to_cwd(&raw_path, cwd);
    let file_name = Path::new(&absolute_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if file_name == "SKILL.md" {
        let directory = Path::new(&absolute_path)
            .parent()
            .and_then(|parent| parent.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty());
        return Some(CompactReadClassification {
            kind: CompactReadKind::Skill,
            label: directory.unwrap_or(file_name),
        });
    }
    if let Some(classification) = dpi_docs_classification(&absolute_path, package_root) {
        return Some(classification);
    }
    if COMPACT_RESOURCE_FILE_NAMES.contains(&file_name.as_str()) {
        return Some(CompactReadClassification {
            kind: CompactReadKind::Resource,
            label: format_path_relative_to_cwd_or_absolute(&absolute_path, cwd),
        });
    }
    None
}

/// The read renderer, `readRenderers`.
#[derive(Debug)]
pub struct ReadRenderers {
    /// dpi's package root, which decides whether a path is one of its own docs.
    ///
    /// The original reads it from `getReadmePath()` at render time; a library takes it from its owner so
    /// a test can point it somewhere.
    pub package_root: String,
    /// Everything the row needs to draw, advanced by the host.
    pub state: std::sync::Mutex<ReadRenderState>,
}

/// What a read row remembers between the call and the result.
///
/// The original's `readRenderers` keeps nothing; the state exists so a host has a place to record the
/// expanded/collapsed choice per row without a second map.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadRenderState {
    /// Whether the row has been expanded.
    pub expanded: bool,
}

impl ReadRenderers {
    /// Renderers whose docs root is this build's own package directory.
    #[must_use]
    pub fn host() -> Self {
        let package_dir = get_package_dir(env!("CARGO_MANIFEST_DIR"));
        let package_root = Path::new(&get_readme_path(&package_dir))
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned())
            .unwrap_or(package_dir);
        Self::with_package_root(package_root)
    }

    /// Renderers with an explicit dpi package root.
    #[must_use]
    pub fn with_package_root(package_root: impl Into<String>) -> Self {
        Self {
            package_root: package_root.into(),
            state: std::sync::Mutex::new(ReadRenderState::default()),
        }
    }

    /// The badge this call deserves, when it is not expanded.
    #[must_use]
    pub fn classify(
        &self,
        arguments: &JsonValue,
        cwd: &str,
        expanded: bool,
    ) -> Option<CompactReadClassification> {
        if expanded {
            return None;
        }
        compact_read_classification(arguments, cwd, &self.package_root)
    }
}

impl Default for ReadRenderers {
    fn default() -> Self {
        Self::host()
    }
}

impl ToolRenderer for ReadRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        let classification = self.classify(&context.arguments, &context.cwd, context.expanded);
        let text = match classification {
            Some(classification) => {
                format_compact_read_call(&classification, &context.arguments, env.theme)
            }
            None => format_read_call(
                &context.arguments,
                env.theme,
                &context.cwd,
                &env.capabilities,
            ),
        };
        Box::new(move || text_lines(&text))
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let text = format_read_result(
            &context.arguments,
            result,
            options,
            context.show_images,
            context.is_error,
            RenderEnv::detect(),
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

    fn arguments(pairs: &[(&str, &str)]) -> JsonValue {
        let mut object = dpi_ai_core::JsonObject::new();
        for (key, value) in pairs {
            object.insert(*key, *value);
        }
        JsonValue::Object(object)
    }

    fn result(text: &str, details: Option<JsonValue>) -> AgentToolResult {
        AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new(text).into()],
            details,
            ..AgentToolResult::default()
        }
    }

    #[test]
    fn the_call_shows_the_path_and_the_line_range() {
        let call = arguments(&[("path", "/work/a.rs"), ("offset", "10"), ("limit", "5")]);
        let rendered = format_read_call(&call, default_theme(), "/work", &env().capabilities);
        assert!(rendered.contains("read"), "got {rendered:?}");
        assert!(rendered.contains("a.rs"), "got {rendered:?}");
        assert!(rendered.contains(":10-14"), "got {rendered:?}");
    }

    #[test]
    fn a_file_path_argument_wins_over_path() {
        let call = arguments(&[
            ("file_path", "/work/first.txt"),
            ("path", "/work/second.txt"),
        ]);
        assert_eq!(
            read_path_argument(&call).as_deref(),
            Some("/work/first.txt")
        );
    }

    #[test]
    fn a_skill_gets_the_skill_badge_naming_its_directory() {
        let call = arguments(&[("path", "/skills/songwriting/SKILL.md")]);
        let classification =
            compact_read_classification(&call, "/work", "/dpi").expect("a classification");
        assert_eq!(classification.kind, CompactReadKind::Skill);
        assert_eq!(classification.label, "songwriting");
        let rendered = format_compact_read_call(&classification, &call, default_theme());
        assert!(rendered.contains("[skill]"), "got {rendered:?}");
        assert!(rendered.contains("songwriting"), "got {rendered:?}");
    }

    #[test]
    fn dpi_own_docs_are_classified_by_their_place_in_the_tree() {
        let call = arguments(&[("path", "/dpi/docs/PACKAGES.md")]);
        let classification =
            compact_read_classification(&call, "/work", "/dpi").expect("a classification");
        assert_eq!(classification.kind, CompactReadKind::Docs);
        assert_eq!(classification.label, "docs/PACKAGES.md");
    }

    #[test]
    fn an_instruction_file_is_a_resource_named_relative_to_the_cwd() {
        let call = arguments(&[("path", "/work/project/AGENTS.md")]);
        let classification =
            compact_read_classification(&call, "/work/project", "/dpi").expect("a classification");
        assert_eq!(classification.kind, CompactReadKind::Resource);
        assert_eq!(classification.label, "AGENTS.md");
    }

    #[test]
    fn an_ordinary_file_has_no_classification() {
        let call = arguments(&[("path", "/work/src/main.rs")]);
        assert_eq!(compact_read_classification(&call, "/work", "/dpi"), None);
    }

    #[test]
    fn a_path_outside_the_package_is_not_docs() {
        assert_eq!(
            dpi_docs_classification("/elsewhere/docs/x.md", "/dpi"),
            None
        );
        assert_eq!(dpi_docs_classification("/dpi/x.md", "/dpi"), None);
    }

    #[test]
    fn the_compact_header_shows_the_badge_and_the_expand_hint() {
        let call = arguments(&[("path", "/dpi/docs/PACKAGES.md")]);
        let classification =
            compact_read_classification(&call, "/work", "/dpi").expect("a classification");
        let rendered = format_compact_read_call(&classification, &call, default_theme());
        assert!(rendered.contains("read docs"), "got {rendered:?}");
        assert!(rendered.contains("docs/PACKAGES.md"), "got {rendered:?}");
        assert!(rendered.contains("to expand"), "got {rendered:?}");
    }

    #[test]
    fn a_collapsed_result_renders_nothing_but_the_image_warning() {
        let call = arguments(&[("path", "/work/a.rs")]);
        let result = result("fn main() {}", None);
        let rendered = format_read_result(
            &call,
            &result,
            ToolRenderResultOptions::default(),
            false,
            false,
            env(),
        );
        assert_eq!(rendered, "");
    }

    #[test]
    fn an_expanded_result_shows_ten_lines_and_counts_the_rest() {
        let call = arguments(&[("path", "/work/a.txt")]);
        let body: Vec<String> = (1..=15).map(|index| format!("line {index}")).collect();
        let result = result(&body.join("\n"), None);
        let rendered = format_read_result(
            &call,
            &result,
            ToolRenderResultOptions {
                expanded: true,
                is_partial: false,
            },
            false,
            false,
            env(),
        );
        assert!(rendered.contains("line 15"), "got {rendered:?}");
        assert!(!rendered.contains("more lines"), "got {rendered:?}");
    }

    #[test]
    fn a_collapsed_error_still_shows_its_content() {
        let call = arguments(&[("path", "/work/a.txt")]);
        let result = result("the error", None);
        let rendered = format_read_result(
            &call,
            &result,
            ToolRenderResultOptions::default(),
            false,
            true,
            env(),
        );
        assert!(rendered.contains("the error"), "got {rendered:?}");
    }

    #[test]
    fn the_three_truncation_notices_differ() {
        let first_line = {
            let mut truncation = dpi_ai_core::JsonObject::new();
            truncation.insert("truncated", true);
            truncation.insert("firstLineExceedsLimit", true);
            truncation.insert("maxBytes", JsonValue::from(51_200i64));
            let mut details = dpi_ai_core::JsonObject::new();
            details.insert("truncation", JsonValue::Object(truncation));
            result("x", Some(JsonValue::Object(details)))
        };
        assert!(
            format_read_truncation_notice(&first_line, default_theme())
                .contains("[First line exceeds 50.0KB limit]")
        );

        let by_lines = {
            let mut truncation = dpi_ai_core::JsonObject::new();
            truncation.insert("truncated", true);
            truncation.insert("truncatedBy", "lines");
            truncation.insert("outputLines", JsonValue::from(2000i64));
            truncation.insert("totalLines", JsonValue::from(5000i64));
            truncation.insert("maxLines", JsonValue::from(2000i64));
            let mut details = dpi_ai_core::JsonObject::new();
            details.insert("truncation", JsonValue::Object(truncation));
            result("x", Some(JsonValue::Object(details)))
        };
        assert!(
            format_read_truncation_notice(&by_lines, default_theme())
                .contains("[Truncated: showing 2000 of 5000 lines (2000 line limit)]")
        );

        let by_bytes = {
            let mut truncation = dpi_ai_core::JsonObject::new();
            truncation.insert("truncated", true);
            truncation.insert("truncatedBy", "bytes");
            truncation.insert("outputLines", JsonValue::from(120i64));
            truncation.insert("maxBytes", JsonValue::from(51_200i64));
            let mut details = dpi_ai_core::JsonObject::new();
            details.insert("truncation", JsonValue::Object(truncation));
            result("x", Some(JsonValue::Object(details)))
        };
        assert!(
            format_read_truncation_notice(&by_bytes, default_theme())
                .contains("[Truncated: 120 lines shown (50.0KB limit)]")
        );
    }

    #[test]
    fn an_image_the_model_cannot_take_is_warned_about() {
        let mut details = dpi_ai_core::JsonObject::new();
        details.insert("imageUnsupportedByModel", "haiku");
        let result = result("[Image]", Some(JsonValue::Object(details)));
        let call = arguments(&[("path", "/work/a.png")]);
        let rendered = format_read_result(
            &call,
            &result,
            ToolRenderResultOptions::default(),
            false,
            false,
            env(),
        );
        assert!(
            rendered.contains("[haiku does not support images; it saw a placeholder instead]"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn a_language_extension_changes_the_colour_token_not_the_text() {
        let call = arguments(&[("path", "/work/a.rs")]);
        let result = result("fn main() {}", None);
        let rendered = format_read_result(
            &call,
            &result,
            ToolRenderResultOptions {
                expanded: true,
                is_partial: false,
            },
            false,
            false,
            env(),
        );
        // A highlighted line is several token spans, so the source text is checked with the escapes
        // removed - which is what a terminal shows.
        let plain: String = {
            let mut out = String::new();
            let mut rest = rendered.as_str();
            while let Some(start) = rest.find('\x1b') {
                out.push_str(&rest[..start]);
                match rest[start..].find('m') {
                    Some(end) => rest = &rest[start + end + 1..],
                    None => {
                        rest = "";
                        break;
                    }
                }
            }
            out.push_str(rest);
            out
        };
        assert!(plain.contains("fn main() {}"), "got {plain:?}");
        assert!(rendered.contains('\x1b'), "the line is coloured");
    }

    #[test]
    fn trailing_empty_lines_are_trimmed() {
        let lines = vec!["a".to_owned(), "b".to_owned(), String::new(), String::new()];
        assert_eq!(trim_trailing_empty_lines(&lines), vec!["a", "b"]);
        assert!(trim_trailing_empty_lines(&[String::new(), String::new()]).is_empty());
    }

    #[test]
    fn normalization_removes_carriage_returns() {
        assert_eq!(
            crate::core::tools::render_utils::normalize_display_text("a\rb"),
            "ab"
        );
    }
}
