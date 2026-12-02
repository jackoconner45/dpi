// Applying a theme to highlight.js output: the span scanner, not the highlighter.
//
// `utils/syntax-highlight.ts` does two separable things. It registers highlight.js grammars for
// twenty-one languages (that is highlight.js: a JS library with a per-language state machine per
// grammar), and it walks highlight.js's rendered HTML, tracking which `hljs-*` scope each run of text
// belongs to, and hands each run to the theme's formatter for the innermost scope.
//
// The second half is a string scanner with no dependency, so it is ported here: [`render_html`] and
// the scope-resolution rules ([`HighlightTheme`]'s lookup). The first half is not:
//
//   * `highlight`, `supportsLanguage` and `getHighlightLanguageCount` all delegate to `hljs`, and
//     `loadAllHighlightLanguages` imports the full grammar bundle at runtime. Writing a
//     highlighter is out of scope by instruction, and a Rust highlight.js port is a separate
//     project.
//   * Consequently `highlight(code, options)` is not ported; a caller with the language already
//     known can pass highlight.js-shaped HTML to [`render_html`], or use the tokenizer in
//     `dpi-tui-marked`.
//
// ## The theme is a closure map
//
// The original's `HighlightFormatter` is `(text: string) => string` and its theme is
// `Partial<Record<string, HighlightFormatter>>`. Rust cannot put a `Fn` in a plain map value without
// boxing, so a theme is an ordered set of boxed closures with a builder; that keeps the shape the
// original has (theme entries are functions, not style structs) instead of inventing a style model
// the original does not have.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::utils::html::decode_html_entity_at;

/// A theme's formatter for one scope: text in, marked-up text out.
pub type HighlightFormatter = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// What a theme says about each scope, and what it does for a scope it does not name.
#[derive(Clone, Default)]
pub struct HighlightTheme {
    formatters: BTreeMap<String, HighlightFormatter>,
    default: Option<HighlightFormatter>,
}

impl HighlightTheme {
    /// An empty theme, which leaves every run unformatted.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The same theme with a formatter for one scope.
    #[must_use]
    pub fn with(
        mut self,
        scope: impl Into<String>,
        formatter: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Self {
        self.formatters.insert(scope.into(), Arc::new(formatter));
        self
    }

    /// The same theme with the formatter used when no scope matches.
    #[must_use]
    pub fn with_default(
        mut self,
        formatter: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> Self {
        self.default = Some(Arc::new(formatter));
        self
    }

    /// The formatter for a scope: exact, then the part before the first `.`, then before the first
    /// `-`.
    ///
    /// The order matters because highlight.js emits both hierarchical (`title.function.invoke`) and
    /// dashed (`template-tag`) scope names, and a theme may name either a whole scope or its family.
    fn formatter_for(&self, scope: &str) -> Option<&HighlightFormatter> {
        if let Some(formatter) = self.formatters.get(scope) {
            return Some(formatter);
        }
        if let Some(dot) = scope.find('.')
            && let Some(formatter) = self.formatters.get(&scope[..dot])
        {
            return Some(formatter);
        }
        if let Some(dash) = scope.find('-')
            && let Some(formatter) = self.formatters.get(&scope[..dash])
        {
            return Some(formatter);
        }
        None
    }

    /// The formatter for the innermost named scope in `scopes`, or the theme's default.
    fn active_formatter(&self, scopes: &[Option<String>]) -> Option<&HighlightFormatter> {
        for scope in scopes.iter().rev().flatten() {
            if let Some(formatter) = self.formatter_for(scope) {
                return Some(formatter);
            }
        }
        self.default.as_ref()
    }
}

impl std::fmt::Debug for HighlightTheme {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HighlightTheme")
            .field("scopes", &self.formatters.keys().collect::<Vec<_>>())
            .field("has_default", &self.default.is_some())
            .finish()
    }
}

/// The scope a `<span class="hljs-...">` tag names, if it names one.
///
/// The class attribute may be quoted either way, and the first `hljs-` class in it wins.
#[must_use]
pub fn scope_from_span_tag(tag: &str) -> Option<String> {
    let class_value = class_attribute(tag)?;
    class_value
        .split_whitespace()
        .find_map(|name| name.strip_prefix("hljs-"))
        .map(str::to_owned)
}

/// The value of a `class` attribute in a tag, if it has one.
fn class_attribute(tag: &str) -> Option<&str> {
    let bytes = tag.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        if bytes[cursor] != b'c' || !is_class_name_start(bytes, cursor) {
            cursor += 1;
            continue;
        }
        let mut after = cursor + "class".len();
        while bytes
            .get(after)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            after += 1;
        }
        if bytes.get(after) != Some(&b'=') {
            cursor = after;
            continue;
        }
        after += 1;
        while bytes
            .get(after)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            after += 1;
        }
        let quote = *bytes.get(after)?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        let start = after + 1;
        let end = tag[start..].find(char::from(quote))? + start;
        return Some(&tag[start..end]);
    }
    None
}

/// Whether `class` at `index` is a whole attribute name, not the tail of another one.
fn is_class_name_start(bytes: &[u8], index: usize) -> bool {
    match index
        .checked_sub(1)
        .and_then(|previous| bytes.get(previous))
    {
        None => true,
        Some(byte) => !(byte.is_ascii_alphanumeric() || *byte == b'-' || *byte == b'_'),
    }
}

/// Whether a `<span` open tag starts at `index`, with a character after the name that can follow it.
fn is_span_open_tag_start(html: &str, index: usize) -> bool {
    let rest = &html[index..];
    let Some(after) = rest.strip_prefix("<span") else {
        return false;
    };
    match after.as_bytes().first() {
        None => false,
        Some(byte) => matches!(byte, b'>' | b' ' | b'\t' | b'\n' | b'\r'),
    }
}

/// The closing tag every highlight.js span ends with.
const SPAN_CLOSE: &str = "</span>";

/// Applies a theme to highlight.js-rendered HTML.
///
/// Text is buffered and formatted when the scope changes, so one formatter call gets one run rather
/// than one character, and a run's newlines are formatted line by line: a formatter that wraps text
/// in an escape sequence must not span a line break, which is what the original's per-line mapping
/// guarantees.
#[must_use]
pub fn render_html(html: &str, theme: &HighlightTheme) -> String {
    let mut output = String::with_capacity(html.len());
    let mut text_buffer = String::new();
    let mut scopes: Vec<Option<String>> = Vec::new();

    let flush_text = |buffer: &mut String, output: &mut String, scopes: &[Option<String>]| {
        if buffer.is_empty() {
            return;
        }
        match theme.active_formatter(scopes) {
            Some(formatter) => {
                let mut first = true;
                for line in buffer.split('\n') {
                    if !first {
                        output.push('\n');
                    }
                    first = false;
                    if line.is_empty() {
                        continue;
                    }
                    output.push_str(&formatter(line));
                }
            }
            None => output.push_str(buffer),
        }
        buffer.clear();
    };

    let mut index = 0usize;
    while index < html.len() {
        if is_span_open_tag_start(html, index) {
            let tag_end = html[index + 5..].find('>').map(|offset| index + 5 + offset);
            if let Some(tag_end) = tag_end {
                flush_text(&mut text_buffer, &mut output, &scopes);
                scopes.push(scope_from_span_tag(&html[index..=tag_end]));
                index = tag_end + 1;
                continue;
            }
        }

        if html[index..].starts_with(SPAN_CLOSE) {
            flush_text(&mut text_buffer, &mut output, &scopes);
            scopes.pop();
            index += SPAN_CLOSE.len();
            continue;
        }

        let character = html[index..].chars().next().expect("a character boundary");
        if character == '&'
            && let Some(decoded) = decode_html_entity_at(html, index)
        {
            text_buffer.push_str(&decoded.text);
            index += decoded.length;
            continue;
        }
        text_buffer.push(character);
        index += character.len_utf8();
    }

    flush_text(&mut text_buffer, &mut output, &scopes);
    output
}

/// A theme a highlight formatter can hold: the process-wide default, or one a component owns.
///
/// The formatters are `'static` closures, so the theme they read has to outlive them. A caller with a
/// leaked/default theme hands over a `&'static Theme`; one rendering with an `Arc<Theme>` hands the
/// `Arc` (a clone of the pointer, not of the palette) and pays nothing per formatter.
#[derive(Clone)]
pub enum ThemeRef {
    /// `default_theme()` and the other `'static` accessors.
    Static(&'static crate::modes::interactive::theme::theme::Theme),
    /// A theme a component holds, which is what the interactive renderer passes down.
    Arc(std::sync::Arc<crate::modes::interactive::theme::theme::Theme>),
}

impl ThemeRef {
    fn get(&self) -> &crate::modes::interactive::theme::theme::Theme {
        match self {
            Self::Static(theme) => theme,
            Self::Arc(theme) => theme,
        }
    }

    /// One theme token applied to `text`, which is what a syntax-highlight formatter does.
    #[must_use]
    pub fn fg(&self, token: &str, text: &str) -> String {
        self.get().fg(token, text)
    }
}

/// `buildCliHighlightTheme(theme)`: dpi's theme as highlight.js scope formatters.
///
/// The mapping is `modes/interactive/theme/theme.ts`'s, member for member - `keyword` is
/// `syntaxKeyword`, `built_in` is `syntaxType`, `comment`/`doctag` are `syntaxComment`, `meta` is
/// `muted`, and so on - and the emphasis scopes take the theme's own style functions instead of a
/// colour. Every scope highlight.js can emit is named here, so [`HighlightTheme::active_formatter`]'s
/// fallback is the `default` formatter, which is `text`, exactly as the original's is.
#[must_use]
pub fn theme_formatters(theme: ThemeRef) -> HighlightTheme {
    use crate::modes::interactive::theme::theme::Theme;

    let fg_theme = theme.clone();
    let style_theme = theme;
    let fg = move |token: &'static str| {
        let theme = fg_theme.clone();
        move |text: &str| theme.get().fg(token, text)
    };
    let style = move |apply: fn(&Theme, &str) -> String| {
        let theme = style_theme.clone();
        move |text: &str| apply(theme.get(), text)
    };

    HighlightTheme::new()
        .with("keyword", fg("syntaxKeyword"))
        .with("built_in", fg("syntaxType"))
        .with("literal", fg("syntaxNumber"))
        .with("number", fg("syntaxNumber"))
        .with("regexp", fg("syntaxString"))
        .with("string", fg("syntaxString"))
        .with("subst", fg("text"))
        .with("comment", fg("syntaxComment"))
        .with("doctag", fg("syntaxComment"))
        .with("meta", fg("muted"))
        .with("function", fg("syntaxFunction"))
        .with("title", fg("syntaxFunction"))
        .with("class", fg("syntaxType"))
        .with("type", fg("syntaxType"))
        .with("tag", fg("syntaxPunctuation"))
        .with("name", fg("syntaxKeyword"))
        .with("attr", fg("syntaxVariable"))
        .with("variable", fg("syntaxVariable"))
        .with("params", fg("syntaxVariable"))
        .with("operator", fg("syntaxOperator"))
        .with("punctuation", fg("syntaxPunctuation"))
        .with("emphasis", style(Theme::italic))
        .with("strong", style(Theme::bold))
        .with("link", style(Theme::underline))
        .with("addition", fg("toolDiffAdded"))
        .with("deletion", fg("toolDiffRemoved"))
        .with_default(fg("text"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bracket(scope: &'static str) -> impl Fn(&str) -> String + Send + Sync + 'static {
        move |text| format!("[{scope}]{text}[/{scope}]")
    }

    #[test]
    fn the_innermost_scope_wins() {
        let theme = HighlightTheme::new()
            .with("keyword", bracket("keyword"))
            .with("string", bracket("string"));
        assert_eq!(
            render_html(
                r#"<span class="hljs-keyword">if</span> <span class="hljs-string">"x"</span>"#,
                &theme
            ),
            "[keyword]if[/keyword] [string]\"x\"[/string]"
        );
    }

    #[test]
    fn a_dotted_scope_falls_back_to_its_family() {
        let theme = HighlightTheme::new().with("title", bracket("title"));
        assert_eq!(
            render_html(r#"<span class="hljs-title function_">f</span>"#, &theme),
            "[title]f[/title]"
        );
    }

    #[test]
    fn a_dashed_scope_falls_back_to_its_prefix() {
        let theme = HighlightTheme::new().with("template", bracket("template"));
        assert_eq!(
            render_html(r#"<span class="hljs-template-tag">x</span>"#, &theme),
            "[template]x[/template]"
        );
    }

    #[test]
    fn the_default_formats_unscoped_text() {
        let theme = HighlightTheme::new().with_default(|text| format!("({text})"));
        assert_eq!(render_html("plain", &theme), "(plain)");
    }

    #[test]
    fn an_unthemed_theme_leaves_the_html_alone() {
        let html = r#"<span class="hljs-keyword">if</span> &amp; then"#;
        assert_eq!(render_html(html, &HighlightTheme::new()), "if & then");
    }

    #[test]
    fn a_run_is_formatted_line_by_line() {
        let theme = HighlightTheme::new().with_default(|text| format!("<b>{text}</b>"));
        assert_eq!(
            render_html("one\ntwo\n\nthree", &theme),
            "<b>one</b>\n<b>two</b>\n\n<b>three</b>"
        );
    }
}
