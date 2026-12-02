// The token tree: one tagged enum for every token marked emits, block and inline.
//
// Field names and nullability mirror the JS objects exactly, because the TUI walks these tokens by
// field and the oracle fixture compares them key for key. A field that marked always writes is
// `T`; a field it writes as `null` is `Option<T>`; a field it omits entirely is
// `Option<T>` documented as "omitted".

/// A block-level token in a document, or an inline token inside one.
///
/// `Space`, `Hr` and `Br` carry only `raw`; that is all marked gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// Whitespace between blocks: one or more blank lines.
    Space(Space),
    /// An indented or fenced code block. `code_block_style` is set for indented code only.
    Code(Code),
    /// An ATX or setext heading.
    Heading(Heading),
    /// A thematic break.
    Hr(Hr),
    /// A blockquote, holding its own block tokens.
    Blockquote(Blockquote),
    /// An ordered or unordered list.
    List(List),
    /// One item of a `List`.
    ListItem(ListItem),
    /// A block HTML token (`block: true`) or an inline one (`block: false`).
    Html(Html),
    /// A top-level paragraph.
    Paragraph(Paragraph),
    /// Text: a block inside a non-top-level container, or inline text.
    Text(Text),
    /// A link reference definition.
    Def(Def),
    /// A GFM table.
    Table(Table),
    /// A task list checkbox.
    Checkbox(Checkbox),
    /// An escaped ASCII punctuation character.
    Escape(Escape),
    /// A link: inline, reference, autolink, or GFM bare URL.
    Link(Link),
    /// An image. Same shape as a link; `text` is the alt text.
    Image(Image),
    /// Strong emphasis.
    Strong(Delimited),
    /// Emphasis.
    Em(Delimited),
    /// A code span.
    Codespan(Codespan),
    /// A hard line break.
    Br(Br),
    /// Strikethrough.
    Del(Delimited),
    /// A token produced by a registered extension (`latex`, `latexBlock` in the TUI wiring).
    Extension(Extension),
}

/// A token tree plus the link definitions found anywhere in the document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenTree {
    pub tokens: Vec<Token>,
    /// Definition tag (lowercased, whitespace-collapsed) to its target, in first-definition order.
    pub links: Vec<(String, LinkTarget)>,
}

impl TokenTree {
    pub fn new() -> Self {
        Self::default()
    }

    /// The target of a definition, matched the way marked matches `links[tag]`.
    pub fn link(&self, tag: &str) -> Option<&LinkTarget> {
        self.links
            .iter()
            .find(|(name, _)| name == tag)
            .map(|(_, target)| target)
    }

    /// Record a definition unless one with the same tag was seen first, as marked does.
    pub(crate) fn insert_link(&mut self, tag: String, target: LinkTarget) {
        if self.link(&tag).is_none() {
            self.links.push((tag, target));
        }
    }
}

/// Where a reference link points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkTarget {
    pub href: String,
    /// Omitted when the definition had no title.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    pub raw: String,
    /// The info string, trimmed; empty when there is none. Fenced blocks only.
    pub lang: Option<String>,
    /// `"indented"` for an indented code block; omitted for fences.
    pub code_block_style: Option<CodeBlockStyle>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeBlockStyle {
    Indented,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub raw: String,
    pub depth: u8,
    pub text: String,
    pub tokens: Vec<Token>,
    /// The inline queue slot this heading's content is scanned from. Lexer bookkeeping, not part
    /// of the tree marked exposes.
    pub(crate) inline_slot: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hr {
    pub raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blockquote {
    pub raw: String,
    pub tokens: Vec<Token>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct List {
    pub raw: String,
    pub ordered: bool,
    /// The first ordinal of an ordered list; omitted for unordered lists, where marked writes `""`.
    pub start: Option<u64>,
    pub loose: bool,
    pub items: Vec<Token>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub raw: String,
    pub task: bool,
    pub loose: bool,
    pub text: String,
    pub tokens: Vec<Token>,
    /// Omitted unless the item is a task item.
    pub checked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Html {
    pub raw: String,
    /// Present on inline HTML tokens only: whether the token sits inside `<a>`.
    pub in_link: Option<bool>,
    /// Present on inline HTML tokens only: whether the token sits inside a raw block.
    pub in_raw_block: Option<bool>,
    pub block: bool,
    /// Block tokens only: whether the block is `<pre>`, `<script>` or `<style>`.
    pub pre: Option<bool>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paragraph {
    pub raw: String,
    pub text: String,
    pub tokens: Vec<Token>,
    /// The inline queue slot, as on [`Heading`].
    pub(crate) inline_slot: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub raw: String,
    pub text: String,
    /// Inline text only: whether it was scanned inside a raw HTML block.
    pub escaped: Option<bool>,
    /// Omitted on inline text picked up by the reflink fallback or inside an autolink.
    pub tokens: Option<Vec<Token>>,
    /// The inline queue slot; only a block-level text token has one, since an inline text token is
    /// scanned as part of its parent's run.
    pub(crate) inline_slot: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    pub tag: String,
    pub raw: String,
    pub href: String,
    /// Omitted when the definition had no title.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table {
    pub raw: String,
    pub header: Vec<TableCell>,
    pub align: Vec<Option<Align>>,
    pub rows: Vec<Vec<TableCell>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableCell {
    pub text: String,
    pub tokens: Vec<Token>,
    pub header: bool,
    pub align: Option<Align>,
    /// The inline queue slot, as on [`Heading`].
    pub(crate) inline_slot: usize,
}

/// Column alignment from the delimiter row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkbox {
    pub raw: String,
    pub checked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Escape {
    pub raw: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    pub raw: String,
    pub title: Title,
    pub text: String,
    pub href: String,
    pub tokens: Vec<Token>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub raw: String,
    pub title: Title,
    pub text: String,
    pub href: String,
    pub tokens: Vec<Token>,
}

/// A link's `title`, which marked writes three different ways.
///
/// A link built from `[…](…)` or a reference writes `title` always, as `null` when there was none.
/// An autolink or a bare URL is a different object literal that has no `title` key at all, and the
/// renderer distinguishes the two, so the port does too.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Title {
    /// No `title` key: autolinks and bare URLs.
    #[default]
    Omitted,
    /// `title: null`: a link that could have had a title but did not.
    Null,
    /// A title.
    Text(String),
}

impl Title {
    /// The title text, when there is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Title::Text(text) => Some(text),
            Title::Omitted | Title::Null => None,
        }
    }
}

/// An `em`, `strong` or `del` token: a delimiter pair around inline tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delimited {
    pub raw: String,
    pub text: String,
    pub tokens: Vec<Token>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Codespan {
    pub raw: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Br {
    pub raw: String,
}

/// A token produced by a registered extension. The TUI registers `latex` and `latexBlock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extension {
    /// The extension name, which is the token `type`.
    pub name: String,
    pub raw: String,
    pub text: String,
    /// Omitted unless the extension marked the token as still streaming.
    pub pending: Option<bool>,
}

impl Token {
    /// The token `type` string marked writes, and the TUI switches on.
    pub fn type_name(&self) -> &str {
        match self {
            Token::Space(_) => "space",
            Token::Code(_) => "code",
            Token::Heading(_) => "heading",
            Token::Hr(_) => "hr",
            Token::Blockquote(_) => "blockquote",
            Token::List(_) => "list",
            Token::ListItem(_) => "list_item",
            Token::Html(_) => "html",
            Token::Paragraph(_) => "paragraph",
            Token::Text(_) => "text",
            Token::Def(_) => "def",
            Token::Table(_) => "table",
            Token::Checkbox(_) => "checkbox",
            Token::Escape(_) => "escape",
            Token::Link(_) => "link",
            Token::Image(_) => "image",
            Token::Strong(_) => "strong",
            Token::Em(_) => "em",
            Token::Codespan(_) => "codespan",
            Token::Br(_) => "br",
            Token::Del(_) => "del",
            Token::Extension(extension) => &extension.name,
        }
    }

    /// The source text this token was scanned from; `""` for tokens that carry none.
    pub fn raw(&self) -> &str {
        match self {
            Token::Space(token) => &token.raw,
            Token::Code(token) => &token.raw,
            Token::Heading(token) => &token.raw,
            Token::Hr(token) => &token.raw,
            Token::Blockquote(token) => &token.raw,
            Token::List(token) => &token.raw,
            Token::ListItem(token) => &token.raw,
            Token::Html(token) => &token.raw,
            Token::Paragraph(token) => &token.raw,
            Token::Text(token) => &token.raw,
            Token::Def(token) => &token.raw,
            Token::Table(token) => &token.raw,
            Token::Checkbox(token) => &token.raw,
            Token::Escape(token) => &token.raw,
            Token::Link(token) => &token.raw,
            Token::Image(token) => &token.raw,
            Token::Strong(token) => &token.raw,
            Token::Em(token) => &token.raw,
            Token::Codespan(token) => &token.raw,
            Token::Br(token) => &token.raw,
            Token::Del(token) => &token.raw,
            Token::Extension(token) => &token.raw,
        }
    }

    /// The `raw` source string, for the lexer's post-processing (a trailing newline is moved onto
    /// the previous token, an indented code block is appended to the paragraph before it).
    pub(crate) fn raw_mut(&mut self) -> &mut String {
        match self {
            Token::Space(token) => &mut token.raw,
            Token::Code(token) => &mut token.raw,
            Token::Heading(token) => &mut token.raw,
            Token::Hr(token) => &mut token.raw,
            Token::Blockquote(token) => &mut token.raw,
            Token::List(token) => &mut token.raw,
            Token::ListItem(token) => &mut token.raw,
            Token::Html(token) => &mut token.raw,
            Token::Paragraph(token) => &mut token.raw,
            Token::Text(token) => &mut token.raw,
            Token::Def(token) => &mut token.raw,
            Token::Table(token) => &mut token.raw,
            Token::Checkbox(token) => &mut token.raw,
            Token::Escape(token) => &mut token.raw,
            Token::Link(token) => &mut token.raw,
            Token::Image(token) => &mut token.raw,
            Token::Strong(token) | Token::Em(token) | Token::Del(token) => &mut token.raw,
            Token::Codespan(token) => &mut token.raw,
            Token::Br(token) => &mut token.raw,
            Token::Extension(token) => &mut token.raw,
        }
    }

    /// Child tokens, in the order marked nests them.
    pub fn children(&self) -> &[Token] {
        match self {
            Token::Heading(token) => &token.tokens,
            Token::Blockquote(token) => &token.tokens,
            Token::List(token) => &token.items,
            Token::ListItem(token) => &token.tokens,
            Token::Paragraph(token) => &token.tokens,
            Token::Text(token) => token.tokens.as_deref().unwrap_or(&[]),
            Token::Link(token) => &token.tokens,
            Token::Image(token) => &token.tokens,
            Token::Strong(token) | Token::Em(token) | Token::Del(token) => &token.tokens,
            _ => &[],
        }
    }
}
