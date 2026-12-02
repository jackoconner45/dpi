// The built-in tool renderers, without the tools themselves: the shared pieces and the registry.
//
// `core/tools/renderers/index.ts`. The original keeps presentation apart from execution so a process
// that only draws a transcript does not load ripgrep, fd or the parameter schemas. Here that split is
// structural: a renderer is a [`ToolRenderer`] and `core::tools::grep` holds the executor.
//
// ## What a renderer is given, and what it is not
//
// The original's `renderCall(args, theme, context)` receives the global `theme`, a context carrying
// `lastComponent` and `state`, and returns a `dpi-tui` component. The port's contract
// (`ToolRenderer`) hands over a [`ToolRenderContext`] and takes back a closure producing lines:
//
//   * the **theme** and the **terminal capabilities** travel in [`RenderEnv`], because they are one
//     value for a whole run and the trait has no slot for them;
//   * `lastComponent`/`state` are the row's own storage, so a renderer here rebuilds its text on every
//     frame instead of mutating a retained `Text`. The text is the same; the allocation is per frame
//     rather than per change. The two renderers that must measure wrapping (the shell's collapsed
//     preview) also expose a width-taking method, because the line-producing closure is not given a
//     width.
//
// Both halves of every renderer are public: the `format_*` function is the text the original builds,
// which is what a test can pin exactly, and the trait implementation is that text turned into lines.
//
// ## Highlighting
//
// `theme.ts`'s `getLanguageFromPath` and `highlightCode` are here rather than in
// `modes/interactive/theme/theme.rs`, which is another slice's file. `getLanguageFromPath` is the
// original's table, ported exactly. `highlightCode` runs highlight.js itself: the vendored 10.7.3
// modules execute in QuickJS behind `utils::highlight_engine`, and the HTML they produce is scanned
// by `utils::syntax_highlight::render_html` with the theme's scope formatters - the two halves the
// original's `utils/syntax-highlight.ts` has. A language highlight.js does not know still takes the
// original's unsupported-language branch, as it does there.

use dpi_ai_core::JsonValue;
use dpi_tui::terminal_image::TerminalCapabilities;

use crate::core::tools::render_utils::get_text_output;
use crate::extensions::tool_definition::ToolRenderer;
use crate::modes::interactive::components::keybinding_hints::key_hint;
use crate::modes::interactive::theme::theme::Theme;

/// The theme and terminal facts every renderer draws with.
#[derive(Clone, Copy, Debug)]
pub struct RenderEnv {
    /// The theme a row is coloured by.
    pub theme: &'static Theme,
    /// What the terminal can display, as `getCapabilities()` reports it.
    pub capabilities: TerminalCapabilities,
}

impl RenderEnv {
    /// The environment a process's own terminal implies.
    #[must_use]
    pub fn detect() -> Self {
        Self {
            theme: crate::modes::interactive::theme::theme::default_theme(),
            capabilities: dpi_tui::terminal_image::detect_capabilities_from_process(),
        }
    }

    /// The same theme with explicit capabilities, which is how a test pins the image fallback.
    #[must_use]
    pub fn with_capabilities(self, capabilities: TerminalCapabilities) -> Self {
        Self {
            capabilities,
            ..self
        }
    }
}

impl Default for RenderEnv {
    fn default() -> Self {
        Self::detect()
    }
}

/// The lines a `Text` component holding `text` renders, one per logical line.
///
/// A renderer's contract ends at lines, and every renderer here builds one styled string exactly as the
/// original does before handing it to `Text`. Splitting on `\n` reproduces that component's content;
/// wrapping and padding belong to the component the host mounts, not to the string.
#[must_use]
pub fn text_lines(text: &str) -> Vec<String> {
    text.split('\n').map(str::to_owned).collect()
}

/// A tool result's details as an object, or `None` when the tool attached none.
///
/// The renderers read named members off `details`; a result with no details reads as an object with
/// nothing in it, which is what the original's `result.details?.x` does.
#[must_use]
pub fn details_object(result: &dpi_agent::AgentToolResult) -> Option<&dpi_ai_core::JsonObject> {
    result.details.as_ref().and_then(JsonValue::as_object)
}

/// A numeric member of a result's details.
#[must_use]
pub fn details_number(result: &dpi_agent::AgentToolResult, key: &str) -> Option<f64> {
    match details_object(result)?.get(key)? {
        JsonValue::Number(number) => Some(number.get()),
        _ => None,
    }
}

/// A string member of a result's details.
#[must_use]
pub fn details_str<'a>(details: &'a dpi_ai_core::JsonObject, key: &str) -> Option<&'a str> {
    details.get(key).and_then(JsonValue::as_str)
}

/// A boolean member of a result's details, defaulting to `false`.
#[must_use]
pub fn details_bool(result: &dpi_agent::AgentToolResult, key: &str) -> bool {
    details_object(result)
        .and_then(|details| details.get(key))
        .and_then(JsonValue::as_bool)
        .unwrap_or(false)
}

/// The result's text, trimmed, as every renderer's body starts from.
#[must_use]
pub fn trimmed_output(
    result: &dpi_agent::AgentToolResult,
    show_images: bool,
    env: RenderEnv,
) -> String {
    get_text_output(&result.content, show_images, &env.capabilities)
        .trim()
        .to_owned()
}

/// The `... (N more lines, <key> to expand)` suffix, as three coloured pieces.
///
/// Written once because four renderers build it, and the original's version is the same expression in
/// each of them.
#[must_use]
pub fn more_lines_hint(remaining: usize, theme: &'static Theme) -> String {
    format!(
        "{} {}{}",
        theme.fg("muted", &format!("\n... ({remaining} more lines,")),
        key_hint(theme, "app.tools.expand", "to expand"),
        theme.fg("muted", ")")
    )
}

/// `getLanguageFromPath`: the language a file extension names, when the table has it.
///
/// `split(".").pop()` means the extension is the text after the *last* dot, lowercased, and a name with
/// no dot - or whose last segment is empty - has none.
#[must_use]
pub fn get_language_from_path(file_path: &str) -> Option<&'static str> {
    let extension = file_path.rsplit('.').next()?.to_lowercase();
    if extension.is_empty() || !file_path.contains('.') {
        return None;
    }
    Some(match extension.as_str() {
        "ts" | "tsx" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" => "python",
        "rb" => "ruby",
        "rs" => "rust",
        "go" => "go",
        "java" => "java",
        "kt" => "kotlin",
        "swift" => "swift",
        "dart" => "dart",
        "groovy" | "gradle" => "groovy",
        "nix" => "nix",
        "c" | "h" => "c",
        "cpp" | "cc" | "cxx" | "hpp" => "cpp",
        "cs" => "csharp",
        "php" => "php",
        "sh" | "bash" | "zsh" => "bash",
        "fish" => "fish",
        "ps1" => "powershell",
        "sql" => "sql",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "sass" => "sass",
        "less" => "less",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" => "xml",
        "md" | "markdown" => "markdown",
        "dockerfile" => "dockerfile",
        "makefile" => "makefile",
        "cmake" => "cmake",
        "lua" => "lua",
        "perl" => "perl",
        "r" => "r",
        "scala" => "scala",
        "clj" => "clojure",
        "ex" | "exs" => "elixir",
        "erl" => "erlang",
        "hs" => "haskell",
        "ml" => "ocaml",
        "vim" => "vim",
        "graphql" => "graphql",
        "proto" => "protobuf",
        "tf" | "hcl" => "hcl",
        _ => return None,
    })
}

/// `highlightCode`: the original's two branches, with `highlight.js` really running.
///
/// `highlight.js` is embedded and executed in QuickJS (`utils::highlight_engine`), because its
/// per-language grammar is the thing that decides which span each token lands in, and a hand-written
/// highlighter would drift from it. So this is the original's function:
///
///   * a language `supportsLanguage` rejects - unknown, or absent - takes the original's own
///     unsupported-language branch: every line coloured with `mdCodeBlock`, no token colouring. That
///     is also what a failing engine answers;
///   * otherwise `hljs.highlight(code, { language, ignoreIllegals: true }).value` is scanned by
///     [`crate::utils::syntax_highlight::render_html`] with the theme's scope formatters, which is
///     what `cli-highlight` does around the same call, and the result is split into lines.
#[must_use]
pub fn highlight_code(code: &str, language: Option<&str>, theme: &'static Theme) -> Vec<String> {
    let plain = |code: &str| -> Vec<String> {
        code.split('\n')
            .map(|line| theme.fg("mdCodeBlock", line))
            .collect()
    };
    let Some(language) =
        language.filter(|name| crate::utils::highlight_engine::supports_language(name))
    else {
        return plain(code);
    };
    let Some(html) = crate::utils::highlight_engine::highlight_html(code, language) else {
        return plain(code);
    };
    let formatters = crate::utils::syntax_highlight::theme_formatters(
        crate::utils::syntax_highlight::ThemeRef::Static(theme),
    );
    crate::utils::syntax_highlight::render_html(&html, &formatters)
        .split('\n')
        .map(str::to_owned)
        .collect()
}

/// The renderers of every built-in tool, keyed by the tool's name.
///
/// `createAllToolRenderers`. `powershell` shares the shell renderer with bash and differs only in the
/// prompt it displays, which is why this is a function rather than a constant.
#[must_use]
pub fn create_all_tool_renderers() -> Vec<(&'static str, std::sync::Arc<dyn ToolRenderer>)> {
    vec![
        (
            "read",
            std::sync::Arc::new(super::read::ReadRenderers::default()),
        ),
        (
            "bash",
            std::sync::Arc::new(super::bash::create_shell_renderers("$")),
        ),
        (
            "powershell",
            std::sync::Arc::new(super::bash::create_shell_renderers("PS>")),
        ),
        (
            "edit",
            std::sync::Arc::new(super::edit::EditRenderers::default()),
        ),
        (
            "write",
            std::sync::Arc::new(super::write::WriteRenderers::default()),
        ),
        ("grep", std::sync::Arc::new(super::grep::GrepRenderers)),
        ("find", std::sync::Arc::new(super::find::FindRenderers)),
        ("ls", std::sync::Arc::new(super::ls::LsRenderers)),
    ]
}

/// The renderers of one tool by name, or `None` for a tool with no built-in presentation.
#[must_use]
pub fn all_tool_renderer(name: &str) -> Option<std::sync::Arc<dyn ToolRenderer>> {
    create_all_tool_renderers()
        .into_iter()
        .find(|(tool_name, _)| *tool_name == name)
        .map(|(_, renderer)| renderer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modes::interactive::theme::theme::default_theme;

    #[test]
    fn the_language_table_reads_the_last_extension() {
        assert_eq!(get_language_from_path("a/b/c.rs"), Some("rust"));
        assert_eq!(get_language_from_path("README.MD"), Some("markdown"));
        assert_eq!(get_language_from_path("archive.tar.gz"), None);
        assert_eq!(get_language_from_path("Makefile"), None);
        assert_eq!(get_language_from_path("a/"), None);
        assert_eq!(get_language_from_path(".bashrc"), None);
    }

    /// The line as a terminal cell would hold it: escapes removed.
    fn plain(line: &str) -> String {
        let mut out = String::new();
        let mut rest = line;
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
    }

    #[test]
    fn a_known_language_is_highlighted_and_an_unknown_one_is_plain() {
        // `highlightCode`: a language highlight.js knows gets token spans, so the line's text is
        // split across several escapes; one it does not is a single `mdCodeBlock` run.
        let lines = highlight_code("fn main() {\n}", Some("rust"), default_theme());
        assert_eq!(lines.len(), 2);
        assert_eq!(plain(&lines[0]), "fn main() {");
        assert!(lines[0].contains('\x1b'), "the tokens colour the line");

        let plain_lines = highlight_code("fn main() {\n}", Some("not-a-language"), default_theme());
        assert_eq!(plain(&plain_lines[0]), "fn main() {");
        assert!(
            plain_lines[0].contains(&default_theme().fg("mdCodeBlock", "fn main() {")),
            "the unsupported-language branch colours the whole line"
        );
    }

    #[test]
    fn every_builtin_tool_has_a_renderer() {
        let names: Vec<&str> = create_all_tool_renderers()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        for expected in [
            "read",
            "bash",
            "powershell",
            "edit",
            "write",
            "grep",
            "find",
            "ls",
        ] {
            assert!(names.contains(&expected), "{expected} has no renderer");
        }
        assert!(all_tool_renderer("nonexistent").is_none());
    }

    #[test]
    fn the_more_lines_hint_names_the_expand_binding() {
        let hint = more_lines_hint(3, default_theme());
        assert!(hint.contains("3 more lines"), "got {hint:?}");
        assert!(hint.ends_with(&default_theme().fg("muted", ")")));
    }
}
