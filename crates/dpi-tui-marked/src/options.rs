// Grammar options, the scanner overrides the TUI selects, and the extension hook.
//
// marked's options object holds four grammar switches (`gfm`, `breaks`, `pedantic`, `smartypants`)
// and three injection points (`tokenizer`, `extensions`, `hooks`). The TUI builds
// `new Marked()` and sets none of the switches, so the grammar here is marked's default GFM one
// (`gfm: true, breaks: false`) with the switches modelled, and the John Gruber grammar marked
// calls `pedantic` left out: nothing in the port selects it, and half-implementing it would be
// worse than not having the option.
//
// The injection points are not object surgery the way they are in JavaScript. `marked` merges a
// `Tokenizer` subclass over the built-in one and wraps a `use()` tokenizer so a method can be
// replaced while the rest stay put. Rust has no per-method override on a value, and a trait with a
// method for each of marked's twenty-odd tokenizers would push a dynamic dispatch into every step
// of the hot loop. So the two things the TUI actually replaces are a small value type
// (`Overrides`) that selects which of this crate's scanner implementations the lexer calls, and a
// caller-supplied extension is the `TokenizerExtension` trait, which is the shape marked's
// `extensions` array has (a name, a level, a scan, and an optional `start`).

use crate::tokens::Token;

/// Grammar switches marked reads. The defaults are marked's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// GFM tables, strikethrough, task lists, and bare URLs. On by default; the TUI leaves it on.
    pub gfm: bool,
    /// Also GFM, but `breaks` turns a single newline into a hard break. Off in the TUI.
    pub breaks: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            gfm: true,
            breaks: false,
        }
    }
}

/// The scanners `packages/tui/src/components/markdown.ts` replaces, and nothing else.
///
/// Each field picks the TUI's version of one tokenizer method:
///
/// - `cjk_em_strong` is `marked-cjk-friendly`'s `emStrong`, which counts CJK characters as
///   punctuation when it decides whether a `*` run opens or closes emphasis.
/// - `strict_del` is `MarkdownTokenizer.del`, which matches `STRICT_STRIKETHROUGH_REGEX` and never
///   falls back to the GFM delimiter rule.
/// - `stop_urls_at_cjk_punctuation` is `MarkdownTokenizer.url`, which re-scans a bare URL only up
///   to the first character matching `cjkPunctuationRegex`, so a URL does not swallow the CJK text
///   after it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Overrides {
    pub cjk_em_strong: bool,
    pub strict_del: bool,
    pub stop_urls_at_cjk_punctuation: bool,
}

impl Overrides {
    /// The configuration the TUI's markdown component builds.
    pub const TUI: Self = Self {
        cjk_em_strong: true,
        strict_del: true,
        stop_urls_at_cjk_punctuation: true,
    };
}

/// A tokenizer extension: a token that the application recognises before the built-in rules run.
///
/// The TUI registers `latexBlock` (block level) and `latex` (inline level) this way. As in marked,
/// extensions are consulted in reverse registration order, before every built-in rule, and the
/// token they return is pushed as-is; `start` lets the paragraph and text rules stop before a
/// construct the extension owns, so the surrounding markdown is still tokenized normally.
pub trait TokenizerExtension: std::fmt::Debug {
    /// The extension name, which is also the token `type` it returns.
    fn name(&self) -> &str;

    /// Whether the extension scans block source or inline source.
    fn level(&self) -> ExtensionLevel;

    /// Scan a token at the start of `src`, or `None` when this source does not start with one.
    ///
    /// `tokens` is the block or inline list built so far, as marked passes it to an extension.
    /// Extensions return a finished token; they cannot ask this crate to tokenize nested inline
    /// content, which is the one thing marked's `this.lexer` exposes that this hook does not need.
    fn tokenize(&self, src: &str, tokens: &[Token]) -> Option<Token>;

    /// The index within `src` of the next possible extension start, as marked's `start` callback.
    ///
    /// The lexer clips the built-in paragraph and text scanners here. `None` means "no start".
    fn start(&self, src: &str) -> Option<usize> {
        let _ = src;
        None
    }
}

/// Which scanner list an extension joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionLevel {
    Block,
    Inline,
}
