// Block-level scanners, one function per rule marked writes as `rules.block.*`.
//
// Every function takes the remaining source and returns the matched source range, or `None`. They
// mirror the original regexes clause by clause; where a regex uses a lookaround or a
// backreference the comment says which, because Rust's `regex` crate cannot express it and the
// hand-written scanner is the only correct option.

use crate::chars::{is_space, is_punctuation, is_punct_or_symbol};
use crate::helpers::is_blank_line;

/// The HTML block tag names from `rules.ts`'s `_tag`, shared by the html and paragraph rules.
pub(crate) const BLOCK_TAGS: &str = "address|article|aside|base|basefont|blockquote|body|caption\
|center|col|colgroup|dd|details|dialog|dir|div|dl|dt|fieldset|figcaption\
|figure|footer|form|frame|frameset|h1|h2|h3|h4|h5|h6|head|header|hr|html|iframe\
|legend|li|link|main|menu|menuitem|meta|nav|noframes|ol|optgroup|option\
|p|param|search|section|summary|table|tbody|td|tfoot|th|thead|title\
|tr|track|ul";

/// Read up to `count` characters of `src` starting at `start`.
fn take(src: &str, start: usize, count: usize) -> &str {
    let mut end = start;
    let mut taken = 0;
    while taken < count {
        match src[end..].chars().next() {
            Some(ch) => {
                end += ch.len_utf8();
                taken += 1;
            }
            None => break,
        }
    }
    &src[start..end]
}

/// Consume `count` characters from `start`, returning the new index.
fn skip(src: &str, start: usize, count: usize) -> usize {
    start + take(src, start, count).len()
}

/// The character `offset` characters from `start`, if any.
pub(crate) fn char_at(src: &str, start: usize, offset: usize) -> Option<char> {
    src[start..].chars().nth(offset)
}

/// Whether the string starts with `prefix`, ignoring ASCII case.
fn starts_with_ignore_ascii_case(src: &str, prefix: &str) -> bool {
    src.len() >= prefix.len()
        && src.as_bytes()[..prefix.len()]
            .eq_ignore_ascii_case(prefix.as_bytes())
}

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

/// `newline`: one or more runs of optional spaces/tabs followed by a newline or end of source.
///
/// The `$` in `(?:[ \t]*(?:\n|$))` is JS's end anchor, which does not match before a final
/// newline, so the "or end of source" branch fires only at the true end.
pub(crate) fn space(src: &str) -> Option<usize> {
    let mut index = 0;
    let mut matched = 0;
    loop {
        let line_start = index;
        while matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
            index += 1;
        }
        if src.as_bytes().get(index) == Some(&b'\n') {
            index += 1;
            matched = index;
            continue;
        }
        if index == src.len() {
            matched = index;
            break;
        }
        // Not a blank line: the run ends before the spaces that started this attempt.
        index = line_start;
        break;
    }
    if matched > 0 { Some(matched) } else { None }
}

/// `code`: indented code, four spaces or a tab inside the first three.
///
/// `^((?: {4}| {0,3}\t)[^\n]+(?:\n(?:[ \t]*(?:\n|$))*?)+`
pub(crate) fn code(src: &str) -> Option<usize> {
    let mut index = 0;
    let mut matched_any = false;
    loop {
        let Some(indent_end) = indent_code_line(src, index) else {
            break;
        };
        // `[^\n]+`: at least one non-newline character after the indent.
        let mut end = indent_end;
        while end < src.len() && src.as_bytes()[end] != b'\n' {
            end += 1;
        }
        if end == indent_end {
            break;
        }
        matched_any = true;
        index = end;
        // `(?:\n(?:[ \t]*(?:\n|$))*)?`: the newline and any blank lines after it, greedily.
        if src.as_bytes().get(index) != Some(&b'\n') {
            break;
        }
        index += 1;
        loop {
            let blank_start = index;
            while matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
                index += 1;
            }
            if src.as_bytes().get(index) == Some(&b'\n') {
                index += 1;
                continue;
            }
            if index == src.len() {
                break;
            }
            index = blank_start;
            break;
        }
    }
    if matched_any { Some(index) } else { None }
}

/// The end of an indented-code indent at `start`: exactly four spaces, or up to three then a tab.
fn indent_code_line(src: &str, start: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let mut spaces = 0;
    while spaces < 4 && bytes.get(start + spaces) == Some(&b' ') {
        spaces += 1;
    }
    if spaces == 4 {
        return Some(start + 4);
    }
    for tabs_after in 0..=spaces {
        if bytes.get(start + tabs_after) == Some(&b'\t') {
            return Some(start + tabs_after + 1);
        }
    }
    None
}

/// `fences`: a fenced code block.
///
/// `^ {0,3}(`{3,}(?=[^`\n]*(?:\n|$))|~{3,})([^\n]*)(?:\n|$)(?:|([\s\S]*?)(?:\n|$))(?: {0,3}\1[~`]* *(?=\n|$)|$)`
///
/// Returns `(end, info string after the fence, body)`. The closing fence is a backreference to the
/// opening run, which is why this is hand-written: the closing run must start with the same
/// character and be at least as long.
pub(crate) struct Fence<'a> {
    pub end: usize,
    /// The info string between the opening fence and the line end. Empty when absent.
    pub info: &'a str,
    /// The body, `None` when the opening line ended before any body line.
    pub body: Option<&'a str>,
}

pub(crate) fn fences(src: &str) -> Option<Fence<'_>> {
    let indent = leading_up_to_three(src)?;
    let fence_char = match src.as_bytes().get(indent) {
        Some(b'`') => '`',
        Some(b'~') => '~',
        _ => return None,
    };

    // The opening run, `{3,}`.
    let mut fence_end = indent;
    while src.as_bytes().get(fence_end) == Some(&(fence_char as u8)) {
        fence_end += 1;
    }
    let fence_len = fence_end - indent;
    if fence_len < 3 {
        return None;
    }

    // A backtick fence's info string may not contain a backtick, via `(?=[^`\n]*(?:\n|$))`. This
    // is a lookahead over the rest of the line, so it constrains the info string.
    let line_end = match src[fence_end..].find('\n') {
        Some(offset) => fence_end + offset,
        None => src.len(),
    };
    let info = &src[fence_end..line_end];
    if fence_char == '`' && info.contains('`') {
        return None;
    }

    // `(?:[^\n]*)(?:\n|$)` consumes the rest of the opening line. At end of source without a
    // newline there is no body and the block is just the opening line.
    if line_end == src.len() {
        return Some(Fence {
            end: line_end,
            info: crate::helpers::trim(info),
            body: None,
        });
    }
    let body_start = line_end + 1;

    // `(?:|([\s\S]*?)(?:\n|$))` is lazy, so the first newline at which a valid closing fence
    // starts ends the block. The alternative `$` closes an unterminated fence at end of source.
    let mut scan = body_start;
    loop {
        if let Some(close) = closing_fence(src, scan, fence_char, fence_len) {
            // The closing fence line, `(?: {0,3}\1[~`]* *(?=\n|$))`.
            let body = &src[body_start..scan];
            // The body alternative ends with `(?:\n|$)`, so a body that ends at the closing fence
            // keeps the newline directly before it.
            return Some(Fence {
                end: close,
                info: crate::helpers::trim(info),
                body: Some(body),
            });
        }
        match src[scan..].find('\n') {
            Some(offset) => scan += offset + 1,
            None => break,
        }
        if scan > src.len() {
            break;
        }
        // The lazy body ends at this newline if the following line closes the fence; the loop
        // body above handles that. Otherwise the body continues.
        if scan == src.len() {
            break;
        }
    }

    // No closing fence: the alternative `$` means the whole rest of the source is the body.
    Some(Fence {
        end: src.len(),
        info: crate::helpers::trim(info),
        body: Some(&src[body_start..]),
    })
}

/// The end of a closing fence line starting at `scan`, if the line closes a fence of `fence_char`
/// with at least `fence_len` characters.
fn closing_fence(src: &str, scan: usize, fence_char: char, fence_len: usize) -> Option<usize> {
    let indent = leading_up_to_three(&src[scan..])?;
    let mut index = scan + indent;
    let mut run = 0;
    while src.as_bytes().get(index) == Some(&(fence_char as u8)) {
        index += 1;
        run += 1;
    }
    if run < fence_len {
        return None;
    }
    // `[~`]* *`: only fence characters and spaces may follow before the line ends.
    while matches!(src.as_bytes().get(index), Some(b'~') | Some(b'`') | Some(b' ')) {
        index += 1;
    }
    if index != src.len() && src.as_bytes().get(index) != Some(&b'\n') {
        return None;
    }
    Some(index)
}

/// `hr`: three or more `-`, `_` or `*`, each optionally followed by spaces or tabs.
pub(crate) fn hr(src: &str) -> Option<usize> {
    let indent = leading_up_to_three(src)?;
    let marker = match src.as_bytes().get(indent) {
        Some(b'-') => b'-',
        Some(b'_') => b'_',
        Some(b'*') => b'*',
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
    // `(?:\n+|$)`.
    let before_newlines = index;
    while src.as_bytes().get(index) == Some(&b'\n') {
        index += 1;
    }
    if index > before_newlines || index == src.len() {
        Some(index)
    } else {
        None
    }
}

/// `heading`: an ATX heading. Returns `(end, raw hashes, rest of line)`.
pub(crate) fn heading(src: &str) -> Option<(usize, usize, &str)> {
    let indent = leading_up_to_three(src)?;
    let mut index = indent;
    let mut hashes = 0;
    while src.as_bytes().get(index) == Some(&b'#') {
        index += 1;
        hashes += 1;
        if hashes > 6 {
            return None;
        }
    }
    if hashes == 0 {
        return None;
    }
    // `(?=\s|$)`: a space or tab must follow, or the line must end.
    match src.as_bytes().get(index) {
        Some(b' ') | Some(b'\t') => {}
        None => {}
        Some(b'\n') => {}
        _ => return None,
    }
    // `(.*)(?:\n+|$)`: the rest of the line, then all following newlines.
    let line_end = src[index..]
        .find('\n')
        .map_or(src.len(), |offset| index + offset);
    let text = &src[index..line_end];
    let mut end = line_end;
    while src.as_bytes().get(end) == Some(&b'\n') {
        end += 1;
    }
    if end == line_end && line_end != src.len() {
        return None;
    }
    Some((end, hashes, text))
}

/// `lheading`: a setext heading, two lines closed by `=` or `-` runs.
///
/// This is the "can be interrupted" variant for GFM, whose interrupting alternatives come from
/// `lheadingGfm`. The `(?!...)` prefix and the `\n(?!...)` interrupter are lookaheads, so the scan
/// is written out: consume non-empty lines until a blank line, and stop where a block start
/// interrupts.
pub(crate) fn lheading(src: &str) -> Option<(usize, &str, char)> {
    if interrupts_lheading(src) {
        return None;
    }
    let mut index = 0;
    let mut lines = 0;
    loop {
        // `(?:.|\n(?!\s*?\n|interrupters))+?` consumes one character or a newline that is not
        // followed by a blank line or an interrupter.
        let Some(ch) = src[index..].chars().next() else {
            return None;
        };
        if ch == '\n' {
            let next = index + 1;
            if blank_or_interrupter(&src[next..]) {
                break;
            }
            index = next;
            continue;
        }
        index += ch.len_utf8();
        lines += 1;
        let _ = lines;
        if index >= src.len() {
            return None;
        }
    }
    if index == 0 {
        return None;
    }
    // `\n {0,3}(=+|-+) *(?:\n+|$)`
    let underline_start = index + 1;
    let indent = leading_up_to_three(&src[underline_start..])?;
    let mut underline = underline_start + indent;
    let marker = match src.as_bytes().get(underline) {
        Some(b'=') => '=',
        Some(b'-') => '-',
        _ => return None,
    };
    let run_start = underline;
    while src.as_bytes().get(underline) == Some(&(marker as u8)) {
        underline += 1;
    }
    let run_len = underline - run_start;
    let _ = run_len;
    while matches!(src.as_bytes().get(underline), Some(b' ') | Some(b'\t')) {
        underline += 1;
    }
    let after = underline;
    while src.as_bytes().get(underline) == Some(&b'\n') {
        underline += 1;
    }
    if underline == after && underline != src.len() {
        return None;
    }
    Some((underline, &src[..index], marker))
}

/// Whether `src` starts with a construct that interrupts a setext heading candidate.
fn interrupts_lheading(src: &str) -> bool {
    let Ok(indent) = leading_up_to_three(src).ok_or(()) else {
        // An indented code block, `(?: {4}| {0,3}\t)`.
        return indent_code_line(src, 0).is_some();
    };
    let rest = &src[indent..];
    // `bull `: a list marker followed by a space.
    if let Some(after) = bullet_marker(rest) {
        if after < rest.len() && rest.as_bytes()[after] == b' ' {
            return true;
        }
    }
    if indent_code_line(src, 0).is_some() {
        return true;
    }
    if rest.starts_with("```") || rest.starts_with("~~~") {
        return true;
    }
    if rest.starts_with('>') {
        return true;
    }
    if rest.starts_with('#') && heading_hashes(rest).is_some() {
        return true;
    }
    // ` {0,3}<[^\n>]+>\n`: a one-line HTML tag block.
    if indent < 4 {
        let mut index = indent;
        if src.as_bytes().get(index) == Some(&b'<') {
            index += 1;
            let mut closing = false;
            if src.as_bytes().get(index) == Some(&b'/') {
                closing = true;
                index += 1;
            }
            let _ = closing;
            let mut name_end = index;
            while matches!(src.as_bytes().get(name_end), Some(b) if b.is_ascii_alphanumeric() || *b == b'-') {
                name_end += 1;
            }
            if name_end > index {
                // `[^\n>]+>` then a newline.
                if let Some(gt) = src[name_end..].find('\n') {
                    if src[name_end..name_end + gt].contains('>') {
                        return true;
                    }
                }
            }
        }
        // A GFM table delimiter row.
        if table_delimiter_row_interrupts(&src[indent..]) {
            return true;
        }
    }
    false
}

/// Whether `src` starts with a table delimiter row that can interrupt a paragraph.
fn table_delimiter_row_interrupts(src: &str) -> bool {
    let line = src.split('\n').next().unwrap_or("");
    if line.is_empty() {
        return false;
    }
    let mut index = 0;
    if line.as_bytes().get(index) == Some(&b'|') {
        index += 1;
    }
    let mut pipes = 0;
    let mut cells = 0;
    let mut has_dash = false;
    for ch in line[index..].chars() {
        match ch {
            '|' => {
                if has_dash {
                    cells += 1;
                }
                pipes += 1;
                has_dash = false;
            }
            '-' => has_dash = true,
            ':' | ' ' => {}
            _ => return false,
        }
    }
    if has_dash {
        cells += 1;
    }
    pipes > 0 && cells > 0
}

/// The end of a run of `#` at the start of `rest`, when a space or line end follows.
fn heading_hashes(rest: &str) -> Option<usize> {
    let mut index = 0;
    while rest.as_bytes().get(index) == Some(&b'#') {
        index += 1;
        if index > 6 {
            return None;
        }
    }
    if index == 0 {
        return None;
    }
    match rest.as_bytes().get(index) {
        Some(b' ') | Some(b'\t') | Some(b'\n') | None => Some(index),
        _ => None,
    }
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

/// Whether `src` begins with a blank line or a construct that interrupts a setext candidate.
fn blank_or_interrupter(src: &str) -> bool {
    if src.starts_with('\n') {
        return true;
    }
    if src.trim_start_matches(|ch| ch == ' ' || ch == '\t').starts_with('\n') {
        return true;
    }
    if interrupts_lheading(src) {
        return true;
    }
    false
}

/// `blockquote` and `blockquoteParagraph`: matched by `tokenizer_block::blockquote`, which needs the
/// paragraph rule to decide lazy continuations, so it lives there.

/// `table`: a GFM table: header row, delimiter row, optional body rows.
///
/// The body's `(?:(?! *\n|hr|heading|blockquote|code|fences|list|html).*(?:\n|$))*` is a negative
/// lookahead per line, hand-written as `body_row_stops`.
pub(crate) struct Table<'a> {
    pub end: usize,
    pub header: &'a str,
    pub delimiter: &'a str,
    pub body: Option<&'a str>,
}

pub(crate) fn table(src: &str) -> Option<Table<'_>> {
    // `^ *([^\n ].*)\n`: spaces, then a header whose first character is not a space.
    let mut index = 0;
    while src.as_bytes().get(index) == Some(&b' ') {
        index += 1;
    }
    let header_start = index;
    let header_line_end = src[index..].find('\n').map_or(src.len(), |o| index + o);
    if header_line_end == header_start || header_line_end == src.len() {
        return None;
    }
    if src.as_bytes().get(header_start) == Some(&b' ') {
        return None;
    }
    let header = &src[header_start..header_line_end];

    // ` {0,3}((?:\\| *)?:?-+:? *(?:\\| *:?-+:? *)*(?:\\| *)?)`
    let delimiter_start = header_line_end + 1;
    let delimiter_indent = leading_up_to_three(&src[delimiter_start..])?;
    let mut delimiter_end = delimiter_start + delimiter_indent;
    if !consume_table_delimiter(src, &mut delimiter_end) {
        return None;
    }
    let delimiter = &src[delimiter_start + delimiter_indent..delimiter_end];

    // `(?:\n((?:(?!...).*(?:\n|$))*)\n*|$)`.
    if src.as_bytes().get(delimiter_end) != Some(&b'\n') {
        if delimiter_end != src.len() {
            return None;
        }
        return Some(Table {
            end: delimiter_end,
            header,
            delimiter,
            body: None,
        });
    }
    let body_start = delimiter_end + 1;
    let mut scan = body_start;
    loop {
        if src[scan..].starts_with('\n') {
            break;
        }
        let line_end = src[scan..].find('\n').map_or(src.len(), |o| scan + o);
        let line = &src[scan..line_end];
        if table_body_row_stops(line) {
            break;
        }
        if line_end == src.len() {
            scan = line_end;
            break;
        }
        scan = line_end + 1;
    }
    let body = if scan > body_start {
        Some(&src[body_start..scan])
    } else {
        None
    };
    // `\n*` after the body.
    let mut end = scan;
    while src.as_bytes().get(end) == Some(&b'\n') {
        end += 1;
    }
    if body.is_none() && end == body_start && body_start > src.len() {
        return None;
    }
    Some(Table {
        end,
        header,
        delimiter,
        body,
    })
}

/// A table delimiter row: an optional leading pipe, then one or more `:?-+:?` cells separated by
/// pipes, then an optional trailing pipe.
fn consume_table_delimiter(src: &str, index: &mut usize) -> bool {
    let start = *index;
    if src.as_bytes().get(*index) == Some(&b'|') {
        *index += 1;
        while src.as_bytes().get(*index) == Some(&b' ') {
            *index += 1;
        }
    }
    let mut cells = 0;
    loop {
        let cell_start = *index;
        if src.as_bytes().get(*index) == Some(&b':') {
            *index += 1;
        }
        let dashes = *index;
        while src.as_bytes().get(*index) == Some(&b'-') {
            *index += 1;
        }
        if *index == dashes {
            *index = cell_start;
            break;
        }
        if src.as_bytes().get(*index) == Some(&b':') {
            *index += 1;
        }
        cells += 1;
        while src.as_bytes().get(*index) == Some(&b' ') {
            *index += 1;
        }
        if src.as_bytes().get(*index) == Some(&b'|') {
            *index += 1;
            while src.as_bytes().get(*index) == Some(&b' ') {
                *index += 1;
            }
            continue;
        }
        break;
    }
    if cells == 0 {
        *index = start;
        return false;
    }
    *index > start
}

/// Whether a table body row stops the table, the per-line negative lookahead of `gfmTable`.
fn table_body_row_stops(line: &str) -> bool {
    let trimmed = line.trim_end_matches(' ');
    if trimmed.trim_start_matches(' ').is_empty() && line.starts_with(' ') && line.trim().is_empty()
    {
        return true;
    }
    // `hr`.
    if leading_up_to_three(line).is_some_and(|_| hr(line).is_some()) {
        return true;
    }
    // `heading`.
    if leading_up_to_three(line).is_some_and(|indent| heading_hashes(&line[indent..]).is_some()) {
        return true;
    }
    // `blockquote`.
    if leading_up_to_three(line).is_some_and(|indent| line[indent..].starts_with('>')) {
        return true;
    }
    // `code`.
    if indent_code_line(line, 0).is_some() {
        return true;
    }
    // `fences`.
    if leading_up_to_three(line)
        .is_some_and(|indent| line[indent..].starts_with("```") || line[indent..].starts_with("~~~"))
    {
        return true;
    }
    // `list`: ` {0,3}(?:[*+-]|1[.)])[ \t]`.
    if leading_up_to_three(line).is_some_and(|indent| {
        let rest = &line[indent..];
        match rest.as_bytes().first() {
            Some(b'*') | Some(b'+') | Some(b'-') => {
                matches!(rest.as_bytes().get(1), Some(b' ') | Some(b'\t'))
            }
            Some(b'1') => matches!(rest.as_bytes().get(1), Some(b'.') | Some(b')'))
                && matches!(rest.as_bytes().get(2), Some(b' ') | Some(b'\t')),
            _ => false,
        }
    }) {
        return true;
    }
    is_html_block_start(line)
}

/// Whether `line` starts a type (6) or type (7) HTML block, the `html` interrupter.
fn is_html_block_start(line: &str) -> bool {
    let Some(indent) = leading_up_to_three(line) else {
        return false;
    };
    let rest = &line[indent..];
    if !rest.starts_with('<') {
        return false;
    }
    let after_angle = &rest[1..];
    if after_angle.starts_with('/') {
        let name = &after_angle[1..];
        return html_tag_name_end(name).is_some_and(|end| name[end..].starts_with('>'));
    }
    if after_angle.starts_with("script")
        || after_angle.starts_with("pre")
        || after_angle.starts_with("style")
        || after_angle.starts_with("textarea")
        || after_angle.starts_with("!--")
    {
        return true;
    }
    html_tag_name_end(after_angle).is_some()
}

/// The end of a lowercase HTML tag name, `[a-z][\w-]*`.
fn html_tag_name_end(src: &str) -> Option<usize> {
    let mut chars = src.char_indices();
    match chars.next() {
        Some((_, ch)) if ch.is_ascii_lowercase() => {}
        _ => return None,
    }
    let mut end = 1;
    for (index, ch) in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            end = index + 1;
        } else {
            break;
        }
    }
    Some(end)
}

/// `text`: one line of non-newline characters.
pub(crate) fn text(src: &str) -> Option<usize> {
    let end = src.find('\n').unwrap_or(src.len());
    if end == 0 { None } else { Some(end) }
}

/// Whether a line is blank in the JS sense, `/^[ \t]*$/`.
pub(crate) fn blank(line: &str) -> bool {
    is_blank_line(line)
}

/// `[\s\p{P}\p{S}]` is what `punctSpace` stands for; expose the test for the inline scanners.
pub(crate) fn is_punct_space(ch: char) -> bool {
    is_space(ch) || is_punctuation(ch) || is_punct_or_symbol(ch)
}
