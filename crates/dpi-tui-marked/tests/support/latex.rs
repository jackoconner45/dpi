// The `latex` and `latexBlock` extensions from `packages/tui/src/components/markdown.ts`,
// replicated for the oracle test.
//
// The TUI registers these two extensions on its parser, so the fixture's `tui` trees contain
// `latex`/`latexBlock` tokens. The module does not export its parser, so the extensions are copied
// from it here (the suite's `tools/suites/markdown.mjs` copies the same source); the patterns are
// simple enough for the `regex` crate, which is why this is the only place the crate is used.
//
// The bracket patterns look different from the TypeScript source for two reasons. A JavaScript
// regex writes an escaped backslash as `\\`, so `\\[[ \t]*` is a literal backslash followed by a
// run of `[`, space and tab: the `[` that was meant as a literal opens the class. The `regex` crate
// reads `[[ \t]` as a nested class and rejects it, so the same set is spelled `[\[\t ]` here.

use std::sync::LazyLock;

use dpi_tui_marked::{Extension, ExtensionLevel, Token, TokenizerExtension};
use regex::Regex;

static DOLLAR_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\$\s").expect("pattern"));
static TRAILING_SPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s$").expect("pattern"));
static LEADING_DIGIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d").expect("pattern"));
static UPPER_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Z_][A-Z0-9_]*(?:[^A-Za-z0-9_\s])?$").expect("pattern"));
static WORD_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*").expect("pattern"));
static PENDING_MATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\\[A-Za-z]+|[_^=+*/<>()\[\]|±≤≥≠≈∈→⇒∞∫∑√-]").expect("pattern"));
static TABLE_DELIMITER_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ {0,3}\|?[ \t]*:?-+:?[ \t]*(?:\|[ \t]*:?-+:?[ \t]*)*\|?[ \t]*$").expect("pattern")
});
static BLOCK_DOLLAR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ {0,3}\$\$[ \t]*(?:\n)?([\s\S]*?)\$\$[ \t]*(?:\n|$)").expect("pattern")
});
static BLOCK_BRACKET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ {0,3}\\[\[\t ]*(?:\n)?([\s\S]*?)\\\][ \t]*(?:\n|$)").expect("pattern")
});
static PENDING_BRACKET: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ {0,3}\\[\[\t ]*(?:\n)?([\s\S]*)$").expect("pattern"));
static PENDING_DOLLAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ {0,3}\$\$[ \t]*(?:\n)?([\s\S]*)$").expect("pattern"));
static BLOCK_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|\n) {0,3}(?:\$\$|\\\[)").expect("pattern"));

/// `latexBlock`: display math at block level.
#[derive(Debug, Clone, Copy)]
pub struct LatexBlock;

/// `latex`: inline math.
#[derive(Debug, Clone, Copy)]
pub struct LatexInline;

fn is_escaped(source: &str, index: usize) -> bool {
    source[..index]
        .chars()
        .rev()
        .take_while(|&ch| ch == '\\')
        .count()
        % 2
        == 1
}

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

fn looks_like_pending_dollar_math(source: &str) -> bool {
    PENDING_MATH.is_match(source)
}

/// A table start anywhere in `source`, which display math may not swallow.
fn contains_table_start(source: &str) -> bool {
    let lines: Vec<&str> = source.split('\n').collect();
    for index in 0..lines.len().saturating_sub(1) {
        let delimiter = lines[index + 1];
        if (delimiter.contains('|') || lines[index].contains('|'))
            && TABLE_DELIMITER_ROW.is_match(delimiter)
        {
            return true;
        }
    }
    false
}

fn extension(name: &str, raw: &str, text: &str, pending: bool) -> Token {
    Token::Extension(Extension {
        name: name.to_string(),
        raw: raw.to_string(),
        text: text.to_string(),
        pending: pending.then_some(true),
    })
}

fn tokenize_inline(source: &str) -> Option<Token> {
    let (opening, closing) = if source.starts_with("$$") {
        ("$$", "$$")
    } else if source.starts_with("\\(") {
        ("\\(", "\\)")
    } else if source.starts_with("\\[") {
        ("\\[", "\\]")
    } else if source.starts_with('$') && !DOLLAR_SPACE.is_match(source) {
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
        if TRAILING_SPACE.is_match(inner)
            || LEADING_DIGIT.is_match(after)
            || (UPPER_WORD.is_match(inner) && WORD_START.is_match(after))
            || inner.contains('`')
        {
            return None;
        }
    }

    let Some(closing_index) = closing_index else {
        let pending_source = &source[opening.len()..];
        let pending = opening.starts_with('\\')
            || (!LEADING_DIGIT.is_match(pending_source)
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

fn tokenize_block(source: &str) -> Option<Token> {
    if let Some(captures) = BLOCK_DOLLAR.captures(source)
        && let Some(text) = captures.get(1)
        && !text.as_str().is_empty()
        && !contains_table_start(text.as_str())
    {
        return Some(extension(
            "latexBlock",
            captures.get(0).expect("whole match").as_str(),
            text.as_str().trim(),
            false,
        ));
    }
    if let Some(captures) = BLOCK_BRACKET.captures(source)
        && let Some(text) = captures.get(1)
        && !text.as_str().is_empty()
        && !contains_table_start(text.as_str())
    {
        return Some(extension(
            "latexBlock",
            captures.get(0).expect("whole match").as_str(),
            text.as_str().trim(),
            false,
        ));
    }
    // `pendingBracket?.[1] && …`: an empty capture is falsy in JavaScript, so it does not count.
    if let Some(captures) = PENDING_BRACKET.captures(source)
        && let Some(text) = captures.get(1)
        && !text.as_str().is_empty()
        && !contains_table_start(text.as_str())
    {
        return Some(extension(
            "latexBlock",
            captures.get(0).expect("whole match").as_str(),
            text.as_str(),
            true,
        ));
    }
    if let Some(captures) = PENDING_DOLLAR.captures(source)
        && let Some(text) = captures.get(1)
        && !text.as_str().is_empty()
        && looks_like_pending_dollar_math(text.as_str())
        && !contains_table_start(text.as_str())
    {
        return Some(extension(
            "latexBlock",
            captures.get(0).expect("whole match").as_str(),
            text.as_str(),
            true,
        ));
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
        let found = BLOCK_START.find(src)?;
        let offset = usize::from(found.as_str().starts_with('\n'));
        Some(found.start() + offset)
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
    fn bracket_patterns_match_what_the_typescript_does() {
        // Verified against node: the opening class is `[[ \t]*`, so a lone backslash starts one.
        assert_eq!(
            PENDING_BRACKET.captures("\\*a*").map(|c| c[1].to_string()),
            Some("*a*".to_string())
        );
        assert_eq!(
            PENDING_BRACKET.captures("\\[x").map(|c| c[1].to_string()),
            Some("x".to_string())
        );
        assert!(PENDING_BRACKET.captures("[x]").is_none());
        assert_eq!(
            BLOCK_BRACKET.captures("\\[x\\]").map(|c| c[1].to_string()),
            Some("x".to_string())
        );
        assert_eq!(
            BLOCK_BRACKET.captures("\\x\\]").map(|c| c[1].to_string()),
            Some("x".to_string())
        );
        assert!(BLOCK_BRACKET.captures("\\*a*").is_none());
    }
}
