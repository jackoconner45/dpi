// Options, the extension points, and the shared lexer state.
//
// marked's options object holds four switches that change the grammar (`gfm`, `breaks`, `pedantic`,
// `smartypants`) and three injection points (`tokenizer`, `extensions`, `hooks`). The TUI sets
// `gfm: true, breaks: false, pedantic: false` - the defaults - and injects a `Tokenizer` subclass
// plus a `latex`/`latexBlock` extension pair. The switches are modelled as a plain struct; the
// injection points as traits, see below.

use crate::tokens::Token;

/// Grammar switches marked reads. The defaults are marked's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// GFM tables, strikethrough, task lists, bare URLs. The TUI leaves it on.
    pub gfm: bool,
    /// Also GFM, but `breaks` turns single newlines into `<br>`. The TUI leaves it off.
    pub breaks: bool,
    /// John Gruber's original loose grammar instead of CommonMark. The TUI leaves it off.
    pub pedantic: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            gfm: true,
            breaks: false,
            pedantic: false,
        }
    }
}

impl Options {
    /// The grammar marked builds for these switches: GFM with no breaks.
    pub fn gfm_default() -> Self {
        Self::default()
    }
}

/// A tokenizer extension: a block-level or inline-level tokenizer that runs before the built-in
/// ones, plus the `start` index that clips the built-in paragraph and text scanners so they cannot
/// swallow the extension's source.
///
/// This is a trait rather than a single enum because the TUI's `latex` extension is application
/// code with its own regexes (`$$`, `\[`, `$`), and the port must not bake that policy into the
/// parser crate. The parser only needs the three things marked's `use({ extensions })` wires up:
/// a name, a level, and a scan over the remaining source. A caller registers a `LatexExtension`
/// struct (see the crate tests) and gets the identical token tree.
pub trait TokenizerExtension: std::fmt::Debug {
    /// The extension name, which becomes the token `type`.
    fn name(&self) -> &str;

    /// Whether the extension scans block source or inline source.
    fn level(&self) -> ExtensionLevel;

    /// Scan a token starting at the beginning of `src`, or `None` when there is none.
    ///
    /// `tokens` is the block or inline token list built so far, for extensions that need to look at
    /// it, as marked passes it.
    fn tokenize(&self, src: &str, tokens: &[Token]) -> Option<Token>;

    /// Index within `src` of the next possible extension start, as marked's `start` callback.
    ///
    /// The lexer clips the built-in paragraph and text scanners here, so text before an extension
    /// is tokenized as markdown and the extension sees the rest. `None` means "no start here".
    fn start(&self, src: &str) -> Option<usize>;
}

/// Which scanner list an extension joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionLevel {
    Block,
    Inline,
}

/// The hooks marked exposes that change lexing. Only `emStrongMask` affects the token tree; the
/// other hooks (`preprocess`, `postprocess`, `processAllTokens`, `provideLexer`, `provideParser`)
/// wrap whole documents and are not needed to produce tokens.
pub trait Hooks: std::fmt::Debug {
    /// Rewrite the masked source that emphasis and strikethrough flanking is computed against.
    ///
    /// marked calls this so an extension's constructs (a `$...$` formula) cannot be read as
    /// emphasis. The default is the identity.
    fn em_strong_mask(&self, lexer: &Lexer, masked_src: &str) -> String;
}

/// The identity hooks: marked's default when no `hooks` object is passed.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoHooks;

impl Hooks for NoHooks {
    fn em_strong_mask(&self, _lexer: &Lexer, masked_src: &str) -> String {
        masked_src.to_string()
    }
}

/// Tokenizer overrides: the methods the TUI's `MarkdownTokenizer` subclass replaces.
///
/// marked merges a subclass's methods over the built-in ones, with a `false` return falling back to
/// the built-in behaviour. Two methods matter for the TUI: `url()` (stop bare URLs at CJK
/// punctuation) and `del()` (the strict strikethrough regex). They are separate methods rather than
/// flags because each replaces one built-in scanner, and a third override would be a third method.
pub trait TokenizerOverrides: std::fmt::Debug {
    /// Replace the GFM bare-URL scanner. `None` falls back to the built-in scan.
    fn url(&self, _lexer: &Lexer, src: &str) -> Option<Token> {
        let _ = src;
        None
    }

    /// Replace the GFM strikethrough scanner. `None` falls back to the built-in scan.
    fn del(&self, _lexer: &Lexer, src: &str, masked_src: &str, prev_char: &str) -> Option<Token> {
        let _ = (src, masked_src, prev_char);
        None
    }
}

/// No tokenizer overrides: marked's plain `Tokenizer`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoOverrides;

impl TokenizerOverrides for NoOverrides {}

// Imports below the trait definitions only so the doc comments above read first.
use crate::lexer::Lexer;
