// The markdown component, ported from packages/tui/src/components/markdown.ts.
//
// It lexes a message with the `dpi-tui-marked` crate and renders every block type to styled terminal
// lines: headings, code fences, blockquotes, lists, tables, rules, inline emphasis, links, images
// and LaTeX.
//
// Two caches keep a streaming transcript cheap. The token tree is keyed by the normalized source,
// and top-level blocks are keyed by their raw source plus the type of the block after them, so
// appending text re-renders only the last block.
//
// The original holds both caches in `WeakRef`s, betting that a burst of renders (a resize, a theme
// preview, a streaming message) is what needs them and that they can be collected afterwards.
// `RefCell` here is the same bet without a GC: the component owns both caches, so they live
// exactly as long as the component and are dropped with it, which is what the weak references
// approximate.
//
// `flattenLines` has no counterpart: it exists to flatten V8 rope strings, which Rust does not have
// (docs/PLAN.md).

use crate::component::Component;
use crate::components::basic::Styler;
use crate::components::markdown_latex::MARKDOWN_EXTENSIONS;
use crate::js_string;
use crate::latex::render_latex;
use crate::terminal_image::{hyperlink, is_image_line};
use crate::transform::{
    apply_background_to_line, is_whitespace_char, visible_width, wrap_text_with_ansi,
};
use dpi_tui_marked::{Blockquote, List, ListItem, Options, Overrides, Table, Token, TokenTree};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// The default styling applied to all markdown text unless a token overrides it.
#[derive(Clone, Default)]
pub struct DefaultTextStyle {
    /// Foreground painter.
    pub color: Option<Styler>,
    /// Background painter. Applied per line at the padding stage, not per token.
    pub bg_color: Option<Styler>,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub underline: bool,
}

/// The theme: one painter per markdown element.
#[derive(Clone)]
pub struct MarkdownTheme {
    pub heading: Styler,
    pub link: Styler,
    pub link_url: Styler,
    pub code: Styler,
    pub code_block: Styler,
    pub code_block_border: Styler,
    pub quote: Styler,
    pub quote_border: Styler,
    pub hr: Styler,
    pub list_bullet: Styler,
    pub bold: Styler,
    pub italic: Styler,
    pub strikethrough: Styler,
    pub underline: Styler,
    /// Highlights a code block's lines. The component reuses the result for the same code until
    /// `invalidate`.
    pub highlight_code: Option<CodeHighlighter>,
    /// Prefix for each rendered code line. The original defaults it to two spaces.
    pub code_block_indent: Option<String>,
}

/// Highlights a code block's source, given its language. One line per output line.
pub type CodeHighlighter = Rc<dyn Fn(&str, Option<&str>) -> Vec<String>>;

/// A source transform applied before lexing, with the exact width available for content.
pub type MarkdownTransform = Rc<dyn Fn(&str, usize) -> String>;

/// How the component parses and renders the source.
#[derive(Clone)]
pub struct MarkdownOptions {
    /// Preserve source list markers instead of normalizing them.
    pub preserve_ordered_list_markers: bool,
    /// Preserve source backslash escapes instead of normalizing escaped punctuation.
    pub preserve_backslash_escapes: bool,
    /// Transform the source before parsing.
    pub transform: Option<MarkdownTransform>,
    /// Render supported LaTeX expressions instead of leaving them raw. On by default.
    pub render_latex: bool,
}

impl Default for MarkdownOptions {
    /// The original's defaults: LaTeX rendering on (`options.renderLatex !== false`), nothing
    /// preserved.
    fn default() -> Self {
        Self {
            preserve_ordered_list_markers: false,
            preserve_backslash_escapes: false,
            transform: None,
            render_latex: true,
        }
    }
}

/// A top-level block of the last render, keyed by its source and reused by the next render.
#[derive(Debug, Clone, Default)]
struct RenderedBlock {
    /// The width the lines were rendered for; `None` before the first render.
    width: Option<usize>,
    /// The type of the following block, which decides the trailing spacing.
    next_token_type: Option<String>,
    lines: Vec<String>,
    /// Highlighted lines of the block's code, keyed by language and source; they survive a resize.
    highlighted_code: HashMap<String, Vec<String>>,
}

/// The ledger of one render, so a repeated render of the same text at the same width is a clone.
///
/// The cache is validated by the text's version and the width, not by comparing the text: every
/// mutator that can change the source bumps the version, and a message's text can be kilobytes, which
/// would be compared on every frame of a long transcript.
#[derive(Debug, Clone)]
struct CachedRender {
    version: u64,
    width: usize,
    lines: Rc<Vec<String>>,
}

/// The parsed token tree, keyed by the normalized source it was lexed from.
#[derive(Debug, Clone)]
struct CachedTokens {
    source: String,
    tree: Rc<TokenTree>,
}

/// Which painter an inline run uses. The original passes closures that capture the component; the
/// default and identity cases need no capture, so they are variants instead of `Rc` closures.
enum InlineTextStyle {
    Default,
    Identity,
    Custom(Styler),
}

/// The styling a nested inline run restores after an ANSI reset.
struct InlineStyleContext {
    style: InlineTextStyle,
    /// The ANSI prefix this context's painter opens with, re-applied after each reset.
    style_prefix: String,
}

/// A markdown message.
pub struct Markdown {
    text: String,
    padding_x: usize,
    padding_y: usize,
    default_text_style: Option<DefaultTextStyle>,
    theme: MarkdownTheme,
    options: MarkdownOptions,
    default_style_prefix: RefCell<Option<String>>,
    cached: RefCell<Option<CachedRender>>,
    /// Bumped whenever the source text changes, so the render cache is validated in constant time.
    text_version: std::cell::Cell<u64>,
    cached_tokens: RefCell<Option<CachedTokens>>,
    /// The last render's top-level blocks; a streaming message changes only its last one.
    blocks: RefCell<Option<HashMap<String, RenderedBlock>>>,
}

impl Markdown {
    /// A markdown message with the given padding, theme, default text style and options.
    pub fn new(
        text: impl Into<String>,
        padding_x: usize,
        padding_y: usize,
        theme: MarkdownTheme,
        default_text_style: Option<DefaultTextStyle>,
        options: MarkdownOptions,
    ) -> Self {
        Self {
            text: text.into(),
            padding_x,
            padding_y,
            theme,
            default_text_style,
            options,
            default_style_prefix: RefCell::new(None),
            cached: RefCell::new(None),
            text_version: std::cell::Cell::new(0),
            cached_tokens: RefCell::new(None),
            blocks: RefCell::new(None),
        }
    }

    /// Replace the source text.
    pub fn set_text(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.text_version
            .set(self.text_version.get().wrapping_add(1));
        self.clear_render_cache();
    }

    /// The current source text.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replace the theme and drop every styled line, including the cached default prefix.
    pub fn set_theme(&mut self, theme: MarkdownTheme) {
        self.theme = theme;
        self.invalidate();
    }

    fn clear_render_cache(&mut self) {
        *self.cached.borrow_mut() = None;
    }

    /// Apply the default text style to a string, without the background (see `bg_color`).
    fn apply_default_style(&self, text: &str) -> String {
        let Some(style) = &self.default_text_style else {
            return text.to_string();
        };

        let mut styled = text.to_string();
        if let Some(color) = &style.color {
            styled = color(&styled);
        }
        if style.bold {
            styled = (self.theme.bold)(&styled);
        }
        if style.italic {
            styled = (self.theme.italic)(&styled);
        }
        if style.strikethrough {
            styled = (self.theme.strikethrough)(&styled);
        }
        if style.underline {
            styled = (self.theme.underline)(&styled);
        }
        styled
    }

    fn default_style_prefix(&self) -> String {
        if self.default_text_style.is_none() {
            return String::new();
        }
        if let Some(prefix) = self.default_style_prefix.borrow().as_ref() {
            return prefix.clone();
        }
        let prefix = self.style_prefix(|text| self.apply_default_style(text));
        *self.default_style_prefix.borrow_mut() = Some(prefix.clone());
        prefix
    }

    /// The ANSI prefix a painter opens with: everything before the sentinel it was given.
    fn style_prefix(&self, style: impl Fn(&str) -> String) -> String {
        const SENTINEL: char = '\u{0000}';
        let styled = style(&SENTINEL.to_string());
        match styled.find(SENTINEL) {
            Some(index) => styled[..index].to_string(),
            None => String::new(),
        }
    }

    fn default_inline_style_context(&self) -> InlineStyleContext {
        InlineStyleContext {
            style: InlineTextStyle::Default,
            style_prefix: self.default_style_prefix(),
        }
    }

    /// The painter a heading's inline runs restore: bold, underlined at depth 1.
    fn heading_painter(&self, level: u8) -> Styler {
        let heading = self.theme.heading.clone();
        let bold = self.theme.bold.clone();
        let underline = self.theme.underline.clone();
        if level == 1 {
            Rc::new(move |text: &str| heading(&bold(&underline(text))))
        } else {
            Rc::new(move |text: &str| heading(&bold(text)))
        }
    }

    /// Render one top-level block to output lines: wrapped, with margins, padded or backgrounded.
    fn render_block(
        &self,
        block: &mut RenderedBlock,
        token: &Token,
        next_token_type: Option<&str>,
        width: usize,
        content_width: usize,
    ) {
        let left_margin = " ".repeat(self.padding_x);
        let right_margin = " ".repeat(self.padding_x);
        let bg = self
            .default_text_style
            .as_ref()
            .and_then(|style| style.bg_color.clone());
        let mut lines: Vec<String> = Vec::new();

        // Image lines skip wrapping, so split them here: a hard break after an image stays a row.
        let mut token_lines: Vec<String> = Vec::new();
        for line in self.render_token(
            token,
            content_width,
            next_token_type,
            None,
            &mut block.highlighted_code,
        ) {
            if is_image_line(&line) {
                token_lines.extend(line.split('\n').map(str::to_string));
            } else {
                token_lines.push(line);
            }
        }

        for line in token_lines {
            if is_image_line(&line) {
                lines.push(line);
                continue;
            }
            for wrapped in wrap_text_with_ansi(&line, content_width) {
                let line_with_margins = format!("{left_margin}{wrapped}{right_margin}");
                match &bg {
                    Some(bg) => {
                        lines.push(apply_background_to_line(&line_with_margins, width, &**bg));
                    }
                    None => {
                        let padding = width.saturating_sub(visible_width(&line_with_margins));
                        lines.push(format!("{line_with_margins}{}", " ".repeat(padding)));
                    }
                }
            }
        }

        block.lines = lines;
        block.width = Some(width);
        block.next_token_type = next_token_type.map(str::to_string);
    }

    /// Render one token to lines, applying the block-level spacing rules the original applies.
    fn render_token(
        &self,
        token: &Token,
        width: usize,
        next_token_type: Option<&str>,
        style_context: Option<&InlineStyleContext>,
        highlighted_code: &mut HashMap<String, Vec<String>>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();

        match token {
            Token::Heading(heading) => {
                let level = heading.depth;
                let prefix = format!("{} ", "#".repeat(level as usize));
                // Inline tokens inside a heading must restore heading styling after their own
                // resets, so they get the heading context rather than the default text style.
                let painter = self.heading_painter(level);
                let heading_context = InlineStyleContext {
                    style: InlineTextStyle::Custom(Rc::clone(&painter)),
                    style_prefix: self.style_prefix(|text| painter(text)),
                };
                let heading_text =
                    self.render_inline_tokens(&heading.tokens, Some(&heading_context));
                // Levels 1 and 2 are the document title, so the marker is not drawn for them.
                let styled = if level >= 3 {
                    format!("{}{heading_text}", painter(&prefix))
                } else {
                    heading_text
                };
                lines.push(styled);
                if next_token_type.is_some_and(|next| next != "space") {
                    lines.push(String::new());
                }
            }

            Token::Paragraph(paragraph) => {
                lines.push(self.render_inline_tokens(&paragraph.tokens, style_context));
                // A list brings its own spacing, and a space token is the blank line itself.
                if next_token_type.is_some_and(|next| next != "list" && next != "space") {
                    lines.push(String::new());
                }
            }

            Token::Text(_) => {
                let single = std::slice::from_ref(token);
                lines.push(self.render_inline_tokens(single, style_context));
            }

            Token::Extension(extension) if extension.name == "latexBlock" => {
                let pending = extension.pending == Some(true);
                let mut rendered = if !pending && self.options.render_latex {
                    render_latex(&extension.text, true)
                } else {
                    None
                };
                // A 2D layout cannot be wrapped row by row; fall back to the raw source when it does
                // not fit.
                let fits = rendered.as_ref().is_some_and(|rendered| {
                    rendered
                        .split('\n')
                        .all(|line| visible_width(line) <= width)
                });
                if !fits {
                    rendered = Some(js_string::trim(&extension.raw).to_string());
                }
                for line in rendered.unwrap_or_default().split('\n') {
                    lines.push(self.apply_default_style(line));
                }
                if next_token_type.is_some_and(|next| next != "space") {
                    lines.push(String::new());
                }
            }

            Token::Code(code) => {
                let indent = self
                    .theme
                    .code_block_indent
                    .clone()
                    .unwrap_or_else(|| "  ".to_string());
                lines.push((self.theme.code_block_border)(&format!(
                    "```{}",
                    code.lang.as_deref().unwrap_or("")
                )));
                match &self.theme.highlight_code {
                    Some(highlight) => {
                        let key = format!(
                            "{}\u{0000}{}",
                            code.lang.as_deref().unwrap_or(""),
                            code.text
                        );
                        if !highlighted_code.contains_key(&key) {
                            let highlighted = highlight(&code.text, code.lang.as_deref());
                            highlighted_code.insert(key.clone(), highlighted);
                        }
                        for line in &highlighted_code[&key] {
                            lines.push(format!("{indent}{line}"));
                        }
                    }
                    None => {
                        for code_line in code.text.split('\n') {
                            lines.push(format!("{indent}{}", (self.theme.code_block)(code_line)));
                        }
                    }
                }
                lines.push((self.theme.code_block_border)("```"));
                if next_token_type.is_some_and(|next| next != "space") {
                    lines.push(String::new());
                }
            }

            Token::List(list) => {
                lines.extend(self.render_list(list, 0, width, style_context, highlighted_code));
            }

            Token::Table(table) => {
                lines.extend(self.render_table(table, width, next_token_type, style_context));
            }

            Token::Blockquote(quote) => {
                lines.extend(self.render_blockquote(
                    quote,
                    width,
                    next_token_type,
                    style_context,
                    highlighted_code,
                ));
            }

            Token::Hr(_) => {
                lines.push((self.theme.hr)(&"─".repeat(width.min(80))));
                if next_token_type.is_some_and(|next| next != "space") {
                    lines.push(String::new());
                }
            }

            Token::Html(html) => {
                // Rendered as plain text, without its comments; the terminal escapes it.
                lines.push(
                    self.apply_default_style(js_string::trim(&strip_html_comments(&html.raw))),
                );
            }

            Token::Space(_) => lines.push(String::new()),

            _ => {
                if let Some(text) = token_text(token) {
                    lines.push(text.to_string());
                }
            }
        }

        lines
    }

    fn render_blockquote(
        &self,
        token: &Blockquote,
        width: usize,
        next_token_type: Option<&str>,
        style_context: Option<&InlineStyleContext>,
        highlighted_code: &mut HashMap<String, Vec<String>>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let quote = self.theme.quote.clone();
        let italic = self.theme.italic.clone();
        let quote_painter: Styler = Rc::new(move |text: &str| quote(&italic(text)));
        let quote_style_prefix = self.style_prefix(|text| quote_painter(text));
        let apply_quote_style = |line: &str| -> String {
            if quote_style_prefix.is_empty() {
                return quote_painter(line);
            }
            let with_reapplied = line.replace("\x1b[0m", &format!("\x1b[0m{quote_style_prefix}"));
            quote_painter(&with_reapplied)
        };

        // With no room for another border ("│ " plus at least one content column), render the
        // nested content without one. Otherwise each extra level re-wraps every child line at width
        // 1 and the output grows exponentially with nesting depth.
        if width < 3 {
            for (index, child) in token.tokens.iter().enumerate() {
                let next = token.tokens.get(index + 1).map(Token::type_name);
                lines.extend(self.render_token(
                    child,
                    width,
                    next,
                    style_context,
                    highlighted_code,
                ));
            }
            return lines;
        }

        let quote_content_width = width - 2;
        // Blockquotes hold block tokens, so children render through `render_token`; the default
        // message style does not apply inside them.
        let quote_inline_style_context = InlineStyleContext {
            style: InlineTextStyle::Identity,
            style_prefix: quote_style_prefix.clone(),
        };
        let mut rendered_quote_lines: Vec<String> = Vec::new();
        for (index, child) in token.tokens.iter().enumerate() {
            let next = token.tokens.get(index + 1).map(Token::type_name);
            rendered_quote_lines.extend(self.render_token(
                child,
                quote_content_width,
                next,
                Some(&quote_inline_style_context),
                highlighted_code,
            ));
        }

        // Avoid an extra empty quote line before the outer blockquote spacing.
        while rendered_quote_lines.last().is_some_and(String::is_empty) {
            rendered_quote_lines.pop();
        }

        let border = (self.theme.quote_border)("│ ");
        for quote_line in rendered_quote_lines {
            let styled_line = apply_quote_style(&quote_line);
            for wrapped in wrap_text_with_ansi(&styled_line, quote_content_width) {
                lines.push(format!("{border}{wrapped}"));
            }
        }
        if next_token_type.is_some_and(|next| next != "space") {
            lines.push(String::new());
        }
        lines
    }

    fn render_inline_tokens(
        &self,
        tokens: &[Token],
        style_context: Option<&InlineStyleContext>,
    ) -> String {
        let default_context;
        let resolved = match style_context {
            Some(context) => context,
            None => {
                default_context = self.default_inline_style_context();
                &default_context
            }
        };
        let apply_text = |text: &str| -> String {
            match &resolved.style {
                InlineTextStyle::Default => self.apply_default_style(text),
                InlineTextStyle::Identity => text.to_string(),
                InlineTextStyle::Custom(style) => style(text),
            }
        };
        let style_prefix = resolved.style_prefix.as_str();
        let apply_text_with_newlines = |text: &str| -> String {
            text.split('\n')
                .map(apply_text)
                .collect::<Vec<_>>()
                .join("\n")
        };

        let mut result = String::new();
        // After a skipped HTML comment, drop the next text's leading space when the text before it
        // ended with one, so "a <!-- c --> b" renders as "a b".
        let mut drop_leading_space = false;
        for (index, token) in tokens.iter().enumerate() {
            let trimmed: Option<String> = match token {
                Token::Text(text)
                    if drop_leading_space
                        && text.tokens.as_ref().is_none_or(Vec::is_empty)
                        && text.text.starts_with([' ', '\t']) =>
                {
                    Some(text.text.trim_start_matches([' ', '\t']).to_string())
                }
                _ => None,
            };
            drop_leading_space = false;

            match token {
                Token::Extension(extension) if extension.name == "latex" => {
                    let pending = extension.pending == Some(true);
                    let rendered = if !pending && self.options.render_latex {
                        render_latex(&extension.text, false)
                            .unwrap_or_else(|| extension.raw.clone())
                    } else {
                        extension.raw.clone()
                    };
                    result.push_str(&apply_text_with_newlines(&rendered));
                }

                Token::Escape(escape) => {
                    let text = if self.options.preserve_backslash_escapes {
                        &escape.raw
                    } else {
                        &escape.text
                    };
                    result.push_str(&apply_text_with_newlines(text));
                }

                Token::Text(text) => match &text.tokens {
                    // Text tokens in list items can carry nested tokens for inline formatting.
                    Some(nested) if !nested.is_empty() => {
                        result.push_str(&self.render_inline_tokens(nested, Some(resolved)));
                    }
                    _ => result.push_str(&apply_text_with_newlines(
                        trimmed.as_deref().unwrap_or(&text.text),
                    )),
                },

                Token::Paragraph(paragraph) => {
                    result.push_str(&self.render_inline_tokens(&paragraph.tokens, Some(resolved)));
                }

                Token::Strong(strong) => {
                    let bold_content = self.render_inline_tokens(&strong.tokens, Some(resolved));
                    result.push_str(&(self.theme.bold)(&bold_content));
                    result.push_str(style_prefix);
                }

                Token::Em(emphasis) => {
                    let italic_content =
                        self.render_inline_tokens(&emphasis.tokens, Some(resolved));
                    result.push_str(&(self.theme.italic)(&italic_content));
                    result.push_str(style_prefix);
                }

                Token::Codespan(codespan) => {
                    result.push_str(&(self.theme.code)(&codespan.text));
                    result.push_str(style_prefix);
                }

                Token::Link(link) => {
                    let link_text = self.render_inline_tokens(&link.tokens, Some(resolved));
                    let styled_link = (self.theme.link)(&(self.theme.underline)(&link_text));
                    if crate::terminal_image::capabilities().hyperlinks {
                        // OSC 8: the URL is not printed inline, so only the link text shows.
                        result.push_str(&hyperlink(&styled_link, &link.href));
                        result.push_str(style_prefix);
                    } else {
                        // Fallback: print the URL in parentheses when the text differs from it.
                        // Autolinked emails have text "foo@bar.com" and href "mailto:foo@bar.com".
                        let href_for_comparison =
                            link.href.strip_prefix("mailto:").unwrap_or(&link.href);
                        result.push_str(&styled_link);
                        if link.text != link.href && link.text != href_for_comparison {
                            result.push_str(&(self.theme.link_url)(&format!(" ({})", link.href)));
                        }
                        result.push_str(style_prefix);
                    }
                }

                Token::Br(_) => result.push('\n'),

                Token::Del(deleted) => {
                    let del_content = self.render_inline_tokens(&deleted.tokens, Some(resolved));
                    result.push_str(&(self.theme.strikethrough)(&del_content));
                    result.push_str(style_prefix);
                }

                Token::Html(html) => {
                    // Inline HTML renders as plain text; a comment is hidden, and the whitespace
                    // before it goes with it.
                    if html.raw.starts_with("<!--") {
                        drop_leading_space = index == 0
                            || tokens[index - 1]
                                .raw()
                                .chars()
                                .next_back()
                                .is_some_and(|ch| ch == ' ' || ch == '\t');
                    } else {
                        result.push_str(&apply_text_with_newlines(&html.raw));
                    }
                }

                _ => {
                    if let Some(text) = token_text(token) {
                        result.push_str(&apply_text_with_newlines(text));
                    }
                }
            }
        }

        while !style_prefix.is_empty() && result.ends_with(style_prefix) {
            result.truncate(result.len() - style_prefix.len());
        }
        result
    }

    fn get_ordered_list_marker(item: &ListItem) -> Option<String> {
        ordered_list_marker(&item.raw)
    }

    fn get_unordered_list_marker(item: &ListItem) -> Option<String> {
        unordered_list_marker(&item.raw)
    }

    /// Render a list with nesting support.
    fn render_list(
        &self,
        token: &List,
        depth: usize,
        width: usize,
        style_context: Option<&InlineStyleContext>,
        highlighted_code: &mut HashMap<String, Vec<String>>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let indent = "    ".repeat(depth);
        // The list's start property, which is 1 for ordered lists without one.
        let start_number = token.start.unwrap_or(1);

        for (index, item) in token.items.iter().enumerate() {
            // A list's items are always list items; marked has no other shape here.
            let Token::ListItem(item) = item else {
                continue;
            };
            let is_last_item = index == token.items.len() - 1;
            let bullet = if token.ordered {
                if self.options.preserve_ordered_list_markers {
                    Self::get_ordered_list_marker(item)
                        .unwrap_or_else(|| format!("{}. ", start_number + index as u64))
                } else {
                    format!("{}. ", start_number + index as u64)
                }
            } else if self.options.preserve_ordered_list_markers {
                Self::get_unordered_list_marker(item).unwrap_or_else(|| "- ".to_string())
            } else {
                "- ".to_string()
            };
            let task_marker = if item.task {
                format!("[{}] ", if item.checked == Some(true) { "x" } else { " " })
            } else {
                String::new()
            };
            let marker = format!("{bullet}{task_marker}");
            let first_prefix = format!("{indent}{}", (self.theme.list_bullet)(&marker));
            let continuation_prefix = format!("{indent}{}", " ".repeat(visible_width(&marker)));
            let item_width = width.saturating_sub(visible_width(&first_prefix)).max(1);
            let mut rendered_any_line = false;

            for item_token in &item.tokens {
                if let Token::List(nested) = item_token {
                    lines.extend(self.render_list(
                        nested,
                        depth + 1,
                        width,
                        style_context,
                        highlighted_code,
                    ));
                    rendered_any_line = true;
                    continue;
                }

                for line in self.render_token(
                    item_token,
                    item_width,
                    None,
                    style_context,
                    highlighted_code,
                ) {
                    for wrapped in wrap_text_with_ansi(&line, item_width) {
                        let line_prefix = if rendered_any_line {
                            &continuation_prefix
                        } else {
                            &first_prefix
                        };
                        lines.push(format!("{line_prefix}{wrapped}"));
                        rendered_any_line = true;
                    }
                }
            }

            if !rendered_any_line {
                lines.push(first_prefix);
            }

            if token.loose && !is_last_item {
                lines.push(String::new());
            }
        }

        lines
    }

    /// The visible width of the longest word in `text`, capped at `max_width` when given.
    fn get_longest_word_width(text: &str, max_width: Option<usize>) -> usize {
        let longest = text
            .split(is_whitespace_char)
            .filter(|word| !word.is_empty())
            .map(visible_width)
            .max()
            .unwrap_or(0);
        match max_width {
            Some(max_width) => longest.min(max_width),
            None => longest,
        }
    }

    /// Wrap one table cell to fit its column, restoring the surrounding style before the border.
    fn wrap_cell_text(text: &str, max_width: usize, style_prefix: &str) -> Vec<String> {
        let lines = wrap_text_with_ansi(text, max_width.max(1));
        let last = lines.len().saturating_sub(1);
        lines
            .into_iter()
            .enumerate()
            .map(|(index, line)| {
                // Reset text styles after each non-final fragment, so the padding and the border
                // after it are not painted as part of the cell.
                let style_reset = if index < last {
                    "\x1b[22;23;24;25;27;28;29;39m"
                } else {
                    ""
                };
                format!("{line}{style_reset}{style_prefix}")
            })
            .collect()
    }

    /// Render a table with width-aware cell wrapping.
    fn render_table(
        &self,
        token: &Table,
        available_width: usize,
        next_token_type: Option<&str>,
        style_context: Option<&InlineStyleContext>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let num_cols = token.header.len();
        if num_cols == 0 {
            return lines;
        }

        // Border overhead: "│ " + (n-1) * " │ " + " │" = 3n + 1.
        let border_overhead = 3 * num_cols + 1;
        let available_for_cells = available_width as isize - border_overhead as isize;
        if available_for_cells < num_cols as isize {
            // Too narrow to render a stable table; fall back to the raw markdown.
            let mut fallback_lines = if token.raw.is_empty() {
                Vec::new()
            } else {
                wrap_text_with_ansi(&token.raw, available_width)
            };
            if next_token_type.is_some_and(|next| next != "space") {
                fallback_lines.push(String::new());
            }
            return fallback_lines;
        }
        let available_for_cells = available_for_cells as usize;

        const MAX_UNBROKEN_WORD_WIDTH: usize = 30;

        // Natural column widths are what each column needs without constraints.
        let mut natural_widths: Vec<usize> = Vec::with_capacity(num_cols);
        let mut min_word_widths: Vec<usize> = Vec::with_capacity(num_cols);
        for cell in &token.header {
            let header_text = self.render_inline_tokens(&cell.tokens, style_context);
            natural_widths.push(visible_width(&header_text));
            min_word_widths.push(
                Self::get_longest_word_width(&header_text, Some(MAX_UNBROKEN_WORD_WIDTH)).max(1),
            );
        }
        for row in &token.rows {
            for (index, cell) in row.iter().enumerate() {
                let cell_text = self.render_inline_tokens(&cell.tokens, style_context);
                natural_widths[index] = natural_widths[index].max(visible_width(&cell_text));
                min_word_widths[index] = min_word_widths[index].max(Self::get_longest_word_width(
                    &cell_text,
                    Some(MAX_UNBROKEN_WORD_WIDTH),
                ));
            }
        }

        let mut min_column_widths = min_word_widths.clone();
        let mut min_cells_width: usize = min_column_widths.iter().sum();

        if min_cells_width > available_for_cells {
            min_column_widths = vec![1; num_cols];
            let remaining = available_for_cells - num_cols;

            if remaining > 0 {
                let total_weight: usize = min_word_widths
                    .iter()
                    .map(|width| width.saturating_sub(1))
                    .sum();
                let growth: Vec<usize> = min_word_widths
                    .iter()
                    .map(|width| {
                        if total_weight > 0 {
                            (width.saturating_sub(1) as f64 / total_weight as f64
                                * remaining as f64)
                                .floor() as usize
                        } else {
                            0
                        }
                    })
                    .collect();

                for (index, growth) in growth.iter().enumerate() {
                    min_column_widths[index] += *growth;
                }

                let allocated: usize = growth.iter().sum();
                let mut leftover = remaining - allocated;
                let mut index = 0;
                while leftover > 0 && index < num_cols {
                    min_column_widths[index] += 1;
                    leftover -= 1;
                    index += 1;
                }
            }

            min_cells_width = min_column_widths.iter().sum();
        }

        let total_natural_width: usize = natural_widths.iter().sum::<usize>() + border_overhead;
        let column_widths: Vec<usize> = if total_natural_width <= available_width {
            // Everything fits naturally.
            natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| (*width).max(min_column_widths[index]))
                .collect()
        } else {
            // Shrink the columns to fit.
            let total_grow_potential: usize = natural_widths
                .iter()
                .enumerate()
                .map(|(index, width)| width.saturating_sub(min_column_widths[index]))
                .sum();
            let extra_width = available_for_cells.saturating_sub(min_cells_width);
            let mut column_widths: Vec<usize> = min_column_widths
                .iter()
                .enumerate()
                .map(|(index, min_width)| {
                    let min_width_delta = natural_widths[index].saturating_sub(*min_width);
                    let grow = if total_grow_potential > 0 {
                        (min_width_delta as f64 / total_grow_potential as f64 * extra_width as f64)
                            .floor() as usize
                    } else {
                        0
                    };
                    min_width + grow
                })
                .collect();

            // Distribute what rounding left over.
            let allocated: usize = column_widths.iter().sum();
            let mut remaining = available_for_cells.saturating_sub(allocated);
            while remaining > 0 {
                let mut grew = false;
                for index in 0..num_cols {
                    if remaining == 0 {
                        break;
                    }
                    if column_widths[index] < natural_widths[index] {
                        column_widths[index] += 1;
                        remaining -= 1;
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
            column_widths
        };

        let style_prefix = style_context
            .map(|context| context.style_prefix.as_str())
            .unwrap_or_default();

        // Top border.
        let top_border_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "─".repeat(*width))
            .collect();
        lines.push(format!("┌─{}─┐", top_border_cells.join("─┬─")));

        // Header cells, wrapped and bold.
        let header_cell_lines: Vec<Vec<String>> = token
            .header
            .iter()
            .enumerate()
            .map(|(index, cell)| {
                let text = self.render_inline_tokens(&cell.tokens, style_context);
                Self::wrap_cell_text(&text, column_widths[index], style_prefix)
            })
            .collect();
        let header_line_count = header_cell_lines.iter().map(Vec::len).max().unwrap_or(0);

        for line_index in 0..header_line_count {
            let row_parts: Vec<String> = header_cell_lines
                .iter()
                .enumerate()
                .map(|(column, cell_lines)| {
                    let text = cell_lines
                        .get(line_index)
                        .map(String::as_str)
                        .unwrap_or_default();
                    let padding = column_widths[column].saturating_sub(visible_width(text));
                    (self.theme.bold)(&format!("{text}{}", " ".repeat(padding)))
                })
                .collect();
            lines.push(format!("│ {} │", row_parts.join(" │ ")));
        }

        let separator_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "─".repeat(*width))
            .collect();
        let separator_line = format!("├─{}─┤", separator_cells.join("─┼─"));
        lines.push(separator_line.clone());

        // Rows, wrapped the same way.
        for (row_index, row) in token.rows.iter().enumerate() {
            let row_cell_lines: Vec<Vec<String>> = row
                .iter()
                .enumerate()
                .map(|(index, cell)| {
                    let text = self.render_inline_tokens(&cell.tokens, style_context);
                    Self::wrap_cell_text(&text, column_widths[index], style_prefix)
                })
                .collect();
            let row_line_count = row_cell_lines.iter().map(Vec::len).max().unwrap_or(0);

            for line_index in 0..row_line_count {
                let row_parts: Vec<String> = row_cell_lines
                    .iter()
                    .enumerate()
                    .map(|(column, cell_lines)| {
                        let text = cell_lines
                            .get(line_index)
                            .map(String::as_str)
                            .unwrap_or_default();
                        let padding = column_widths[column].saturating_sub(visible_width(text));
                        format!("{text}{}", " ".repeat(padding))
                    })
                    .collect();
                lines.push(format!("│ {} │", row_parts.join(" │ ")));
            }

            if row_index < token.rows.len() - 1 {
                lines.push(separator_line.clone());
            }
        }

        // Bottom border.
        let bottom_border_cells: Vec<String> = column_widths
            .iter()
            .map(|width| "─".repeat(*width))
            .collect();
        lines.push(format!("└─{}─┘", bottom_border_cells.join("─┴─")));

        if next_token_type.is_some_and(|next| next != "space") {
            lines.push(String::new());
        }
        lines
    }
}

impl Markdown {
    /// The rendered lines, shared with the cache so a frame does not copy them.
    fn render_shared(&self, width: usize) -> Rc<Vec<String>> {
        {
            let cached = self.cached.borrow();
            if let Some(cached) = cached.as_ref()
                && cached.version == self.text_version.get()
                && cached.width == width
            {
                return Rc::clone(&cached.lines);
            }
        }

        // Content width excludes the horizontal padding.
        let content_width = width.saturating_sub(self.padding_x * 2).max(1);
        let text = match &self.options.transform {
            Some(transform) => transform(&self.text, content_width),
            None => self.text.clone(),
        };

        if js_string::trim(&text).is_empty() {
            let lines = Rc::new(Vec::new());
            *self.blocks.borrow_mut() = None;
            *self.cached.borrow_mut() = Some(CachedRender {
                version: self.text_version.get(),
                width,
                lines: Rc::clone(&lines),
            });
            return lines;
        }

        // Tabs become three spaces so indentation renders consistently.
        let normalized_text = text.replace('\t', "   ");

        let cached_tree = {
            let cache = self.cached_tokens.borrow();
            match cache.as_ref() {
                Some(cached) if cached.source == normalized_text => Some(Rc::clone(&cached.tree)),
                _ => None,
            }
        };
        let tokens = match cached_tree {
            Some(tree) => tree,
            None => {
                let mut tree = dpi_tui_marked::Lexer::new(
                    Options::default(),
                    Overrides::TUI,
                    &MARKDOWN_EXTENSIONS,
                )
                .lex(&normalized_text);
                trim_partial_closing_fences(&mut tree.tokens);
                remove_html_comment_blocks(&mut tree.tokens);
                let tree = Rc::new(tree);
                *self.cached_tokens.borrow_mut() = Some(CachedTokens {
                    source: normalized_text,
                    tree: Rc::clone(&tree),
                });
                tree
            }
        };

        // A reference link resolves through a definition anywhere in the text, so blocks with the
        // same source can render differently; such texts render without reusing blocks.
        let reuse_blocks = tokens.links.is_empty();
        let mut previous_blocks = self.blocks.borrow_mut().take();
        let mut blocks: HashMap<String, RenderedBlock> = HashMap::new();
        let mut content_lines: Vec<String> = Vec::new();
        for (index, token) in tokens.tokens.iter().enumerate() {
            let next_token_type = tokens.tokens.get(index + 1).map(Token::type_name);
            let raw = token.raw();
            if !reuse_blocks {
                let mut block = RenderedBlock {
                    next_token_type: next_token_type.map(str::to_string),
                    ..RenderedBlock::default()
                };
                self.render_block(&mut block, token, next_token_type, width, content_width);
                content_lines.extend(block.lines);
                continue;
            }
            // `blocks.get(raw) ?? previousBlocks.get(raw)`: a block this render already produced
            // wins, so a repeated source renders once, and the previous render supplies the rest.
            // The previous block is *moved* out of its map, which keeps only what this render used
            // and drops a streamed block's earlier versions.
            let block = blocks.entry(raw.to_string()).or_insert_with(|| {
                previous_blocks
                    .as_mut()
                    .and_then(|blocks| blocks.remove(raw))
                    .unwrap_or_default()
            });
            if block.width != Some(width) || block.next_token_type.as_deref() != next_token_type {
                self.render_block(block, token, next_token_type, width, content_width);
            }
            content_lines.extend(block.lines.iter().cloned());
        }
        *self.blocks.borrow_mut() = Some(blocks);

        // Top and bottom padding: blank lines, painted with the background when there is one.
        let empty_line = " ".repeat(width);
        let bg = self
            .default_text_style
            .as_ref()
            .and_then(|style| style.bg_color.clone());
        let empty_lines: Vec<String> = (0..self.padding_y)
            .map(|_| match &bg {
                Some(bg) => apply_background_to_line(&empty_line, width, &**bg),
                None => empty_line.clone(),
            })
            .collect();

        let mut result = empty_lines.clone();
        result.extend(content_lines);
        result.extend(empty_lines);

        let result = if result.is_empty() {
            vec![String::new()]
        } else {
            result
        };
        let lines = Rc::new(result);
        *self.cached.borrow_mut() = Some(CachedRender {
            version: self.text_version.get(),
            width,
            lines: Rc::clone(&lines),
        });
        lines
    }
}

impl Component for Markdown {
    fn render(&self, width: usize) -> Vec<String> {
        (*Markdown::render_shared(self, width)).clone()
    }

    fn render_shared(&self, width: usize) -> Rc<Vec<String>> {
        Markdown::render_shared(self, width)
    }

    fn invalidate(&mut self) {
        // The theme may have changed, which changes every styled line and the default prefix.
        *self.cached.borrow_mut() = None;
        *self.blocks.borrow_mut() = None;
        *self.default_style_prefix.borrow_mut() = None;
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// The `text` field of a token, for the token types the default arms print as plain text.
///
/// The original's default arm guards on `"text" in token && typeof token.text === "string"`, and
/// only some token objects have that field: `def`, `checkbox`, `hr`, `br` and `space` carry none,
/// which is why they render nothing. `heading`, `paragraph`, `blockquote`, `code`, `html` and a
/// block `text` all have a `text` field but are matched by an earlier arm, so they are absent here.
fn token_text(token: &Token) -> Option<&str> {
    match token {
        Token::Link(link) => Some(&link.text),
        Token::Image(image) => Some(&image.text),
        Token::Strong(delimited) | Token::Em(delimited) | Token::Del(delimited) => {
            Some(&delimited.text)
        }
        Token::Codespan(codespan) => Some(&codespan.text),
        Token::Escape(escape) => Some(&escape.text),
        Token::ListItem(item) => Some(&item.text),
        Token::Extension(extension) => Some(&extension.text),
        _ => None,
    }
}

/// `^(?: {0,3})(\d{1,9}[.)])[ \t]+` over an item's raw source, as `${marker} `.
fn ordered_list_marker(raw: &str) -> Option<String> {
    let spaces = raw.bytes().take_while(|byte| *byte == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &raw[spaces..];
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    if !matches!(rest.as_bytes().get(digits), Some(b'.') | Some(b')')) {
        return None;
    }
    let after = &rest[digits + 1..];
    let separators = after
        .bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count();
    if separators == 0 {
        return None;
    }
    Some(format!("{} ", &rest[..digits + 1]))
}

/// `^(?: {0,3})([-+*])(?:[ \t]+|(?=\r?\n|$))` over an item's raw source, as `${marker} `.
fn unordered_list_marker(raw: &str) -> Option<String> {
    let spaces = raw.bytes().take_while(|byte| *byte == b' ').count();
    if spaces > 3 {
        return None;
    }
    let rest = &raw[spaces..];
    let bullet = rest
        .chars()
        .next()
        .filter(|ch| matches!(ch, '-' | '+' | '*'))?;
    let after = &rest[1..];
    let separators = after
        .bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count();
    let at_line_end = after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n");
    if separators == 0 && !at_line_end {
        return None;
    }
    Some(format!("{bullet} "))
}

/// Remove a streamed partial closing fence's remainder from the last code block's text.
///
/// While a fence streams in, its closing marker arrives one character at a time; without this the
/// code block's text, and so the rendered block, would shrink and grow on every character.
fn trim_partial_closing_fences(tokens: &mut [Token]) {
    let Some(last) = tokens.last_mut() else {
        return;
    };
    match last {
        Token::List(list) => {
            if let Some(Token::ListItem(item)) = list.items.last_mut() {
                trim_partial_closing_fences(&mut item.tokens);
            }
        }
        Token::Blockquote(quote) => trim_partial_closing_fences(&mut quote.tokens),
        Token::Code(code) => {
            let marker: String = code
                .raw
                .chars()
                .take_while(|ch| *ch == '`' || *ch == '~')
                .collect();
            if marker.is_empty() {
                return;
            }
            let last_line = code.raw.split('\n').next_back().unwrap_or_default();
            let fence_char = marker.as_bytes()[0];
            let is_partial_fence = !last_line.is_empty()
                && last_line.len() < marker.len()
                && last_line.bytes().all(|byte| byte == fence_char);
            if !is_partial_fence {
                return;
            }
            // The fence characters are ASCII, so the byte length is the UTF-16 length `slice`
            // counts; the trimmed text is the code without that partial marker line.
            let keep = &code.text[..code.text.len().saturating_sub(last_line.len())];
            code.text = keep.strip_suffix('\n').unwrap_or(keep).to_string();
        }
        _ => {}
    }
}

/// Remove every HTML comment, including an unclosed one that runs to the end, as CommonMark does.
fn strip_html_comments(html: &str) -> String {
    let mut result = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find("<!--") {
        result.push_str(&rest[..start]);
        match rest[start..].find("-->") {
            Some(end) => rest = &rest[start + end + "-->".len()..],
            // An unclosed comment swallows the rest of the block.
            None => return result,
        }
    }
    result.push_str(rest);
    result
}

/// Remove block HTML tokens that hold only comments, so they render no line.
///
/// A removed comment between two blank lines, or at the start or end of the document, also drops a
/// blank line so it leaves no extra gap.
fn remove_html_comment_blocks(tokens: &mut Vec<Token>) {
    let mut index = tokens.len();
    while index > 0 {
        index -= 1;
        match &mut tokens[index] {
            Token::List(list) => {
                for item in &mut list.items {
                    if let Token::ListItem(item) = item {
                        remove_html_comment_blocks(&mut item.tokens);
                    }
                }
            }
            Token::Blockquote(quote) => remove_html_comment_blocks(&mut quote.tokens),
            Token::Html(html) => {
                if !js_string::trim(&strip_html_comments(&html.raw)).is_empty() {
                    continue;
                }
                tokens.remove(index);
                let next_is_space = tokens
                    .get(index)
                    .is_some_and(|token| matches!(token, Token::Space(_)));
                let previous_is_space = index > 0
                    && tokens
                        .get(index - 1)
                        .is_some_and(|token| matches!(token, Token::Space(_)));
                if next_is_space && (index == 0 || previous_is_space) {
                    tokens.remove(index);
                } else if index == tokens.len() && previous_is_space {
                    tokens.remove(index - 1);
                    index -= 1;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity_theme() -> MarkdownTheme {
        let identity: Styler = Rc::new(|text: &str| text.to_string());
        MarkdownTheme {
            heading: Rc::clone(&identity),
            link: Rc::clone(&identity),
            link_url: Rc::clone(&identity),
            code: Rc::clone(&identity),
            code_block: Rc::clone(&identity),
            code_block_border: Rc::clone(&identity),
            quote: Rc::clone(&identity),
            quote_border: Rc::clone(&identity),
            hr: Rc::clone(&identity),
            list_bullet: Rc::clone(&identity),
            bold: Rc::clone(&identity),
            italic: Rc::clone(&identity),
            strikethrough: Rc::clone(&identity),
            underline: Rc::clone(&identity),
            highlight_code: None,
            code_block_indent: None,
        }
    }

    fn markdown(text: &str) -> Markdown {
        Markdown::new(
            text,
            0,
            0,
            identity_theme(),
            None,
            MarkdownOptions::default(),
        )
    }

    #[test]
    fn a_repeated_render_returns_the_cached_lines() {
        let markdown = markdown("# title\n\nbody\n");
        let first = markdown.render(40);
        assert_eq!(markdown.render(40), first);
        // A different width re-renders, and the padded line follows the new width.
        let narrow = markdown.render(10);
        assert!(narrow[0].len() <= 10);
        assert_ne!(narrow, first);
    }

    #[test]
    fn empty_text_renders_no_lines() {
        assert_eq!(markdown("").render(40), Vec::<String>::new());
        assert_eq!(markdown("  \n\t\n ").render(40), Vec::<String>::new());
    }

    /// Padding is added above and below, so the height grows by `2 * paddingY` and every line keeps
    /// the full width.
    #[test]
    fn padding_surrounds_the_content() {
        let padded = Markdown::new(
            "one\n",
            1,
            2,
            identity_theme(),
            None,
            MarkdownOptions::default(),
        );
        let lines = padded.render(20);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], " ".repeat(20));
        assert_eq!(lines[1], " ".repeat(20));
        assert_eq!(lines[3], " ".repeat(20));
        assert_eq!(lines[4], " ".repeat(20));
        assert!(lines[2].starts_with(" one"));
    }

    /// The block reuse has to make a streamed render identical to a fresh one. This is the property
    /// the oracle's streaming case asserts against the original; here it is checked on every prefix
    /// of a document with a table, a list and a fence, which covers every block kind that caches.
    #[test]
    fn reusing_blocks_matches_a_fresh_component_for_every_prefix() {
        let document = "# t\n\npara **bold**\n\n- a\n- b\n\n| x | y |\n| --- | --- |\n| 1 | 2 |\n\n```rs\ncode\n```\n\n> quote\n";
        let mut streaming = markdown("");
        for end in 0..=document.len() {
            let text = &document[..end];
            streaming.set_text(text);
            assert_eq!(
                streaming.render(40),
                markdown(text).render(40),
                "prefix {end} of {document:?}"
            );
            // A second render at the same width must hit the cache and still agree.
            assert_eq!(streaming.render(40), markdown(text).render(40));
        }
    }

    /// A block is re-rendered when the width or the following block's type changes, which is what
    /// decides the trailing blank line.
    #[test]
    fn spacing_depends_on_the_following_block() {
        // A paragraph followed by a list adds no blank line; followed by a heading it does.
        let lines = markdown("text\n\n- item\n").render(40);
        assert_eq!(
            lines.iter().filter(|line| line.trim().is_empty()).count(),
            1
        );
    }

    #[test]
    fn invalidate_drops_the_cache_and_keeps_the_text() {
        let mut markdown = markdown("# a\n");
        let before = markdown.render(40);
        markdown.invalidate();
        assert_eq!(markdown.text(), "# a\n");
        assert_eq!(markdown.render(40), before);
    }

    /// `setText` keeps the parsed tokens when the text did not change but drops the rendered lines,
    /// and a later `setText` with a *different* text re-lexes.
    #[test]
    fn set_text_replaces_the_render() {
        let mut markdown = markdown("# one\n");
        let first = markdown.render(40);
        markdown.set_text("# two\n");
        let second = markdown.render(40);
        assert_ne!(first, second);
        // A level-1 heading is the document title, so its marker is not drawn.
        assert!(second[0].starts_with("two"));
    }

    /// The partial-fence trim: while a closing fence streams in, the code text must not include the
    /// characters of the fence that have arrived.
    #[test]
    fn a_partial_closing_fence_is_not_rendered_as_code() {
        let complete = markdown("```\nabc\n```\n").render(40);
        let mut streaming = markdown("```\nabc\n");
        for partial in ["`", "``"] {
            streaming.set_text(format!("```\nabc\n{partial}"));
            assert_eq!(
                streaming.render(40),
                complete,
                "{partial:?} must render like the closed block"
            );
        }
    }

    /// An HTML block comment renders nothing, and the blank line around it collapses so the document
    /// keeps one separator instead of three.
    #[test]
    fn html_comment_blocks_leave_no_gap() {
        let lines = markdown("one\n\n<!-- hidden -->\n\ntwo\n").render(40);
        let stripped: Vec<&str> = lines.iter().map(|line| line.trim_end()).collect();
        assert_eq!(stripped, vec!["one", "", "two"]);
    }

    #[test]
    fn the_transform_receives_the_content_width() {
        let options = MarkdownOptions {
            transform: Some(Rc::new(|source: &str, width: usize| {
                format!("{width}:{source}")
            })),
            ..MarkdownOptions::default()
        };
        let markdown = Markdown::new("x\n", 2, 0, identity_theme(), None, options);
        // 20 wide with two cells of padding on each side leaves 16 for the content; the transform
        // runs before lexing, so the marker lands in the paragraph it rewrites.
        assert!(
            markdown.render(20)[0].contains("16:x"),
            "got {:?}",
            markdown.render(20)[0]
        );
    }
}
