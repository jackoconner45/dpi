// The lexer: marked's `_Lexer`, which walks block source, then scans the inline content of every
// block that has some.
//
// marked defers inline scanning to a queue so that a link reference defined after its use is known
// when the use is scanned. This port scans inline content after the whole block tree exists, in
// document order, which is the same order the queue is drained in and the same state machine: the
// `inLink` / `inRawBlock` flags carry across inline runs exactly as they do there. The difference
// is that an entry which marked re-lexes and discards (a nested blockquote continuation) is never
// scanned here, so it cannot leave `inRawBlock` set behind it.

use crate::options::{ExtensionLevel, Options, Overrides, TokenizerExtension};
use crate::tokens::{Token, TokenTree};
use crate::tokenizer_block;
use crate::tokenizer_inline;

/// The parser state marked threads through a document.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct State {
    /// Inside `<a>`, where bare URLs are not linked.
    pub in_link: bool,
    /// Inside `<pre>`, `<code>`, `<kbd>` or `<script>`, where inline text is escaped.
    pub in_raw_block: bool,
    /// A link was emitted in the inline run currently being scanned.
    pub link_emitted: bool,
    /// At the top level, where paragraphs exist.
    pub top: bool,
}

/// A markdown lexer. Build one per document; the call to [`Lexer::lex`] consumes it.
#[derive(Debug)]
pub struct Lexer<'a> {
    pub(crate) options: Options,
    pub(crate) overrides: Overrides,
    pub(crate) extensions: &'a [&'a dyn TokenizerExtension],
    pub(crate) state: State,
    pub(crate) tree: TokenTree,
}

impl<'a> Lexer<'a> {
    /// A lexer for the given grammar, the given scanner overrides, and the given extensions.
    pub fn new(
        options: Options,
        overrides: Overrides,
        extensions: &'a [&'a dyn TokenizerExtension],
    ) -> Self {
        Self {
            options,
            overrides,
            extensions,
            state: State {
                top: true,
                ..State::default()
            },
            tree: TokenTree::new(),
        }
    }

    /// Tokenize a document into its token tree and link definitions.
    pub fn lex(mut self, src: &str) -> TokenTree {
        let src = normalize_newlines(src);
        let mut tokens = Vec::new();
        self.block_tokens(&src, &mut tokens, false);
        self.materialize(&mut tokens);
        self.tree.tokens = tokens;
        self.tree
    }

    /// marked's `blockTokens`: the block state machine.
    pub(crate) fn block_tokens(
        &mut self,
        src: &str,
        tokens: &mut Vec<Token>,
        mut last_paragraph_clipped: bool,
    ) {
        let mut src = src;
        let mut shortest = usize::MAX;
        while !src.is_empty() {
            // marked throws on a rule that consumes nothing; a scanner bug is the only way there.
            if src.len() < shortest {
                shortest = src.len();
            } else {
                break;
            }

            if let Some(token) = self.extension_token(src, tokens, ExtensionLevel::Block) {
                let consumed = token.raw().len().min(src.len());
                if consumed == 0 {
                    break;
                }
                src = &src[consumed..];
                tokens.push(token);
                continue;
            }

            // newline
            if let Some(token) = self.space(src) {
                let raw = token.raw().to_string();
                src = &src[raw.len()..];
                // A single newline terminates the previous line, so it belongs to that token.
                if raw.len() == 1
                    && let Some(last) = tokens.last_mut()
                {
                    last.raw_mut().push('\n');
                } else {
                    tokens.push(token);
                }
                continue;
            }

            // code
            if let Some(token) = self.code(src) {
                let raw = token.raw().to_string();
                let text = match &token {
                    Token::Code(code) => code.text.clone(),
                    _ => unreachable!("code returns a code token"),
                };
                src = &src[raw.len()..];
                // An indented code block cannot interrupt a paragraph.
                match tokens.last_mut() {
                    Some(Token::Paragraph(last)) => {
                        if !last.raw.ends_with('\n') {
                            last.raw.push('\n');
                        }
                        last.raw.push_str(&raw);
                        last.text.push('\n');
                        last.text.push_str(&text);
                    }
                    Some(Token::Text(last)) => {
                        if !last.raw.ends_with('\n') {
                            last.raw.push('\n');
                        }
                        last.raw.push_str(&raw);
                        last.text.push('\n');
                        last.text.push_str(&text);
                    }
                    _ => tokens.push(token),
                }
                continue;
            }

            // fences
            if let Some(token) = self.fences(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // heading
            if let Some(token) = self.heading(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // hr
            if let Some(token) = self.hr(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // blockquote
            if let Some(token) = self.blockquote(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // list
            if let Some(token) = self.list(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // html
            if let Some(token) = self.html(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // def
            if let Some(token) = self.def(src) {
                let raw = token.raw().to_string();
                src = &src[raw.len()..];
                match tokens.last_mut() {
                    Some(Token::Paragraph(last)) => {
                        if !last.raw.ends_with('\n') {
                            last.raw.push('\n');
                        }
                        last.raw.push_str(&raw);
                        last.text.push('\n');
                        last.text.push_str(&raw);
                    }
                    Some(Token::Text(last)) => {
                        if !last.raw.ends_with('\n') {
                            last.raw.push('\n');
                        }
                        last.raw.push_str(&raw);
                        last.text.push('\n');
                        last.text.push_str(&raw);
                    }
                    _ => {
                        let Token::Def(def) = &token else {
                            unreachable!("def returns a def token");
                        };
                        if self.tree.link(&def.tag).is_none() {
                            let target = crate::tokens::LinkTarget {
                                href: def.href.clone(),
                                title: def.title.clone(),
                            };
                            self.tree.insert_link(def.tag.clone(), target);
                            tokens.push(token);
                        }
                    }
                }
                continue;
            }

            // table (gfm)
            if let Some(token) = self.table(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // lheading
            if let Some(token) = self.lheading(src) {
                src = &src[token.raw().len()..];
                tokens.push(token);
                continue;
            }

            // top-level paragraph, clipped so it cannot swallow an extension's source
            let cut = self
                .extension_start(src, ExtensionLevel::Block)
                .unwrap_or(src.len());
            let cut_src = &src[..cut];
            if self.state.top
                && let Some(token) = self.paragraph(cut_src)
            {
                let raw = token.raw().to_string();
                let text = match &token {
                    Token::Paragraph(paragraph) => paragraph.text.clone(),
                    _ => unreachable!("paragraph returns a paragraph"),
                };
                match tokens.last_mut() {
                    Some(Token::Paragraph(last)) if last_paragraph_clipped => {
                        if !last.raw.ends_with('\n') {
                            last.raw.push('\n');
                        }
                        last.raw.push_str(&raw);
                        last.text.push('\n');
                        last.text.push_str(&text);
                    }
                    _ => tokens.push(token),
                }
                last_paragraph_clipped = cut_src.len() != src.len();
                src = &src[raw.len()..];
                continue;
            }

            // text
            if let Some(token) = self.text(src) {
                let raw = token.raw().to_string();
                let text = match &token {
                    Token::Text(text) => text.text.clone(),
                    _ => unreachable!("text returns a text token"),
                };
                src = &src[raw.len()..];
                match tokens.last_mut() {
                    Some(Token::Text(last)) => {
                        if !last.raw.ends_with('\n') {
                            last.raw.push('\n');
                        }
                        last.raw.push_str(&raw);
                        last.text.push('\n');
                        last.text.push_str(&text);
                    }
                    _ => tokens.push(token),
                }
                continue;
            }

            break;
        }

        self.state.top = true;
    }

    /// Scan the inline content of every block that has some, in document order.
    fn materialize(&mut self, tokens: &mut [Token]) {
        for token in tokens.iter_mut() {
            match token {
                Token::Heading(heading) => heading.tokens = self.inline_tokens(&heading.text),
                Token::Paragraph(paragraph) => {
                    paragraph.tokens = self.inline_tokens(&paragraph.text);
                }
                Token::Text(text) => text.tokens = Some(self.inline_tokens(&text.text)),
                Token::Blockquote(blockquote) => self.materialize(&mut blockquote.tokens),
                Token::List(list) => self.materialize(&mut list.items),
                Token::ListItem(item) => self.materialize(&mut item.tokens),
                Token::Table(table) => {
                    for cell in &mut table.header {
                        cell.tokens = self.inline_tokens(&cell.text);
                    }
                    for row in &mut table.rows {
                        for cell in row {
                            cell.tokens = self.inline_tokens(&cell.text);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// The first token an extension produces at the start of `src`, in reverse registration order
    /// as marked's `unshift` leaves the list.
    fn extension_token(
        &self,
        src: &str,
        tokens: &[Token],
        level: ExtensionLevel,
    ) -> Option<Token> {
        self.extensions
            .iter()
            .rev()
            .filter(|extension| extension.level() == level)
            .find_map(|extension| extension.tokenize(src, tokens))
    }

    /// The byte offset at which the first extension says a construct starts, for clipping the
    /// paragraph and text rules.
    ///
    /// marked hands `start` the source after its first character and clips at that index plus one,
    /// so a construct at the very front still leaves a character for the built-in rule.
    fn extension_start(&self, src: &str, level: ExtensionLevel) -> Option<usize> {
        let skip = src.chars().next().map_or(0, char::len_utf8);
        let rest = &src[skip..];
        let mut best: Option<usize> = None;
        for extension in self
            .extensions
            .iter()
            .rev()
            .filter(|extension| extension.level() == level)
        {
            if let Some(index) = extension.start(rest) {
                let index = index.min(rest.len());
                best = Some(best.map_or(index, |current: usize| current.min(index)));
            }
        }
        best.map(|index| skip + index)
    }
}

/// `other.carriageReturn = /\r\n|\r/g` → `'\n'`.
fn normalize_newlines(src: &str) -> String {
    src.replace("\r\n", "\n").replace('\r', "\n")
}

/// Tokenize a document with marked's default GFM grammar and no extensions.
pub fn lex(src: &str) -> TokenTree {
    Lexer::new(Options::default(), Overrides::default(), &[]).lex(src)
}
