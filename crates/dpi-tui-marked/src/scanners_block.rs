// Block-level scanners, one function per rule marked writes as `rules.block.*`.
//
// Every function takes the remaining source and returns the matched source range, or `None`. They
// mirror the original regexes clause by clause; where a regex uses a lookaround or a
// backreference the comment says which, because Rust's `regex` crate cannot express it and the
// hand-written scanner is the only correct option.
//
// Scanners return byte offsets: they slice `&str`, and the characters they inspect for structure
// (`\n`, spaces, `#`, `-`, `<`, `>` …) are ASCII, which never appears inside a multibyte UTF-8
// sequence. Questions that involve the JS `\s` class are asked of `chars()`, because that class
// contains non-ASCII characters.

use crate::chars::is_space;

/// The HTML block tag names from `rules.ts`'s `_tag`, shared by the html and paragraph rules.
pub(crate) const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "base",
    "basefont",
    "blockquote",
    "body",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dialog",
    "dir",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hr",
    "html",
    "iframe",
    "legend",
    "li",
    "link",
    "main",
    "menu",
    "menuitem",
    "meta",
    "nav",
    "noframes",
    "ol",
    "optgroup",
    "option",
    "p",
    "param",
    "search",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
];

/// The leading spaces of a line, at most three, as the `^ {0,3}` prefixes require.
///
/// Returns `None` when the line starts with four or more spaces, which no `^ {0,3}` rule matches.
pub(crate) fn leading_up_to_three(src: &str) -> Option<usize> {
    let mut count = 0;
    while src.as_bytes().get(count) == Some(&b' ') {
        count += 1;
        if count > 3 {
            return None;
        }
    }
    Some(count)
}

/// Whether the string starts with `prefix`, ignoring ASCII case.
fn starts_with_ignore_ascii_case(src: &str, prefix: &str) -> bool {
    src.len() >= prefix.len()
        && src.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// The end of a run of `byte` starting at `start`.
fn run_end(src: &str, start: usize, byte: u8) -> usize {
    let mut end = start;
    while src.as_bytes().get(end) == Some(&byte) {
        end += 1;
    }
    end
}

/// `newline`: `^(?:[ \t]*(?:\n|$))+`, one or more blank-line terminators.
///
/// The `$` branch fires only at the true end of the source, as JS's end anchor does when the last
/// character is not a newline.
pub(crate) fn newline(src: &str) -> Option<usize> {
    let mut index = 0;
    let mut matched = false;
    loop {
        let line_start = index;
        while matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
            index += 1;
        }
        if src.as_bytes().get(index) == Some(&b'\n') {
            index += 1;
            matched = true;
            continue;
        }
        if index == src.len() {
            matched = true;
        } else {
            // Not a blank line: the run ends before the spaces that started this attempt.
            index = line_start;
        }
        break;
    }
    if matched && index > 0 {
        Some(index)
    } else {
        None
    }
}

/// The end of an indented-code indent at `start`: exactly four spaces, or up to three then a tab.
fn indent_code(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut spaces = 0;
    while spaces < 4 && bytes.get(start + spaces) == Some(&b' ') {
        spaces += 1;
    }
    if spaces == 4 {
        return Some(start + 4);
    }
    // ` {0,3}\t`: the tab comes after at most three of the spaces just counted.
    for after in 0..=spaces {
        if bytes.get(start + after) == Some(&b'\t') {
            return Some(start + after + 1);
        }
    }
    None
}

/// `code`: `^((?: {4}| {0,3}\t)[^\n]+(?:\n(?:[ \t]*(?:\n|$))*)?)+`, an indented code block.
pub(crate) fn code(src: &str) -> Option<usize> {
    let mut index = 0;
    let mut matched = false;
    while let Some(text_start) = indent_code(src, index) {
        let mut line_end = text_start;
        while line_end < src.len() && src.as_bytes()[line_end] != b'\n' {
            line_end += 1;
        }
        // `[^\n]+`: at least one non-newline character after the indent.
        if line_end == text_start {
            break;
        }
        matched = true;
        index = line_end;
        if line_end == src.len() {
            break;
        }
        // `(?:\n(?:[ \t]*(?:\n|$))*)?`: the newline and the blank lines after it.
        let mut scan = line_end + 1;
        loop {
            let line_start = scan;
            while matches!(src.as_bytes().get(scan), Some(b' ') | Some(b'\t')) {
                scan += 1;
            }
            if src.as_bytes().get(scan) == Some(&b'\n') {
                scan += 1;
                continue;
            }
            if scan == src.len() {
                break;
            }
            scan = line_start;
            break;
        }
        index = scan;
    }
    if matched { Some(index) } else { None }
}

/// `fences`: a fenced code block.
///
/// `^ {0,3}(`{3,}(?=[^`\n]*(?:\n|$))|~{3,})([^\n]*)(?:\n|$)(?:|([\s\S]*?)(?:\n|$))(?: {0,3}\1[~`]* *(?=\n|$)|$)`
///
/// The closing fence is a backreference to the opening run, so the closing run must start with the
/// same character and be at least as long.
pub(crate) struct Fence<'a> {
    pub end: usize,
    /// The info string between the opening fence and the line end, untrimmed.
    pub info: &'a str,
    /// The body, `None` when the opening line ended the source.
    pub body: Option<&'a str>,
}

pub(crate) fn fences(src: &str) -> Option<Fence<'_>> {
    let indent = leading_up_to_three(src)?;
    let fence_char = match src.as_bytes().get(indent) {
        Some(b'`') => b'`',
        Some(b'~') => b'~',
        _ => return None,
    };
    let fence_end = run_end(src, indent, fence_char);
    let fence_len = fence_end - indent;
    if fence_len < 3 {
        return None;
    }

    // `(?=[^`\n]*(?:\n|$))`: the rest of the opening line holds no backtick.
    let line_end = src[fence_end..]
        .find('\n')
        .map_or(src.len(), |offset| fence_end + offset);
    let info = &src[fence_end..line_end];
    if fence_char == b'`' && info.contains('`') {
        return None;
    }
    if line_end == src.len() {
        return Some(Fence {
            end: line_end,
            info,
            body: None,
        });
    }
    let body_start = line_end + 1;

    // `(?:|([\s\S]*?)(?:\n|$))`: the lazy body ends at the newline in front of the first closing
    // fence; without one the `$` alternative makes the whole rest of the source the body.
    let mut scan = body_start;
    loop {
        if let Some(close) = closing_fence(src, scan, fence_char, fence_len) {
            // The body ends before the newline that precedes the closing fence; when the fence
            // starts the body, the regex takes its empty alternative and there is no body.
            return Some(Fence {
                end: close,
                info,
                body: if scan > body_start {
                    Some(&src[body_start..scan - 1])
                } else {
                    None
                },
            });
        }
        match src[scan..].find('\n') {
            Some(offset) => scan += offset + 1,
            None => break,
        }
    }
    // Unterminated: the body runs to the end, less the final newline the `(?:\n|$)` consumed.
    let body = &src[body_start..];
    Some(Fence {
        end: src.len(),
        info,
        body: Some(body.strip_suffix('\n').unwrap_or(body)),
    })
}

/// The end of a line that closes a fence of `fence_char` with at least `fence_len` characters,
/// ` {0,3}\1[~`]* *(?=\n|$)`.
fn closing_fence(src: &str, scan: usize, fence_char: u8, fence_len: usize) -> Option<usize> {
    let indent = leading_up_to_three(&src[scan..])?;
    let run = run_end(src, scan + indent, fence_char);
    if run - (scan + indent) < fence_len {
        return None;
    }
    // `[~`]* *`: fence characters first, then spaces, not any mixture of the two.
    let mut index = run;
    while matches!(src.as_bytes().get(index), Some(b'~') | Some(b'`')) {
        index += 1;
    }
    while src.as_bytes().get(index) == Some(&b' ') {
        index += 1;
    }
    if index == src.len() || src.as_bytes().get(index) == Some(&b'\n') {
        Some(index)
    } else {
        None
    }
}

/// `hr`: `^ {0,3}((?:-[\t ]*){3,}|(?:_[ \t]*){3,}|(?:\*[ \t]*){3,})(?:\n+|$)`.
pub(crate) fn hr(src: &str) -> Option<usize> {
    let indent = leading_up_to_three(src)?;
    let marker = match src.as_bytes().get(indent) {
        Some(&byte @ (b'-' | b'_' | b'*')) => byte,
        _ => return None,
    };
    let mut index = indent;
    let mut count = 0;
    loop {
        if src.as_bytes().get(index) != Some(&marker) {
            break;
        }
        index += 1;
        count += 1;
        while matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
            index += 1;
        }
    }
    if count < 3 {
        return None;
    }
    let after_markers = index;
    index = run_end(src, index, b'\n');
    if index > after_markers || index == src.len() {
        Some(index)
    } else {
        None
    }
}

/// `heading`: `^ {0,3}(#{1,6})(?=\s|$)(.*)(?:\n+|$)`, an ATX heading.
pub(crate) struct AtxHeading<'a> {
    pub end: usize,
    /// The hashes, so their count is the depth.
    pub hashes: usize,
    /// Everything after the hashes on the same line, untrimmed.
    pub text: &'a str,
}

pub(crate) fn heading(src: &str) -> Option<AtxHeading<'_>> {
    let indent = leading_up_to_three(src)?;
    let hash_end = run_end(src, indent, b'#');
    let hashes = hash_end - indent;
    if hashes == 0 || hashes > 6 {
        return None;
    }
    // `(?=\s|$)`: whitespace, a newline, or the end of the source.
    match src.as_bytes().get(hash_end) {
        None | Some(b' ') | Some(b'\t') | Some(b'\n') => {}
        _ => return None,
    }
    let line_end = src[hash_end..]
        .find('\n')
        .map_or(src.len(), |offset| hash_end + offset);
    Some(AtxHeading {
        end: run_end(src, line_end, b'\n'),
        hashes,
        text: &src[hash_end..line_end],
    })
}

/// `lheading`: a setext heading, from the GFM variant.
///
/// `^(?!I)((?:.|\n(?!\s*?\n|I))+?)\n {0,3}(=+|-+) *(?:\n+|$)` where `I` is the interrupter set.
///
/// The lookaheads and the lazy quantifier are why this is written out: consume non-newline
/// characters, stop at the first newline whose next line is an underline, and fail if a newline
/// crossed before that starts a blank line or an interrupter.
pub(crate) struct Setext<'a> {
    pub end: usize,
    pub text: &'a str,
    /// `'='` for a level-one heading, `'-'` for level two.
    pub level: char,
}

pub(crate) fn lheading(src: &str, gfm: bool) -> Option<Setext<'_>> {
    if interrupts_lheading(src, gfm) {
        return None;
    }
    let mut text_end = None;
    let mut index = 0;
    while index < src.len() {
        let ch = src[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        if ch == '\n' {
            if underline_at(&src[index + 1..]).is_some() {
                text_end = Some(index);
                break;
            }
            index += 1;
            let next = &src[index..];
            if blank_line_at(next) || interrupts_lheading(next, gfm) {
                return None;
            }
            continue;
        }
        index += ch.len_utf8();
    }
    let text_end = text_end?;
    if text_end == 0 {
        return None;
    }
    let (underline_len, level) = underline_at(&src[text_end + 1..])?;
    Some(Setext {
        end: text_end + 1 + underline_len,
        text: &src[..text_end],
        level,
    })
}

/// `\s*?\n` at the start of `src`: the next line is blank.
///
/// `\s` includes the newline itself, so the lazy run may be empty and the newline right here is
/// what matches; anything that is not whitespace means the line has content.
fn blank_line_at(src: &str) -> bool {
    for ch in src.chars() {
        if ch == '\n' {
            return true;
        }
        if !is_space(ch) {
            return false;
        }
    }
    false
}

/// ` {0,3}(=+|-+) *(?:\n+|$)` at the start of `src`: its length and level.
fn underline_at(src: &str) -> Option<(usize, char)> {
    let indent = leading_up_to_three(src)?;
    let marker = match src.as_bytes().get(indent) {
        Some(b'=') => '=',
        Some(b'-') => '-',
        _ => return None,
    };
    let mut index = run_end(src, indent, marker as u8);
    while matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
        index += 1;
    }
    let after_spaces = index;
    index = run_end(src, index, b'\n');
    if index == after_spaces && index != src.len() {
        return None;
    }
    Some((index, marker))
}

/// Whether `src` starts with a construct that interrupts a setext heading candidate: `bull `,
/// `blockCode`, `fences`, `blockquote`, `heading`, `html`, and (GFM) `table`.
fn interrupts_lheading(src: &str, gfm: bool) -> bool {
    if indent_code(src, 0).is_some() {
        return true;
    }
    let Some(indent) = leading_up_to_three(src) else {
        return false;
    };
    let rest = &src[indent..];
    if let Some(bullet_end) = bullet_marker(rest)
        && rest.as_bytes().get(bullet_end) == Some(&b' ')
    {
        return true;
    }
    if rest.starts_with("```") || rest.starts_with("~~~") || rest.starts_with('>') {
        return true;
    }
    if atx_heading_start(rest) {
        return true;
    }
    // `html`: ` {0,3}<[^\n>]+>\n`, one line holding a single tag and nothing after it.
    if one_line_tag(rest) {
        return true;
    }
    gfm && table_delimiter_line(rest)
}

/// `<[^\n>]+>\n` at the start of `src`: a line that is one tag and nothing else.
fn one_line_tag(src: &str) -> bool {
    let Some(after_angle) = src.strip_prefix('<') else {
        return false;
    };
    let Some(close) = after_angle.find(['>', '\n']) else {
        return false;
    };
    close > 0
        && after_angle.as_bytes()[close] == b'>'
        && after_angle.as_bytes().get(close + 1) == Some(&b'\n')
}

/// ` {0,3}#{1,6}(?:\s|$)`: an ATX heading start, as the interrupter patterns spell it.
fn atx_heading_start(src: &str) -> bool {
    let Some(indent) = leading_up_to_three(src) else {
        return false;
    };
    let hashes = run_end(src, indent, b'#') - indent;
    if hashes == 0 || hashes > 6 {
        return false;
    }
    matches!(
        src.as_bytes().get(indent + hashes),
        None | Some(b' ') | Some(b'\t') | Some(b'\n')
    )
}

/// The GFM `table` interrupter: ` {0,3}\|?(?:[:\- ]*\|)+[:\- ]*\n`.
fn table_delimiter_line(src: &str) -> bool {
    let Some(indent) = leading_up_to_three(src) else {
        return false;
    };
    let bytes = src.as_bytes();
    let mut index = indent;
    if bytes.get(index) == Some(&b'|') {
        index += 1;
    }
    let mut groups = 0;
    loop {
        let start = index;
        while matches!(bytes.get(index), Some(b':') | Some(b'-') | Some(b' ')) {
            index += 1;
        }
        if bytes.get(index) != Some(&b'|') {
            index = start;
            break;
        }
        index += 1;
        groups += 1;
    }
    if groups == 0 {
        return false;
    }
    while matches!(bytes.get(index), Some(b':') | Some(b'-') | Some(b' ')) {
        index += 1;
    }
    bytes.get(index) == Some(&b'\n')
}

/// A list bullet at the start of `rest`: `[*+-]` or `\d{1,9}[.)]`. Returns the index after it.
pub(crate) fn bullet_marker(rest: &str) -> Option<usize> {
    match rest.as_bytes().first() {
        Some(b'*') | Some(b'+') | Some(b'-') => Some(1),
        Some(byte) if byte.is_ascii_digit() => {
            let mut index = 0;
            while matches!(rest.as_bytes().get(index), Some(b) if b.is_ascii_digit()) {
                index += 1;
                if index > 9 {
                    return None;
                }
            }
            match rest.as_bytes().get(index) {
                Some(b'.') | Some(b')') => Some(index + 1),
                _ => None,
            }
        }
        _ => None,
    }
}

/// `table`: a GFM table: header row, delimiter row, optional body rows.
///
/// `^ *([^\n ].*)\n {0,3}((?:\| *)?:?-+:? *(?:\| *:?-+:? *)*(?:\| *)?)(?:\n((?:(?!X).*(?:\n|$))*)\n*|$)`
///
/// `X` is the set of line starts that end the body (` *\n`, hr, heading, blockquote, code, fences,
/// list, html); it is a per-line negative lookahead, hand-written as [`table_body_row_stops`].
pub(crate) struct TableBlock<'a> {
    pub end: usize,
    pub header: &'a str,
    pub delimiter: &'a str,
    pub body: Option<&'a str>,
}

pub(crate) fn table(src: &str) -> Option<TableBlock<'_>> {
    let mut header_start = 0;
    while src.as_bytes().get(header_start) == Some(&b' ') {
        header_start += 1;
    }
    let header_line_end = src[header_start..]
        .find('\n')
        .map_or(src.len(), |offset| header_start + offset);
    // `[^\n ]` then `.*`, and the pattern needs the newline after the header.
    if header_line_end == header_start
        || header_line_end == src.len()
        || src.as_bytes()[header_start] == b' '
    {
        return None;
    }
    let header = &src[header_start..header_line_end];

    let delimiter_start = header_line_end + 1;
    let indent = leading_up_to_three(&src[delimiter_start..])?;
    let mut delimiter_end = delimiter_start + indent;
    let delimiter_start = delimiter_end;
    if !consume_table_delimiter(src, &mut delimiter_end) {
        return None;
    }
    let delimiter = &src[delimiter_start..delimiter_end];

    if src.as_bytes().get(delimiter_end) != Some(&b'\n') {
        if delimiter_end != src.len() {
            return None;
        }
        return Some(TableBlock {
            end: delimiter_end,
            header,
            delimiter,
            body: None,
        });
    }

    let body_start = delimiter_end + 1;
    let mut scan = body_start;
    while scan < src.len() {
        if src.as_bytes()[scan] == b'\n' || table_body_row_stops(&src[scan..]) {
            break;
        }
        scan = src[scan..]
            .find('\n')
            .map_or(src.len(), |offset| scan + offset);
        if scan == src.len() {
            break;
        }
        scan += 1;
    }
    let body = if scan > body_start {
        Some(&src[body_start..scan])
    } else {
        None
    };
    Some(TableBlock {
        end: run_end(src, scan, b'\n'),
        header,
        delimiter,
        body,
    })
}

/// `(?:\| *)?:?-+:? *(?:\| *:?-+:? *)*(?:\| *)?`: a table delimiter row.
fn consume_table_delimiter(src: &str, index: &mut usize) -> bool {
    let start = *index;
    let bytes = src.as_bytes();
    if bytes.get(*index) == Some(&b'|') {
        *index += 1;
        while bytes.get(*index) == Some(&b' ') {
            *index += 1;
        }
    }
    let mut cells = 0;
    loop {
        let cell_start = *index;
        if bytes.get(*index) == Some(&b':') {
            *index += 1;
        }
        let dashes = *index;
        while bytes.get(*index) == Some(&b'-') {
            *index += 1;
        }
        if *index == dashes {
            *index = cell_start;
            break;
        }
        if bytes.get(*index) == Some(&b':') {
            *index += 1;
        }
        cells += 1;
        while bytes.get(*index) == Some(&b' ') {
            *index += 1;
        }
        if bytes.get(*index) != Some(&b'|') {
            break;
        }
        *index += 1;
        while bytes.get(*index) == Some(&b' ') {
            *index += 1;
        }
    }
    if cells == 0 {
        *index = start;
        return false;
    }
    true
}

/// Whether a table body line stops the table: the negative lookahead `(?! *\n|hr|heading|…).*`.
fn table_body_row_stops(line: &str) -> bool {
    // ` *\n`: a line of spaces ending in a newline.
    let spaces = line.len() - line.trim_start_matches(' ').len();
    if line.as_bytes().get(spaces) == Some(&b'\n') {
        return true;
    }
    if hr(line).is_some() || atx_heading_start(line) || blockquote_start(line) {
        return true;
    }
    // The `code` alternative is `(?: {4}| {0,3}\t)[^\n]`, so an indent only stops a table row when a
    // non-newline character follows it. A line holding just a tab is therefore a *row*: marked keeps
    // consuming it into the table body. `indent_code` alone answers `Some` for a bare tab, which ended
    // the table early and split it into extra tokens.
    if let Some(text_start) = indent_code(line, 0)
        && line.as_bytes().get(text_start) != Some(&b'\n')
        && text_start < line.len()
    {
        return true;
    }
    let Some(indent) = leading_up_to_three(line) else {
        return false;
    };
    let rest = &line[indent..];
    if rest.starts_with("```") || rest.starts_with("~~~") {
        return true;
    }
    // The `list` alternative here is ` {0,3}(?:[*+-]|1[.)])[ \t]` - only a bullet or an ordered
    // marker starting at **1**. `bullet_marker` accepts any number (`2) item` included), which ended
    // the table where marked keeps the line in the body.
    if line_starts_a_table_stopping_list(rest) {
        return true;
    }
    paragraph_html_interrupts(rest)
}

/// ` {0,3}(?:[*+-]|1[.)])[ \t]`: the list form that ends a table's rows.
fn line_starts_a_table_stopping_list(rest: &str) -> bool {
    match rest.as_bytes().first() {
        Some(b'*') | Some(b'+') | Some(b'-') => {
            matches!(rest.as_bytes().get(1), Some(b' ') | Some(b'\t'))
        }
        Some(b'1') => {
            matches!(rest.as_bytes().get(1), Some(b'.') | Some(b')'))
                && matches!(rest.as_bytes().get(2), Some(b' ') | Some(b'\t'))
        }
        _ => false,
    }
}

/// ` {0,3}>`: a blockquote start.
fn blockquote_start(src: &str) -> bool {
    leading_up_to_three(src).is_some_and(|indent| src.as_bytes().get(indent) == Some(&b'>'))
}

/// The paragraph interrupter `html`: `</?(?:tag)(?: +|\n|/?>)|<(?:script|pre|style|textarea|!--)`.
fn paragraph_html_interrupts(rest: &str) -> bool {
    let Some(after_angle) = rest.strip_prefix('<') else {
        return false;
    };
    if after_angle.starts_with("!--")
        || after_angle.starts_with("script")
        || after_angle.starts_with("pre")
        || after_angle.starts_with("style")
        || after_angle.starts_with("textarea")
    {
        return true;
    }
    let name = after_angle.strip_prefix('/').unwrap_or(after_angle);
    let Some(tag) = block_tag(name, false) else {
        return false;
    };
    matches!(name.as_bytes().get(tag.len()), Some(b' ') | Some(b'>'))
        || name[tag.len()..].starts_with("/>")
}

/// The block tag name `name` starts with, longest first, so that `param` wins over `p`.
///
/// `ignore_case` is on for `rules.block.html`, which is compiled with the `i` flag, and off for
/// the paragraph's `html` interrupter, which is not.
fn block_tag(name: &str, ignore_case: bool) -> Option<&'static str> {
    BLOCK_TAGS
        .iter()
        .filter(|tag| {
            name.len() >= tag.len()
                && if ignore_case {
                    name.as_bytes()[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
                } else {
                    name.starts_with(**tag)
                }
        })
        .max_by_key(|tag| tag.len())
        .copied()
}

/// `html`: a block HTML token, from the eight alternatives of `rules.block.html`.
pub(crate) struct HtmlBlock {
    pub end: usize,
    /// The tag name captured by alternative (1), which is what decides `pre`.
    pub raw_tag: Option<String>,
}

pub(crate) fn html(src: &str) -> Option<HtmlBlock> {
    let indent = leading_up_to_three(src)?;
    let rest = &src[indent..];
    let after_angle = rest.strip_prefix('<')?;
    let end = html_alternative(rest, after_angle)?;
    Some(HtmlBlock {
        end: indent + end.end,
        raw_tag: end.raw_tag,
    })
}

/// The result of one HTML block alternative: where the block ends and which tag it captured.
struct HtmlEnd {
    end: usize,
    raw_tag: Option<String>,
}

fn html_alternative(rest: &str, after_angle: &str) -> Option<HtmlEnd> {
    // (1) `<(script|pre|style|textarea)[\s>][\s\S]*?(?:</\1>[^\n]*\n*|$)`.
    for tag in ["script", "pre", "style", "textarea"] {
        if !starts_with_ignore_ascii_case(after_angle, tag) {
            continue;
        }
        let after_name = &after_angle[tag.len()..];
        let delimiter_ok =
            after_name.chars().next().is_some_and(is_space) || after_name.starts_with('>');
        if !delimiter_ok {
            continue;
        }
        let raw_tag = after_angle[..tag.len()].to_string();
        let body_start = rest.len() - after_name.len();
        let closing = format!("</{}>", &after_angle[..tag.len()]);
        let end = match find_ignore_ascii_case(rest, body_start, &closing) {
            Some(start) => line_tail_end(rest, start + closing.len()),
            None => rest.len(),
        };
        return Some(HtmlEnd {
            end,
            raw_tag: Some(raw_tag),
        });
    }

    // (2) `<!--(?:-?>|[\s\S]*?(?:-->|$))[^\n]*(\n+|$)`.
    if let Some(after) = after_angle.strip_prefix("!--") {
        let comment_len = if after.starts_with('>') {
            1
        } else if after.starts_with("->") {
            2
        } else {
            after.find("-->").map_or(after.len(), |offset| offset + 3)
        };
        return Some(HtmlEnd {
            end: line_tail_end(rest, 4 + comment_len),
            raw_tag: None,
        });
    }

    // (3) `<\?[\s\S]*?(?:\?>[^\n]*\n*|$)`.
    if let Some(after) = after_angle.strip_prefix('?') {
        let close = after.find("?>").map_or(after.len(), |offset| offset + 2);
        return Some(HtmlEnd {
            end: line_tail_end(rest, 2 + close),
            raw_tag: None,
        });
    }

    // (4) `<![A-Z][\s\S]*?(?:>[^\n]*\n*|$)`; the `i` flag makes `[A-Z]` any letter.
    if let Some(after) = after_angle.strip_prefix('!')
        && after.starts_with(|ch: char| ch.is_ascii_alphabetic())
        && !after.starts_with('[')
    {
        let close = after.find('>').map_or(after.len(), |offset| offset + 1);
        return Some(HtmlEnd {
            end: line_tail_end(rest, 2 + close),
            raw_tag: None,
        });
    }

    // (5) `<!\[CDATA\[[\s\S]*?(?:\]\]>[^\n]*\n*|$)`.
    if let Some(after) = after_angle.strip_prefix("![CDATA[") {
        let close = after.find("]]>").map_or(after.len(), |offset| offset + 3);
        return Some(HtmlEnd {
            end: line_tail_end(rest, 9 + close),
            raw_tag: None,
        });
    }

    // (7) closing tag: `</(?!script|pre|style|textarea)[a-z][\w-]*\s*>(?=[ \t]*(\n|$))…`.
    if let Some(after) = after_angle.strip_prefix('/') {
        let name_len = lowercase_name_len(after);
        let excluded = matches!(&after[..name_len], "script" | "pre" | "style" | "textarea");
        if name_len > 0 && !excluded {
            let mut index = 2 + name_len;
            while matches!(rest.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
                index += 1;
            }
            if rest.as_bytes().get(index) == Some(&b'>') && line_end_after_spaces(rest, index + 1) {
                return Some(HtmlEnd {
                    end: block_tail_end(rest, index + 1),
                    raw_tag: None,
                });
            }
        }
    }

    // (6) `</?(tag)(?: +|\n|/?>)[\s\S]*?(?:(?:\n[ \t]*)+\n|$)`.
    let closing = after_angle.starts_with('/');
    let name = after_angle.strip_prefix('/').unwrap_or(after_angle);
    if let Some(tag) = block_tag(name, true) {
        let after_tag = tag.len();
        let delimiter_end = match name.as_bytes().get(after_tag) {
            Some(b' ') => {
                let mut index = after_tag;
                while name.as_bytes().get(index) == Some(&b' ') {
                    index += 1;
                }
                Some(index)
            }
            Some(b'\n') | Some(b'>') => Some(after_tag + 1),
            Some(b'/') if name.as_bytes().get(after_tag + 1) == Some(&b'>') => Some(after_tag + 2),
            _ => None,
        };
        if let Some(delimiter_end) = delimiter_end {
            let body_start = 1 + usize::from(closing) + delimiter_end;
            return Some(HtmlEnd {
                end: block_tail_end(rest, body_start),
                raw_tag: None,
            });
        }
    }

    // (7) open tag: `<([a-z][\w-]*)(?:attribute)*? */?>(?=[ \t]*(\n|$))[\s\S]*?(?:(?:\n[ \t]*)+\n|$)`.
    if let Some(open_end) = open_tag_end(after_angle)
        && line_end_after_spaces(rest, 1 + open_end)
    {
        return Some(HtmlEnd {
            end: block_tail_end(rest, 1 + open_end),
            raw_tag: None,
        });
    }

    None
}

/// `(?=[ \t]*(\n|$))` from `index`: only spaces or tabs may separate it from the line end.
fn line_end_after_spaces(src: &str, index: usize) -> bool {
    let mut index = index;
    while matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
        index += 1;
    }
    index == src.len() || src.as_bytes().get(index) == Some(&b'\n')
}

/// The byte index of `needle` in `haystack` at or after `from`, ignoring ASCII case.
fn find_ignore_ascii_case(haystack: &str, from: usize, needle: &str) -> Option<usize> {
    haystack.as_bytes()[from..]
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
        .map(|offset| from + offset)
}

/// The length of a tag name `[a-z][\w-]*` at the start of `src`, in the block rule's `i` mode. An
/// uppercase letter also starts a name there.
fn lowercase_name_len(src: &str) -> usize {
    let mut end = 0;
    for (index, ch) in src.char_indices() {
        let ok = if index == 0 {
            ch.is_ascii_alphabetic()
        } else {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
        };
        if !ok {
            break;
        }
        end = index + ch.len_utf8();
    }
    end
}

/// `<([a-z][\w-]*)(?:attribute)*? */?>`: the length of an open tag starting after the `<`.
fn open_tag_end(src: &str) -> Option<usize> {
    let name_len = lowercase_name_len(src);
    if name_len == 0 {
        return None;
    }
    let mut index = name_len;
    loop {
        let mut scan = index;
        while src.as_bytes().get(scan) == Some(&b' ') {
            scan += 1;
        }
        if src.as_bytes().get(scan) == Some(&b'>') {
            return Some(scan + 1);
        }
        if src[scan..].starts_with("/>") {
            return Some(scan + 2);
        }
        index = attribute_at(src, index)?;
    }
}

/// ` +[a-zA-Z:_][\w.:-]*(?: *= *"[^"\n]*"| *= *'[^'\n]*'| *= *[^\s"'=<>`]+)?`.
fn attribute_at(src: &str, start: usize) -> Option<usize> {
    let spaces = start;
    let mut index = start;
    while src.as_bytes().get(index) == Some(&b' ') {
        index += 1;
    }
    if index == spaces {
        return None;
    }
    match src[index..].chars().next() {
        Some(ch) if ch.is_ascii_alphabetic() || ch == ':' || ch == '_' => index += ch.len_utf8(),
        _ => return None,
    }
    while let Some(ch) = src[index..].chars().next() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-') {
            index += ch.len_utf8();
        } else {
            break;
        }
    }
    let before_equals = index;
    while src.as_bytes().get(index) == Some(&b' ') {
        index += 1;
    }
    if src.as_bytes().get(index) != Some(&b'=') {
        return Some(before_equals);
    }
    index += 1;
    while src.as_bytes().get(index) == Some(&b' ') {
        index += 1;
    }
    match src.as_bytes().get(index) {
        Some(&quote @ (b'"' | b'\'')) => {
            let mut end = index + 1;
            while end < src.len() && src.as_bytes()[end] != quote && src.as_bytes()[end] != b'\n' {
                end += 1;
            }
            if src.as_bytes().get(end) == Some(&quote) {
                Some(end + 1)
            } else {
                // The quoted alternative failed; `[^\s"'=<>`]+` still matched the quote char?
                // No: a quote cannot start the unquoted alternative, so the whole attribute fails.
                None
            }
        }
        Some(_) => {
            let mut end = index;
            while let Some(ch) = src[end..].chars().next() {
                if is_space(ch) || matches!(ch, '"' | '\'' | '=' | '<' | '>' | '`') {
                    break;
                }
                end += ch.len_utf8();
            }
            if end == index { None } else { Some(end) }
        }
        None => None,
    }
}

/// `[^\n]*\n*` from `index`: the rest of the line and every newline after it.
fn line_tail_end(src: &str, index: usize) -> usize {
    let mut end = index.min(src.len());
    while end < src.len() && src.as_bytes()[end] != b'\n' {
        end += 1;
    }
    run_end(src, end, b'\n')
}

/// `(?:(?:\n[ \t]*)+\n|$)` from `from`: the end of the block, at the blank line that closes it.
fn block_tail_end(src: &str, from: usize) -> usize {
    let mut scan = from;
    while scan < src.len() {
        if src.as_bytes()[scan] == b'\n' {
            let mut index = scan + 1;
            while matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
                index += 1;
            }
            if src.as_bytes().get(index) == Some(&b'\n') {
                return index + 1;
            }
        }
        scan += 1;
    }
    src.len()
}

/// `def`: a link reference definition.
///
/// `^ {0,3}\[(label)\]: *(?:\n[ \t]*)?([^<\s][^\s]*|<.*?>)(?:(?: +(?:[ \t]*)?| *\n[ \t]*)(title))? *(?:\n+|$)`
pub(crate) struct DefBlock<'a> {
    pub end: usize,
    pub label: &'a str,
    pub href: &'a str,
    pub title: Option<&'a str>,
}

pub(crate) fn def(src: &str) -> Option<DefBlock<'_>> {
    let indent = leading_up_to_three(src)?;
    let bytes = src.as_bytes();
    if bytes.get(indent) != Some(&b'[') {
        return None;
    }
    let label_start = indent + 1;
    let label_end = block_label_end(src, label_start)?;
    if bytes.get(label_end) != Some(&b']') || bytes.get(label_end + 1) != Some(&b':') {
        return None;
    }
    let mut index = label_end + 2;
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    if bytes.get(index) == Some(&b'\n') {
        index += 1;
        while matches!(bytes.get(index), Some(b' ') | Some(b'\t')) {
            index += 1;
        }
    }
    let href_start = index;
    let href_end = if bytes.get(index) == Some(&b'<') {
        // `<.*?>`: up to the first `>` on the same line.
        let mut end = index + 1;
        while end < src.len() && bytes[end] != b'>' && bytes[end] != b'\n' {
            end += 1;
        }
        if bytes.get(end) != Some(&b'>') {
            return None;
        }
        end + 1
    } else {
        // `[^<\s][^\s]*`
        match src[index..].chars().next() {
            Some(ch) if ch != '<' && !is_space(ch) => {}
            _ => return None,
        }
        next_space(src, index)
    };
    index = href_end;

    // `(?:(?: +(?:[ \t]*)?| *\n[ \t]*)(title))?`
    let mut title = None;
    let after_href = index;
    if let Some(value) = def_title_after_spaces(src, index) {
        title = Some(value.0..value.1);
        index = value.2;
    } else {
        let mut spaces = after_href;
        while bytes.get(spaces) == Some(&b' ') {
            spaces += 1;
        }
        if bytes.get(spaces) == Some(&b'\n') {
            let mut next = spaces + 1;
            while matches!(bytes.get(next), Some(b' ') | Some(b'\t')) {
                next += 1;
            }
            if let Some(value) = def_title(src, next) {
                title = Some(value.0..value.1);
                index = value.2;
            }
        }
    }

    // ` *(?:\n+|$)`
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    let before_newlines = index;
    index = run_end(src, index, b'\n');
    if index == before_newlines && index != src.len() {
        return None;
    }
    Some(DefBlock {
        end: index,
        label: &src[label_start..label_end],
        href: &src[href_start..href_end],
        title: title.map(|range| &src[range]),
    })
}

/// The index of the first JS-whitespace character at or after `start`.
fn next_space(src: &str, start: usize) -> usize {
    let mut index = start;
    while let Some(ch) = src[index..].chars().next() {
        if is_space(ch) {
            break;
        }
        index += ch.len_utf8();
    }
    index
}

/// The ` +(?:[ \t]*)?` separator and a title after it.
fn def_title_after_spaces(src: &str, index: usize) -> Option<(usize, usize, usize)> {
    let bytes = src.as_bytes();
    let mut end = index;
    while bytes.get(end) == Some(&b' ') {
        end += 1;
    }
    if end == index {
        return None;
    }
    while matches!(bytes.get(end), Some(b' ') | Some(b'\t')) {
        end += 1;
    }
    def_title(src, end)
}

/// A title at `index`: `"(?:\"?|[^"\\])*"` `|'(?:\\'?|[^'\\])*'` `|\((?:\\\)?|[^)\\])*\)`.
///
/// Returns the span between the delimiters and the index after the closing delimiter.
fn def_title(src: &str, index: usize) -> Option<(usize, usize, usize)> {
    let close = match src.as_bytes().get(index)? {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    let bytes = src.as_bytes();
    let mut end = index + 1;
    while end < src.len() {
        match bytes[end] {
            b'\\' if end + 1 < src.len() => end += 2,
            byte if byte == close => return Some((index + 1, end, end + 1)),
            _ => end += 1,
        }
    }
    None
}

/// The end of a `_blockLabel`: `(?!\s*\])(?:\\[\s\S]|[^\[\]\\])+`.
pub(crate) fn block_label_end(src: &str, start: usize) -> Option<usize> {
    let mut end = start;
    while end < src.len() {
        let ch = src[end..].chars().next()?;
        match ch {
            '\\' => {
                end += ch.len_utf8();
                end += src[end..].chars().next()?.len_utf8();
            }
            '[' | ']' => break,
            _ => end += ch.len_utf8(),
        }
    }
    if end == start {
        return None;
    }
    // The lookahead rejects a whitespace-only label: `(?!\s*\])` is evaluated at the start.
    let label = &src[start..end];
    if label.chars().all(is_space) {
        return None;
    }
    Some(end)
}

/// `paragraph`: `^([^\n]+(?:\n(?!X)[^\n]+)*)`.
///
/// `X` is the interrupter set. `blockquote` swaps the list interrupter for the one that also
/// accepts a bare marker: inside a blockquote a bare list marker starts a sibling list instead of
/// being lazily continued as paragraph text. `table_interrupts` is set for the top-level GFM
/// paragraph only: `createParagraph` strips the table interrupter from every variant but
/// `blockGfm.paragraph`, so a table cannot interrupt a blockquote's paragraph.
pub(crate) fn paragraph(
    src: &str,
    gfm: bool,
    blockquote: bool,
    table_interrupts: bool,
) -> Option<usize> {
    let first_end = src.find('\n').unwrap_or(src.len());
    if first_end == 0 {
        return None;
    }
    let mut end = first_end;
    while src.as_bytes().get(end) == Some(&b'\n') {
        let next = &src[end + 1..];
        if interrupts_paragraph(next, gfm, blockquote, table_interrupts) {
            break;
        }
        let line_end = next.find('\n').unwrap_or(next.len());
        if line_end == 0 {
            break;
        }
        end += 1 + line_end;
    }
    Some(end)
}

/// Whether `line` starts a construct that interrupts a paragraph.
fn interrupts_paragraph(line: &str, gfm: bool, blockquote: bool, table_interrupts: bool) -> bool {
    if hr(line).is_some() || atx_heading_start(line) || blockquote_start(line) {
        return true;
    }
    if blank_line_terminated(line) {
        return true;
    }
    // The table alternative is tested before the three-space guard, because its header line allows
    // any amount of leading space (` *([^\n ].*)\n {0,3}delimiter`). A line indented by four is
    // therefore a table header when a delimiter row follows, and the paragraph must be cut at it.
    // Testing `table(rest)` after the guard missed exactly that, which is the divergence this fixed:
    // `"a\n    b\n---"` is a paragraph cut at "a", then the `    b\n` code token merged in.
    if table_interrupts && gfm && table(line).is_some() {
        return true;
    }
    let Some(indent) = leading_up_to_three(line) else {
        return false;
    };
    let rest = &line[indent..];
    if fences(rest).is_some() {
        return true;
    }
    if paragraph_list_interrupts(rest, blockquote) {
        return true;
    }
    paragraph_html_interrupts(rest)
}

/// `[ \t]+\n`: a line of spaces or tabs, terminated.
fn blank_line_terminated(line: &str) -> bool {
    let spaces = line.len() - line.trim_start_matches([' ', '\t']).len();
    spaces > 0 && line.as_bytes().get(spaces) == Some(&b'\n')
}

/// The paragraph's `list` interrupter.
///
/// Top level: ` {0,3}(?:[*+-]|1[.)])[ \t]+[^ \t\n]`, so only a non-empty list starting at 1 can
/// interrupt. Inside a blockquote: ` {0,3}(?:[*+-]|\d{1,9}[.)])(?:[ \t]|\n|$)`.
fn paragraph_list_interrupts(rest: &str, blockquote: bool) -> bool {
    let Some(after) = bullet_marker(rest) else {
        return false;
    };
    if blockquote {
        return matches!(
            rest.as_bytes().get(after),
            Some(b' ') | Some(b'\t') | Some(b'\n') | None
        );
    }
    if !matches!(&rest[..after], "*" | "+" | "-" | "1." | "1)") {
        return false;
    }
    if !matches!(rest.as_bytes().get(after), Some(b' ') | Some(b'\t')) {
        return false;
    }
    let mut next = after;
    while matches!(rest.as_bytes().get(next), Some(b' ') | Some(b'\t')) {
        next += 1;
    }
    !matches!(
        rest.as_bytes().get(next),
        Some(b' ') | Some(b'\t') | Some(b'\n') | None
    )
}

/// `text`: `^[^\n]+`, one line of non-newline characters.
pub(crate) fn text(src: &str) -> Option<usize> {
    let end = src.find('\n').unwrap_or(src.len());
    if end == 0 { None } else { Some(end) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newline_consumes_blank_lines_only() {
        assert_eq!(newline("\n\na"), Some(2));
        assert_eq!(newline("  \n\t\nx"), Some(5));
        assert_eq!(newline("a"), None);
        assert_eq!(newline("\n"), Some(1));
    }

    #[test]
    fn hr_needs_three_markers() {
        assert_eq!(hr("---\n"), Some(4));
        assert_eq!(hr("- -\n"), None);
        assert_eq!(hr("* * *"), Some(5));
    }

    #[test]
    fn heading_counts_hashes() {
        let atx = heading("### a\n").expect("heading");
        assert_eq!((atx.hashes, atx.text, atx.end), (3, " a", 6));
        assert!(heading("####### a").is_none());
        assert!(heading("#a").is_none());
    }

    #[test]
    fn html_block_ends_after_a_blank_line() {
        let block = html("<div>\nx\n\nb").expect("html");
        assert_eq!(block.end, 9);
        assert_eq!(block.raw_tag, None);
        let script = html("<pre>x</pre>\ntail").expect("pre");
        assert_eq!(script.raw_tag.as_deref(), Some("pre"));
        assert_eq!(script.end, 13);
    }

    #[test]
    fn table_needs_a_delimiter_row() {
        let block = table("| a | b |\n|---|---|\n| 1 | 2 |").expect("table");
        assert_eq!(block.header, "| a | b |");
        assert_eq!(block.delimiter, "|---|---|");
        assert_eq!(block.body, Some("| 1 | 2 |"));
        assert!(table("| a | b |").is_none());
    }

    #[test]
    fn def_parses_label_href_and_title() {
        let block = def("[a]: /x \"t\"\n").expect("def");
        assert_eq!(
            (block.label, block.href, block.title),
            ("a", "/x", Some("t"))
        );
        assert_eq!(block.end, 12);
    }
}
