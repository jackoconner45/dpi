// The lexer: marked's `_Lexer`, which walks block source and then drains an inline queue.
//
// marked defers inline scanning through a queue rather than scanning a block's content as it is
// produced, for two reasons that both change the token tree:
//
// 1. A link reference defined later in the document must be known when an earlier use is scanned.
// 2. The queue is a mutable list the block tokenizers keep editing. An indented code block that
//    continues a paragraph rewrites the *last* queued source, a text token merged into the previous
//    one pops its own entry, a task checkbox strips the marker from the last queued source matching
//    `listIsTask` (which is not necessarily the item's own), and a checkbox is unshifted into the
//    queued token list of the item's first block. Scanning eagerly would lose all of that.
//
// So the port keeps the queue: a block token records the queue slot its content belongs to
// (`inline_slot`), the `lex` method drains the queue in push order exactly as `lex()` does, and a
// final walk moves each drained list into the token that owns the slot.

use crate::options::{ExtensionLevel, Options, Overrides, TokenizerExtension};

thread_local! {
    pub static PHASES: std::cell::RefCell<[usize; 4]> = const { std::cell::RefCell::new([0; 4]) };
}

pub mod lexer_phases {
    pub fn read_phases() -> [usize; 4] {
        super::PHASES.with(|p| *p.borrow())
    }
    pub fn reset_phases() {
        super::PHASES.with(|p| *p.borrow_mut() = [0; 4]);
    }
}
use crate::tokens::{Token, TokenTree};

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

/// One entry of the inline queue: a source to scan and the list it fills.
///
/// `tokens` is not always empty when the scan runs: a loose task item's checkbox is unshifted here
/// first, which is why the drain appends to it instead of replacing it.
#[derive(Debug, Clone, Default)]
pub(crate) struct InlineEntry {
    pub src: String,
    pub tokens: Vec<Token>,
}

/// A markdown lexer. Build one per document; the call to [`Lexer::lex`] consumes it.
#[derive(Debug)]
pub struct Lexer<'a> {
    pub(crate) options: Options,
    pub(crate) overrides: Overrides,
    pub(crate) extensions: &'a [&'a dyn TokenizerExtension],
    pub(crate) state: State,
    pub(crate) tree: TokenTree,
    pub(crate) inline_queue: Vec<InlineEntry>,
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
            inline_queue: Vec::new(),
        }
    }

    /// Tokenize a document into its token tree and link definitions.
    pub fn lex(mut self, src: &str) -> TokenTree {
        let __t0 = std::time::Instant::now();
        let src = normalize_newlines(src);
        let __t1 = std::time::Instant::now();
        let mut tokens = Vec::new();
        self.block_tokens(&src, &mut tokens, false);
        let __t2 = std::time::Instant::now();

        // `lex()` drains the queue in push order; each scan may read the link table the block pass
        // finished filling.
        for index in 0..self.inline_queue.len() {
            let src = self.inline_queue[index].src.clone();
            let mut scanned = std::mem::take(&mut self.inline_queue[index].tokens);
            self.inline_tokens_into(&src, &mut scanned);
            self.inline_queue[index].tokens = scanned;
        }

        let __t3 = std::time::Instant::now();
        self.assign_inline(&mut tokens);
        let __t4 = std::time::Instant::now();
        self.tree.tokens = tokens;
        PHASES.with(|p| {
            let mut p = p.borrow_mut();
            p[0] += (__t1 - __t0).as_nanos() as usize;
            p[1] += (__t2 - __t1).as_nanos() as usize;
            p[2] += (__t3 - __t2).as_nanos() as usize;
            p[3] += (__t4 - __t3).as_nanos() as usize;
        });
        self.tree
    }

    /// Queue inline source for scanning after the block pass, as marked's `inline()` does.
    ///
    /// Returns the queue slot, which the caller stores in the token so the drained list can be
    /// moved back onto it.
    pub(crate) fn inline(&mut self, src: &str) -> usize {
        self.inline_queue.push(InlineEntry {
            src: src.to_string(),
            tokens: Vec::new(),
        });
        self.inline_queue.len() - 1
    }

    /// `this.inlineQueue.at(-1)!.src = text`: rewrite the most recent queued source.
    pub(crate) fn rewrite_last_inline(&mut self, src: &str) {
        if let Some(last) = self.inline_queue.last_mut() {
            last.src = src.to_string();
        }
    }

    /// `this.inlineQueue.pop()`: drop the most recent entry, whose source was merged away.
    pub(crate) fn pop_inline(&mut self) {
        self.inline_queue.pop();
    }

    /// Move each drained queue list onto the token that owns its slot.
    fn assign_inline(&mut self, tokens: &mut [Token]) {
        for token in tokens.iter_mut() {
            match token {
                Token::Heading(heading) => {
                    heading.tokens = self.take_inline(heading.inline_slot);
                }
                Token::Paragraph(paragraph) => {
                    paragraph.tokens = self.take_inline(paragraph.inline_slot);
                }
                Token::Text(text) => {
                    if let Some(slot) = text.inline_slot {
                        text.tokens = Some(self.take_inline(slot));
                    }
                }
                Token::Table(table) => {
                    for cell in &mut table.header {
                        cell.tokens = self.take_inline(cell.inline_slot);
                    }
                    for row in &mut table.rows {
                        for cell in row {
                            cell.tokens = self.take_inline(cell.inline_slot);
                        }
                    }
                }
                Token::Blockquote(blockquote) => self.assign_inline(&mut blockquote.tokens),
                Token::List(list) => self.assign_inline(&mut list.items),
                Token::ListItem(item) => self.assign_inline(&mut item.tokens),
                _ => {}
            }
        }
    }

    /// Take a slot's drained token list; a slot is claimed once.
    fn take_inline(&mut self, slot: usize) -> Vec<Token> {
        match self.inline_queue.get_mut(slot) {
            Some(entry) => std::mem::take(&mut entry.tokens),
            None => Vec::new(),
        }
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
                src = advance(src, consumed);
                tokens.push(token);
                continue;
            }

            // newline
            if let Some(token) = self.space(src) {
                let raw = token.raw().to_string();
                src = advance(src, raw.len());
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
                src = advance(src, raw.len());
                // An indented code block cannot interrupt a paragraph.
                if let Some(text_of_last) = merge_into_block_text(tokens, &raw, &text) {
                    self.rewrite_last_inline(&text_of_last);
                } else {
                    tokens.push(token);
                }
                continue;
            }

            // fences
            if let Some(token) = self.fences(src) {
                src = advance(src, token.raw().len());
                tokens.push(token);
                continue;
            }

            // heading
            if let Some(token) = self.heading(src) {
                src = advance(src, token.raw().len());
                tokens.push(token);
                continue;
            }

            // hr
            if let Some(token) = self.hr(src) {
                src = advance(src, token.raw().len());
                tokens.push(token);
                continue;
            }

            // blockquote
            if let Some(token) = self.blockquote(src) {
                src = advance(src, token.raw().len());
                tokens.push(token);
                continue;
            }

            // list
            if let Some(token) = self.list(src) {
                src = advance(src, token.raw().len());
                tokens.push(token);
                continue;
            }

            // html
            if let Some(token) = self.html(src) {
                src = advance(src, token.raw().len());
                tokens.push(token);
                continue;
            }

            // def
            if let Some(token) = self.def(src) {
                let raw = token.raw().to_string();
                src = advance(src, raw.len());
                if let Some(text_of_last) = merge_into_block_text(tokens, &raw, &raw) {
                    self.rewrite_last_inline(&text_of_last);
                } else {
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
                continue;
            }

            // table (gfm)
            if let Some(token) = self.table(src) {
                src = advance(src, token.raw().len());
                tokens.push(token);
                continue;
            }

            // lheading
            if let Some(token) = self.lheading(src) {
                src = advance(src, token.raw().len());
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
                if last_paragraph_clipped && matches!(tokens.last(), Some(Token::Paragraph(_))) {
                    let merged = merge_into_block_text(tokens, &raw, &text).unwrap_or(text);
                    self.pop_inline();
                    self.rewrite_last_inline(&merged);
                } else {
                    tokens.push(token);
                }
                last_paragraph_clipped = cut_src.len() != src.len();
                src = advance(src, raw.len());
                continue;
            }

            // text
            if let Some(token) = self.text(src) {
                let raw = token.raw().to_string();
                let text = match &token {
                    Token::Text(text) => text.text.clone(),
                    _ => unreachable!("text returns a text token"),
                };
                src = advance(src, raw.len());
                if matches!(tokens.last(), Some(Token::Text(_))) {
                    let merged = merge_into_block_text(tokens, &raw, &text).unwrap_or(text);
                    self.pop_inline();
                    self.rewrite_last_inline(&merged);
                } else {
                    tokens.push(token);
                }
                continue;
            }

            break;
        }

        self.state.top = true;
    }

    /// The first token an extension produces at the start of `src`, in reverse registration order
    /// as marked's `unshift` leaves the list.
    pub(crate) fn extension_token(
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
    /// Whether any registered extension could match inline source.
    pub(crate) fn has_inline_extensions(&self) -> bool {
        self.extensions
            .iter()
            .any(|extension| extension.level() == ExtensionLevel::Inline)
    }

    pub(crate) fn extension_start(&self, src: &str, level: ExtensionLevel) -> Option<usize> {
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

/// Append a code block or definition to the paragraph or text token before it, as marked does,
/// and return the merged text so the caller can rewrite the queued source.
fn merge_into_block_text(tokens: &mut [Token], raw: &str, text: &str) -> Option<String> {
    match tokens.last_mut() {
        Some(Token::Paragraph(last)) => {
            if !last.raw.ends_with('\n') {
                last.raw.push('\n');
            }
            last.raw.push_str(raw);
            last.text.push('\n');
            last.text.push_str(text);
            Some(last.text.clone())
        }
        Some(Token::Text(last)) => {
            if !last.raw.ends_with('\n') {
                last.raw.push('\n');
            }
            last.raw.push_str(raw);
            last.text.push('\n');
            last.text.push_str(text);
            Some(last.text.clone())
        }
        _ => None,
    }
}

/// `src.substring(len)`: JS clamps an over-long length instead of failing, and a blockquote's raw
/// can be one newline longer than the source it was cut from.
fn advance(src: &str, len: usize) -> &str {
    src.get(len..).unwrap_or("")
}

/// `other.carriageReturn = /\r\n|\r/g` → `'\n'`.
fn normalize_newlines(src: &str) -> std::borrow::Cow<'_, str> {
    // Most sources have no carriage return at all, and a copy of the whole document per lex is real
    // money on a streamed message.
    if !src.as_bytes().contains(&b'\r') {
        return std::borrow::Cow::Borrowed(src);
    }
    std::borrow::Cow::Owned(src.replace("\r\n", "\n").replace('\r', "\n"))
}

/// Tokenize a document with marked's default GFM grammar and no extensions.
pub fn lex(src: &str) -> TokenTree {
    Lexer::new(Options::default(), Overrides::default(), &[]).lex(src)
}
