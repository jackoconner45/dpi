// The `latex` and `latexBlock` tokenizer extensions the markdown component registers.
//
// Both are application code in `packages/tui/src/components/markdown.ts`, installed through marked's
// extension hook: display math (`$$…$$`, `\[…\]`) is a block extension, inline math (`$$…$$`,
// `\(…\)`, `$…$`, `\[…\]`) an inline one. The port registers them on `dpi_tui_marked::Lexer` through
// its `TokenizerExtension` trait, which is the same hook.
//
// The original writes its patterns as JavaScript regexes. The crate takes no regex dependency, so
// each pattern is the same predicate written as a scanner; a pattern that is a whole-string match is
// noted as such, and the rest mirror a `start` or a search.

use crate::js_string;
use crate::transform::is_whitespace_char;
use dpi_tui_marked::{Extension, ExtensionLevel, Token, TokenizerExtension};

/// The extensions the markdown parser installs, in the original's registration order.
pub const MARKDOWN_EXTENSIONS: [&dyn TokenizerExtension; 2] = [&LatexBlock, &LatexInline];

/// Characters that make an unclosed `$$` plausible as math rather than as currency, the class of
/// `looksLikePendingDollarMath`.
const PENDING_MATH_CHARS: &str = "_^=+*/<>()[]|±≤≥≠≈∈→⇒∞∫∑√-";

/// `latexBlock`: display math at block level.
#[derive(Debug, Clone, Copy)]
pub struct LatexBlock;

/// `latex`: inline math.
#[derive(Debug, Clone, Copy)]
pub struct LatexInline;

fn is_ascii_alpha(ch: char) -> bool {
    ch.is_ascii_alphabetic()
}

fn is_space_or_tab(ch: char) -> bool {
    ch == ' ' || ch == '\t'
}

fn trim_space_tab(text: &str) -> &str {
    text.trim_start_matches(is_space_or_tab)
}

/// Skip ` {0,3}` at the start of a block pattern.
///
/// More than three leading spaces means the pattern cannot match: the quantifier is bounded, and the
/// character after it is never a space.
fn strip_block_indent(source: &str) -> Option<&str> {
    let spaces = source.bytes().take_while(|byte| *byte == b' ').count();
    (spaces <= 3).then(|| &source[spaces..])
}

/// Whether `source` starts with a `$` followed by whitespace, i.e. `^\$\s`.
fn dollar_before_space(source: &str) -> bool {
    let mut chars = source.chars();
    chars.next() == Some('$') && chars.next().is_some_and(is_whitespace_char)
}

/// Whether `source` ends with whitespace, i.e. `\s$`.
fn ends_with_space(source: &str) -> bool {
    source.chars().next_back().is_some_and(is_whitespace_char)
}

/// Whether `source` starts with a decimal digit, i.e. `^\d`.
fn starts_with_digit(source: &str) -> bool {
    source.chars().next().is_some_and(|ch| ch.is_ascii_digit())
}

/// Prefix match of `^[A-Za-z_][A-Za-z0-9_]*`: whether `source` starts with an identifier.
///
/// The original's pattern is unanchored at the end, and the rest of the class matches empty, so the
/// first character decides.
fn starts_with_word(source: &str) -> bool {
    source
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
}

/// Whole-string match of `^[A-Z_][A-Z0-9_]*(?:[^A-Za-z0-9_\s])?$`: an upper-case identifier with
/// at most one punctuation character after it.
///
/// JavaScript's `$` also matches before a single final `\n`, so `FOO\n` matches there too.
fn is_upper_word(source: &str) -> bool {
    let source = source.strip_suffix('\n').unwrap_or(source);
    let mut chars = source.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_uppercase() || ch == '_' => {}
        _ => return false,
    }
    let rest: Vec<char> = chars.collect();
    let mut index = 0;
    while index < rest.len()
        && (rest[index].is_ascii_uppercase() || rest[index].is_ascii_digit() || rest[index] == '_')
    {
        index += 1;
    }
    match rest.len() - index {
        0 => true,
        1 => {
            !rest[index].is_ascii_alphanumeric()
                && rest[index] != '_'
                && !is_whitespace_char(rest[index])
        }
        _ => false,
    }
}

/// `looksLikePendingDollarMath`: a backslash command or a math operator, either of which makes an
/// unclosed `$$` a formula still streaming rather than a price.
fn looks_like_pending_dollar_math(source: &str) -> bool {
    let mut chars = source.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' && chars.peek().is_some_and(|next| is_ascii_alpha(*next)) {
            return true;
        }
        if PENDING_MATH_CHARS.contains(ch) {
            return true;
        }
    }
    false
}

/// Whole-string match of `^ {0,3}\|?[ \t]*:?-+:?[ \t]*(?:\|[ \t]*:?-+:?[ \t]*)*\|?[ \t]*$`, the
/// delimiter row of a GFM table.
fn is_table_delimiter_row(row: &str) -> bool {
    let Some(rest) = strip_block_indent(row) else {
        return false;
    };
    let rest = trim_space_tab(rest);
    let rest = rest
        .strip_prefix('|')
        .map_or(rest, |after| trim_space_tab(after));
    let mut rest = rest;
    loop {
        rest = rest.strip_prefix(':').map_or(rest, |after| after);
        let dashes = rest.bytes().take_while(|byte| *byte == b'-').count();
        if dashes == 0 {
            return false;
        }
        rest = &rest[dashes..];
        rest = rest.strip_prefix(':').map_or(rest, |after| after);
        rest = trim_space_tab(rest);
        if rest.is_empty() {
            return true;
        }
        match rest.strip_prefix('|') {
            Some(after) => {
                rest = trim_space_tab(after);
                if rest.is_empty() {
                    return true;
                }
            }
            None => return false,
        }
    }
}

/// `containsTableStart`: whether any line is followed by a delimiter row, which display math may not
/// swallow.
fn contains_table_start(source: &str) -> bool {
    let lines: Vec<&str> = source.split('\n').collect();
    for index in 0..lines.len().saturating_sub(1) {
        let delimiter_row = lines[index + 1];
        if (delimiter_row.contains('|') || lines[index].contains('|'))
            && is_table_delimiter_row(delimiter_row)
        {
            return true;
        }
    }
    false
}

/// The first occurrence of `closing` in `haystack` that is the end of a formula: `closing` followed
/// by `[ \t]*` and then a newline or the end of the source. Returns the capture before `closing` and
/// the index just past the whole match.
fn find_block_closer(haystack: &str, closing: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(closing) {
        let start = from + offset;
        let mut end = start + closing.len();
        end += haystack[end..]
            .bytes()
            .take_while(|byte| *byte == b' ' || *byte == b'\t')
            .count();
        if haystack[end..].is_empty() {
            return Some((start, end));
        }
        if haystack[end..].starts_with('\n') {
            return Some((start, end + 1));
        }
        from = start + closing.len();
    }
    None
}

/// The opener of a block formula: ` {0,3}` then `opener` then `[ \t]*` then an optional newline.
/// Returns the index the capture starts at.
fn strip_block_opener(source: &str, opener: &str) -> Option<usize> {
    let rest = strip_block_indent(source)?;
    let rest = rest.strip_prefix(opener)?;
    let skipped = trim_space_tab(rest).len();
    let mut start = source.len() - skipped;
    if source[start..].starts_with('\n') {
        start += 1;
    }
    Some(start)
}

/// `^ {0,3}\$\$…\$\$[ \t]*(?:\n|$)`: a closed display formula. Returns the whole match and its text.
fn tokenize_dollar_block(source: &str) -> Option<(&str, &str)> {
    let start = strip_block_opener(source, "$$")?;
    let (close_start, whole_end) = find_block_closer(&source[start..], "$$")?;
    let text = &source[start..start + close_start];
    (!text.is_empty()).then(|| (&source[..start + whole_end], text))
}

/// `^ {0,3}\\[…\][ \t]*(?:\n|$)`: a closed bracket display formula.
fn tokenize_bracket_block(source: &str) -> Option<(&str, &str)> {
    let start = strip_block_opener(source, "\\[")?;
    let (close_start, whole_end) = find_block_closer(&source[start..], "\\]")?;
    let text = &source[start..start + close_start];
    (!text.is_empty()).then(|| (&source[..start + whole_end], text))
}

/// `^ {0,3}\\[[ \t]*(?:\n)?([\s\S]*)$`: an unclosed bracket formula, still streaming.
fn tokenize_pending_bracket_block(source: &str) -> Option<&str> {
    let start = strip_block_opener(source, "\\[")?;
    let text = &source[start..];
    (!text.is_empty()).then_some(text)
}

/// `^ {0,3}\$\$[ \t]*(?:\n)?([\s\S]*)$`: an unclosed dollar formula, still streaming.
fn tokenize_pending_dollar_block(source: &str) -> Option<&str> {
    let start = strip_block_opener(source, "$$")?;
    let text = &source[start..];
    (!text.is_empty() && looks_like_pending_dollar_math(text)).then_some(text)
}

fn is_escaped(source: &str, index: usize) -> bool {
    source[..index]
        .chars()
        .rev()
        .take_while(|&ch| ch == '\\')
        .count()
        % 2
        == 1
}

/// The first occurrence of `closing` that is not escaped by a preceding backslash.
fn find_closing_delimiter(source: &str, closing: &str, start: usize) -> Option<usize> {
    let mut from = start;
    while let Some(offset) = source[from..].find(closing) {
        let index = from + offset;
        if !is_escaped(source, index) {
            return Some(index);
        }
        from = index + closing.len();
    }
    None
}

fn extension(name: &str, raw: &str, text: &str, pending: bool) -> Token {
    Token::Extension(Extension {
        name: name.to_string(),
        raw: raw.to_string(),
        text: text.to_string(),
        pending: pending.then_some(true),
    })
}

/// `tokenizeInlineLatex`: inline math, and the "still streaming" cases that stay raw.
fn tokenize_inline(source: &str) -> Option<Token> {
    let (opening, closing) = if source.starts_with("$$") {
        ("$$", "$$")
    } else if source.starts_with("\\(") {
        ("\\(", "\\)")
    } else if source.starts_with("\\[") {
        ("\\[", "\\]")
    } else if source.starts_with('$') && !dollar_before_space(source) {
        ("$", "$")
    } else {
        return None;
    };

    let closing_index = find_closing_delimiter(source, closing, opening.len());
    if let Some(index) = closing_index
        && opening == "$"
    {
        let inner = &source[opening.len()..index];
        let after = &source[index + 1..];
        // A `$` before a digit is usually currency, a trailing space means prose, and `FOO` followed
        // by a word is an identifier; a code span means the backticks own the text. None can be math.
        if ends_with_space(inner)
            || starts_with_digit(after)
            || (is_upper_word(inner) && starts_with_word(after))
            || inner.contains('`')
        {
            return None;
        }
    }

    let Some(closing_index) = closing_index else {
        let pending_source = &source[opening.len()..];
        let pending = opening.starts_with('\\')
            || (!starts_with_digit(pending_source)
                && !pending_source.contains('\n')
                && looks_like_pending_dollar_math(pending_source));
        return pending.then(|| extension("latex", source, pending_source, true));
    };

    let text = &source[opening.len()..closing_index];
    if text.is_empty() || text.contains('\n') {
        return None;
    }
    let raw = &source[..closing_index + closing.len()];
    Some(extension("latex", raw, text, false))
}

/// `tokenizeBlockLatex`: display math, and the pending forms that stay raw while streaming.
fn tokenize_block(source: &str) -> Option<Token> {
    if let Some((raw, text)) = tokenize_dollar_block(source)
        && !contains_table_start(text)
    {
        return Some(extension("latexBlock", raw, js_string::trim(text), false));
    }
    if let Some((raw, text)) = tokenize_bracket_block(source)
        && !contains_table_start(text)
    {
        return Some(extension("latexBlock", raw, js_string::trim(text), false));
    }
    if let Some(text) = tokenize_pending_bracket_block(source)
        && !contains_table_start(text)
    {
        return Some(extension("latexBlock", source, text, true));
    }
    if let Some(text) = tokenize_pending_dollar_block(source)
        && !contains_table_start(text)
    {
        return Some(extension("latexBlock", source, text, true));
    }
    None
}

impl TokenizerExtension for LatexBlock {
    fn name(&self) -> &str {
        "latexBlock"
    }

    fn level(&self) -> ExtensionLevel {
        ExtensionLevel::Block
    }

    fn tokenize(&self, src: &str, _tokens: &[Token]) -> Option<Token> {
        tokenize_block(src)
    }

    fn start(&self, src: &str) -> Option<usize> {
        // `(?:^|\n) {0,3}(?:\$\$|\\\[)`, reporting the index of the first construct character.
        let mut index = 0;
        loop {
            let after_newline = index == 0 || src.as_bytes().get(index - 1) == Some(&b'\n');
            if after_newline {
                let spaces = src[index..]
                    .bytes()
                    .take_while(|byte| *byte == b' ')
                    .count();
                if spaces <= 3 {
                    let rest = &src[index + spaces..];
                    if rest.starts_with("$$") || rest.starts_with("\\[") {
                        return Some(index + spaces);
                    }
                }
            }
            let offset = src[index..].find('\n')?;
            index += offset + 1;
        }
    }
}

impl TokenizerExtension for LatexInline {
    fn name(&self) -> &str {
        "latex"
    }

    fn level(&self) -> ExtensionLevel {
        ExtensionLevel::Inline
    }

    fn tokenize(&self, src: &str, _tokens: &[Token]) -> Option<Token> {
        tokenize_inline(src)
    }

    fn start(&self, src: &str) -> Option<usize> {
        [src.find('$'), src.find("\\("), src.find("\\[")]
            .into_iter()
            .flatten()
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_math_matches_the_javascript_patterns() {
        assert_eq!(
            tokenize_dollar_block("$$\na+b\n$$"),
            Some(("$$\na+b\n$$", "a+b\n"))
        );
        assert_eq!(tokenize_bracket_block("\\[x\\]"), Some(("\\[x\\]", "x")));
        // The closing bracket is a backslash and a bracket: a bare `]` does not close it.
        assert_eq!(tokenize_bracket_block("[x]"), None);
        assert_eq!(tokenize_pending_bracket_block("\\[x"), Some("x"));
    }

    #[test]
    fn delimiter_rows_match_the_javascript_pattern() {
        assert!(is_table_delimiter_row("|---|---|"));
        assert!(is_table_delimiter_row("| --- | ---: |"));
        assert!(is_table_delimiter_row("---"));
        assert!(!is_table_delimiter_row("| a | b |"));
        assert!(is_table_delimiter_row("|---|---  |"));
        // ` {0,3}` is bounded: four leading spaces cannot match.
        assert!(!is_table_delimiter_row("    |---|"));
    }

    #[test]
    fn currency_is_not_pending_math() {
        assert!(!looks_like_pending_dollar_math("5"));
        assert!(looks_like_pending_dollar_math("\\alpha"));
        assert!(looks_like_pending_dollar_math("x^2"));
        assert_eq!(tokenize_inline("$5"), None);
    }

    #[test]
    fn inline_math_matches_the_javascript_patterns() {
        let text = |token: Option<Token>| match token {
            Some(Token::Extension(extension)) => Some((extension.raw, extension.text)),
            _ => None,
        };
        assert_eq!(
            text(tokenize_inline("$x$ rest")),
            Some(("$x$".to_string(), "x".to_string()))
        );
        assert_eq!(
            text(tokenize_inline("$$a$$")),
            Some(("$$a$$".to_string(), "a".to_string()))
        );
        assert_eq!(
            text(tokenize_inline("\\[a\\]")),
            Some(("\\[a\\]".to_string(), "a".to_string()))
        );
        // `\s$` and the identifier rules: prose, an identifier followed by a word, and a code span.
        assert_eq!(tokenize_inline("$a $"), None);
        assert_eq!(tokenize_inline("$FOO bar"), None);
        assert_eq!(tokenize_inline("$a`b`"), None);
        // `$` before a digit is currency next to a number.
        assert_eq!(tokenize_inline("$x$5"), None);
        // A closed formula cannot span lines.
        assert_eq!(tokenize_inline("$a\nb$"), None);
        // An escaped closing delimiter does not close the formula.
        assert!(tokenize_inline("$a \\$ b$").is_some());
    }

    #[test]
    fn the_block_start_finds_a_construct_after_a_newline() {
        assert_eq!(LatexBlock.start("text\n$$x$$"), Some(5));
        assert_eq!(LatexBlock.start("$$x$$"), Some(0));
        assert_eq!(LatexBlock.start("text\n   \\[x\\]"), Some(8));
        // Four spaces of indentation is too much for ` {0,3}`.
        assert_eq!(LatexBlock.start("text\n    $$x$$"), None);
    }
}
