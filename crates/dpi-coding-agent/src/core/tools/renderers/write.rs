// Presentation for the write tool.
//
// `core/tools/renderers/write.ts`. The write row shows the content *as it streams in*, so the original
// keeps an incremental highlight cache: each delta is appended to the last line, only the new segments
// are highlighted, and the first fifty lines are re-highlighted in full so a multi-line construct (a
// comment, a template literal) cannot colour the rest of the file wrongly. When the call is complete,
// the cache is dropped and the whole content is highlighted once.
//
// `highlight.js` has no Rust counterpart here, so `highlightCode` is the unsupported-language branch
// (each line coloured with `mdCodeBlock`), which makes the incremental cache's *output* identical to a
// whole-file pass. The cache is kept anyway, with its structure and its fifty-line rule, because it is
// what a caller's construction reads and because a later highlighter would need it.

use dpi_agent::AgentToolResult;
use dpi_ai_core::JsonValue;

use crate::core::tools::render_utils::{
    normalize_display_text, render_tool_path, replace_tabs, str,
};
use crate::core::tools::renderers::index::{
    RenderEnv, get_language_from_path, highlight_code, text_lines,
};
use crate::extensions::tool_definition::{
    ToolRenderContext, ToolRenderResultOptions, ToolRenderer,
};
use crate::modes::interactive::theme::theme::Theme;

/// How many lines a collapsed call shows.
pub const WRITE_PREVIEW_LINES: usize = 10;

/// How many leading lines an incremental update re-highlights in full, `WRITE_PARTIAL_FULL_HIGHLIGHT_LINES`.
pub const WRITE_PARTIAL_FULL_HIGHLIGHT_LINES: usize = 50;

/// The incremental highlight cache, `WriteHighlightCache`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WriteHighlightCache {
    /// The file the content is for, which decides the language.
    pub raw_path: Option<String>,
    /// The language the lines were highlighted as.
    pub lang: String,
    /// The raw content last seen, which a delta is appended to.
    pub raw_content: String,
    /// The content with tabs expanded, one entry per line.
    pub normalized_lines: Vec<String>,
    /// The highlighted form of [`Self::normalized_lines`].
    pub highlighted_lines: Vec<String>,
}

/// `formatWriteCall`: the title, the path and the content preview.
///
/// A wrong-typed `content` is flagged rather than shown; an empty one shows only the header, because a
/// write that has none yet is still streaming.
#[must_use]
pub fn format_write_call(
    arguments: &JsonValue,
    options: ToolRenderResultOptions,
    theme: &'static Theme,
    cache: Option<&WriteHighlightCache>,
    cwd: &str,
    capabilities: &dpi_tui::terminal_image::TerminalCapabilities,
) -> String {
    let raw_path = str(arguments.get("file_path"))
        .filter(|path| !path.is_empty())
        .or_else(|| str(arguments.get("path")).filter(|path| !path.is_empty()));
    let file_content = str(arguments.get("content"));
    let path_display = render_tool_path(raw_path.as_deref(), theme, cwd, capabilities, None);
    let mut text = format!(
        "{} {path_display}",
        theme.fg("toolTitle", &theme.bold("write"))
    );

    match file_content {
        None => {
            text.push_str(&format!(
                "\n\n{}",
                theme.fg("error", "[invalid content arg - expected string]")
            ));
        }
        Some(content) if !content.is_empty() => {
            let language = raw_path.as_deref().and_then(get_language_from_path);
            let rendered_lines: Vec<String> = match language {
                Some(language) => match cache {
                    Some(cache) => cache.highlighted_lines.clone(),
                    None => highlight_code(
                        &replace_tabs(&normalize_display_text(&content)),
                        Some(language),
                        theme,
                    ),
                },
                None => normalize_display_text(&content)
                    .split('\n')
                    .map(str::to_owned)
                    .collect(),
            };
            let lines = trim_trailing_empty_lines(&rendered_lines);
            let total_lines = lines.len();
            let max_lines = if options.expanded {
                lines.len()
            } else {
                WRITE_PREVIEW_LINES
            };
            let display = &lines[..max_lines.min(lines.len())];
            let remaining = lines.len().saturating_sub(max_lines);
            text.push_str(&format!(
                "\n\n{}",
                display
                    .iter()
                    .map(|line| if language.is_some() {
                        line.clone()
                    } else {
                        theme.fg("toolOutput", &replace_tabs(line))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            if remaining > 0 {
                // The write row's hint names the total as well, which no other row does.
                text.push_str(&format!(
                    "{} {}{}",
                    theme.fg(
                        "muted",
                        &format!("\n... ({remaining} more lines, {total_lines} total,")
                    ),
                    crate::modes::interactive::components::keybinding_hints::key_hint(
                        theme,
                        "app.tools.expand",
                        "to expand"
                    ),
                    theme.fg("muted", ")")
                ));
            }
        }
        Some(_) => {}
    }
    text
}

/// `formatWriteResult`: the error text, or `None` for a successful write.
#[must_use]
pub fn format_write_result(result: &AgentToolResult, theme: &'static Theme) -> Option<String> {
    if result.is_error != Some(true) {
        return None;
    }
    let output = result
        .content
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.clone()),
            dpi_ai_core::content::UserContentBlock::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if output.is_empty() {
        return None;
    }
    Some(format!("\n{}", theme.fg("error", &output)))
}

/// `trimTrailingEmptyLines`.
fn trim_trailing_empty_lines(lines: &[String]) -> Vec<String> {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].is_empty() {
        end -= 1;
    }
    lines[..end].to_vec()
}

/// `highlightSingleLine`.
fn highlight_single_line(line: &str, language: &str, theme: &'static Theme) -> String {
    highlight_code(line, Some(language), theme)
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// `refreshWriteHighlightPrefix`: re-highlight the first fifty lines of a streaming call.
fn refresh_write_highlight_prefix(cache: &mut WriteHighlightCache, theme: &'static Theme) {
    let prefix_count = WRITE_PARTIAL_FULL_HIGHLIGHT_LINES.min(cache.normalized_lines.len());
    if prefix_count == 0 {
        return;
    }
    let prefix_source = cache.normalized_lines[..prefix_count].join("\n");
    let prefix_highlighted = highlight_code(&prefix_source, Some(&cache.lang), theme);
    for index in 0..prefix_count {
        cache.highlighted_lines[index] =
            prefix_highlighted.get(index).cloned().unwrap_or_else(|| {
                highlight_single_line(
                    cache.normalized_lines.get(index).map_or("", String::as_str),
                    &cache.lang,
                    theme,
                )
            });
    }
}

/// `rebuildWriteHighlightCacheFull`: highlight the whole content from scratch.
#[must_use]
pub fn rebuild_write_highlight_cache(
    raw_path: Option<&str>,
    file_content: &str,
    theme: &'static Theme,
) -> Option<WriteHighlightCache> {
    let language = raw_path.and_then(get_language_from_path)?;
    let display = normalize_display_text(file_content);
    let normalized = replace_tabs(&display);
    Some(WriteHighlightCache {
        raw_path: raw_path.map(str::to_owned),
        lang: language.to_owned(),
        raw_content: file_content.to_owned(),
        normalized_lines: normalized.split('\n').map(str::to_owned).collect(),
        highlighted_lines: highlight_code(&normalized, Some(language), theme),
    })
}

/// `updateWriteHighlightCacheIncremental`: extend the cache by the new tail.
///
/// A changed language, a changed path, or content that does not extend what was seen means a full
/// rebuild; otherwise only the new characters are appended and highlighted.
pub fn update_write_highlight_cache(
    cache: Option<WriteHighlightCache>,
    raw_path: Option<&str>,
    file_content: &str,
    theme: &'static Theme,
) -> Option<WriteHighlightCache> {
    let language = raw_path.and_then(get_language_from_path)?;
    let mut cache = match cache {
        None => return rebuild_write_highlight_cache(raw_path, file_content, theme),
        Some(cache) => cache,
    };
    if cache.lang != language
        || cache.raw_path.as_deref() != raw_path
        || !file_content.starts_with(&cache.raw_content)
    {
        return rebuild_write_highlight_cache(raw_path, file_content, theme);
    }
    if file_content.len() == cache.raw_content.len() {
        return Some(cache);
    }
    let delta_raw = &file_content[cache.raw_content.len()..];
    let delta_display = normalize_display_text(delta_raw);
    let delta_normalized = replace_tabs(&delta_display);
    cache.raw_content = file_content.to_owned();
    if cache.normalized_lines.is_empty() {
        cache.normalized_lines.push(String::new());
        cache.highlighted_lines.push(String::new());
    }
    let segments: Vec<&str> = delta_normalized.split('\n').collect();
    let last_index = cache.normalized_lines.len() - 1;
    cache.normalized_lines[last_index].push_str(segments[0]);
    cache.highlighted_lines[last_index] =
        highlight_single_line(&cache.normalized_lines[last_index], &cache.lang, theme);
    for segment in &segments[1..] {
        cache.normalized_lines.push((*segment).to_owned());
        cache
            .highlighted_lines
            .push(highlight_single_line(segment, &cache.lang, theme));
    }
    refresh_write_highlight_prefix(&mut cache, theme);
    Some(cache)
}

/// The write renderer, `writeRenderers`.
#[derive(Debug, Default)]
pub struct WriteRenderers {
    /// The highlight cache of a streaming call.
    pub cache: std::sync::Mutex<Option<WriteHighlightCache>>,
}

impl ToolRenderer for WriteRenderers {
    fn render_call(
        &self,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        let arguments = &context.arguments;
        let raw_path = str(arguments.get("file_path"))
            .filter(|path| !path.is_empty())
            .or_else(|| str(arguments.get("path")).filter(|path| !path.is_empty()));
        let content = str(arguments.get("content"));
        // A streaming call keeps its cache; a complete one drops it, which is the original's rule: a
        // complete call re-highlights the whole file on every update and expand toggle.
        let cache = match (content, context.args_complete) {
            (Some(content), false) => update_write_highlight_cache(
                self.cache
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .clone(),
                raw_path.as_deref(),
                &content,
                env.theme,
            ),
            _ => None,
        };
        *self.cache.lock().unwrap_or_else(|error| error.into_inner()) = cache.clone();
        let text = format_write_call(
            arguments,
            ToolRenderResultOptions {
                expanded: context.expanded,
                is_partial: context.is_partial,
            },
            env.theme,
            cache.as_ref(),
            &context.cwd,
            &env.capabilities,
        );
        Box::new(move || text_lines(&text))
    }

    fn render_result(
        &self,
        result: &AgentToolResult,
        _options: ToolRenderResultOptions,
        context: &ToolRenderContext,
    ) -> Box<dyn Fn() -> Vec<String> + Send + Sync> {
        let env = RenderEnv::detect();
        // The original's `renderResult` folds the context's error flag into the result it is handed.
        let with_error = AgentToolResult {
            is_error: result.is_error.or(Some(context.is_error)),
            ..result.clone()
        };
        let lines = match format_write_result(&with_error, env.theme) {
            Some(output) => text_lines(&output),
            None => Vec::new(),
        };
        Box::new(move || lines.clone())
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

    fn arguments(pairs: &[(&str, &str)]) -> JsonValue {
        let mut object = dpi_ai_core::JsonObject::new();
        for (key, value) in pairs {
            object.insert(*key, *value);
        }
        JsonValue::Object(object)
    }

    fn plain(text: &str) -> String {
        crate::ansi::strip_ansi(text)
    }

    #[test]
    fn the_call_shows_the_path_and_the_first_ten_lines() {
        let content: Vec<String> = (1..=15).map(|index| format!("line {index}")).collect();
        let call = arguments(&[("path", "/work/a.txt"), ("content", &content.join("\n"))]);
        let rendered = format_write_call(
            &call,
            ToolRenderResultOptions::default(),
            default_theme(),
            None,
            "/work",
            &capabilities(),
        );
        assert!(plain(&rendered).contains("line 10"), "got {rendered:?}");
        assert!(!plain(&rendered).contains("line 11"), "got {rendered:?}");
        assert!(
            plain(&rendered).contains("... (5 more lines, 15 total,"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn a_wrong_typed_content_is_flagged() {
        let mut object = dpi_ai_core::JsonObject::new();
        object.insert("path", "a.txt");
        object.insert("content", JsonValue::from(7i64));
        let rendered = format_write_call(
            &JsonValue::Object(object),
            ToolRenderResultOptions::default(),
            default_theme(),
            None,
            "/work",
            &capabilities(),
        );
        assert!(
            plain(&rendered).contains("[invalid content arg - expected string]"),
            "got {rendered:?}"
        );
    }

    #[test]
    fn empty_content_shows_only_the_header() {
        let call = arguments(&[("path", "a.txt"), ("content", "")]);
        let rendered = format_write_call(
            &call,
            ToolRenderResultOptions::default(),
            default_theme(),
            None,
            "/work",
            &capabilities(),
        );
        assert!(!plain(&rendered).contains('\n'), "got {rendered:?}");
    }

    #[test]
    fn an_expanded_call_shows_every_line() {
        let content: Vec<String> = (1..=15).map(|index| format!("line {index}")).collect();
        let call = arguments(&[("path", "a.txt"), ("content", &content.join("\n"))]);
        let rendered = format_write_call(
            &call,
            ToolRenderResultOptions {
                expanded: true,
                is_partial: false,
            },
            default_theme(),
            None,
            "/work",
            &capabilities(),
        );
        assert!(plain(&rendered).contains("line 15"));
        assert!(!plain(&rendered).contains("more lines"));
    }

    #[test]
    fn the_incremental_cache_appends_only_the_new_tail() {
        let full = "one\ntwo\nthree";
        let cache = update_write_highlight_cache(None, Some("a.rs"), "one\n", default_theme())
            .expect("a cache for a known language");
        assert_eq!(cache.normalized_lines, vec!["one", ""]);
        let cache = update_write_highlight_cache(Some(cache), Some("a.rs"), full, default_theme())
            .expect("the cache is extended");
        assert_eq!(cache.normalized_lines, vec!["one", "two", "three"]);
        assert_eq!(cache.highlighted_lines.len(), 3);
    }

    #[test]
    fn content_that_does_not_extend_the_cache_is_highlighted_from_scratch() {
        let cache = update_write_highlight_cache(None, Some("a.rs"), "one\ntwo", default_theme())
            .expect("a cache");
        let rebuilt =
            update_write_highlight_cache(Some(cache), Some("a.rs"), "different", default_theme())
                .expect("a rebuilt cache");
        assert_eq!(rebuilt.normalized_lines, vec!["different"]);
    }

    #[test]
    fn a_changed_path_rebuilds_the_cache() {
        let cache = update_write_highlight_cache(None, Some("a.rs"), "one", default_theme())
            .expect("a cache");
        let rebuilt =
            update_write_highlight_cache(Some(cache), Some("b.rs"), "one", default_theme())
                .expect("a rebuilt cache");
        assert_eq!(rebuilt.raw_path.as_deref(), Some("b.rs"));
    }

    #[test]
    fn a_file_with_no_language_has_no_cache() {
        assert_eq!(
            update_write_highlight_cache(None, Some("Makefile"), "all:", default_theme()),
            None
        );
        assert_eq!(
            rebuild_write_highlight_cache(Some("archive.tar.gz"), "x", default_theme()),
            None
        );
    }

    #[test]
    fn the_same_content_twice_keeps_the_cache_unchanged() {
        let cache = update_write_highlight_cache(None, Some("a.rs"), "one", default_theme())
            .expect("a cache");
        let again =
            update_write_highlight_cache(Some(cache.clone()), Some("a.rs"), "one", default_theme())
                .expect("the same cache");
        assert_eq!(again, cache);
    }

    #[test]
    fn tabs_are_expanded_in_the_cached_lines() {
        let cache = update_write_highlight_cache(None, Some("a.rs"), "a\tb", default_theme())
            .expect("a cache");
        assert_eq!(cache.normalized_lines, vec!["a   b"]);
    }

    #[test]
    fn a_successful_write_draws_nothing() {
        let result = AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new("Successfully wrote to a.txt").into()],
            ..AgentToolResult::default()
        };
        assert_eq!(format_write_result(&result, default_theme()), None);
    }

    #[test]
    fn a_failed_write_is_shown_in_the_error_colour_after_a_blank_line() {
        let result = AgentToolResult {
            content: vec![dpi_ai_core::TextContent::new("EACCES").into()],
            is_error: Some(true),
            ..AgentToolResult::default()
        };
        let rendered = format_write_result(&result, default_theme()).expect("an error");
        assert!(rendered.starts_with('\n'), "got {rendered:?}");
        assert!(plain(&rendered).contains("EACCES"), "got {rendered:?}");
    }
}
