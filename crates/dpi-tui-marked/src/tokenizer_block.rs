// Block token assembly: one function per `marked` tokenizer method that produces a block token.
//
// These mirror `Tokenizer.prototype.<rule>` in `src/Tokenizer.ts`. Each one asks a scanner in
// `scanners_block.rs` for the matched range and then builds the token from the captures, including
// the capture post-processing marked does (trailing hashes on a heading, indentation compensation
// on a fence, cell splitting on a table).

use crate::helpers::{
    collapse_spaces, expand_tabs, is_blank_line, rtrim, split_cells, trim,
    trim_trailing_blank_lines, unescape_punctuation,
};
use crate::lexer::Lexer;
use crate::scanners_block::{self, bullet_marker, leading_up_to_three};
use crate::tokens::{
    Align, Blockquote, Checkbox, Code, CodeBlockStyle, Def, Heading, Hr, Html, List, ListItem,
    Paragraph, Space, Table, TableCell, Text, Token,
};

/// Which bullet a list is built from, as the `bull` fragment marked rebuilds for `itemRegex`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bullet {
    Unordered(char),
    Ordered(char),
}

impl Bullet {
    /// The length of the marker at the start of `rest`, matching `[*+-]` or `\d{1,9}[.)]`.
    fn marker_len(self, rest: &str) -> Option<usize> {
        match self {
            Bullet::Unordered(marker) => match rest.as_bytes().first() {
                Some(byte) if *byte == marker as u8 => Some(1),
                _ => None,
            },
            Bullet::Ordered(close) => {
                let mut index = 0;
                while matches!(rest.as_bytes().get(index), Some(b) if b.is_ascii_digit()) {
                    index += 1;
                    if index > 9 {
                        return None;
                    }
                }
                if index > 0 && rest.as_bytes().get(index) == Some(&(close as u8)) {
                    Some(index + 1)
                } else {
                    None
                }
            }
        }
    }
}

/// One `listItemRegex` match: `^( {0,3}bullet)((?:[\t ][^\n]*)?(?:\n|$))`.
struct ListLine {
    len: usize,
    /// The bullet with its indentation, `cap[1]`.
    bullet_len: usize,
    /// The rest of the line, `cap[2]`.
    rest: (usize, usize),
}

fn list_line(src: &str, bullet: Bullet) -> Option<ListLine> {
    let indent = leading_up_to_three(src)?;
    let marker_len = bullet.marker_len(&src[indent..])?;
    let bullet_len = indent + marker_len;
    let mut index = bullet_len;
    // `(?:[\t ][^\n]*)?`: one tab or space, then the rest of the line.
    if matches!(src.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
        while index < src.len() && src.as_bytes()[index] != b'\n' {
            index += 1;
        }
    }
    match src.as_bytes().get(index) {
        Some(b'\n') => index += 1,
        Some(_) => return None,
        None => {}
    }
    Some(ListLine {
        len: index,
        bullet_len,
        rest: (bullet_len, index),
    })
}

/// `nextBulletRegex(indent)`: `^ {0,N}(?:[*+-]|\d{1,9}[.)])(?:[\t ][^\n]*)?(?:\n|$)`.
fn next_bullet(line: &str, indent: usize) -> bool {
    let Some(rest) = strip_indent(line, indent) else {
        return false;
    };
    let Some(after) = bullet_marker(rest) else {
        return false;
    };
    let mut index = after;
    if matches!(rest.as_bytes().get(index), Some(b' ') | Some(b'\t')) {
        while index < rest.len() && rest.as_bytes()[index] != b'\n' {
            index += 1;
        }
    }
    index == rest.len() || rest.as_bytes().get(index) == Some(&b'\n')
}

/// `hrRegex(indent)`: `^ {0,N}((?:- *){3,}|(?:_ *){3,}|(?:\* *){3,})(?:\n+|$)`.
fn hr_line(line: &str, indent: usize) -> bool {
    let Some(rest) = strip_indent(line, indent) else {
        return false;
    };
    let marker = match rest.as_bytes().first() {
        Some(&byte @ (b'-' | b'_' | b'*')) => byte,
        _ => return false,
    };
    let mut index = 0;
    let mut count = 0;
    loop {
        if rest.as_bytes().get(index) != Some(&marker) {
            break;
        }
        index += 1;
        count += 1;
        while rest.as_bytes().get(index) == Some(&b' ') {
            index += 1;
        }
    }
    if count < 3 {
        return false;
    }
    index == rest.len() || rest.as_bytes()[index] == b'\n'
}

/// `fencesBeginRegex(indent)`: `^ {0,N}(?:```|~~~)`.
fn fences_begin(line: &str, indent: usize) -> bool {
    strip_indent(line, indent)
        .is_some_and(|rest| rest.starts_with("```") || rest.starts_with("~~~"))
}

/// `headingBeginRegex(indent)`: `^ {0,N}#`.
fn heading_begin(line: &str, indent: usize) -> bool {
    strip_indent(line, indent).is_some_and(|rest| rest.starts_with('#'))
}

/// `htmlBeginRegex(indent)`: `^ {0,N}<(?:[a-z].*>|!--)`, case-insensitive.
fn html_begin(line: &str, indent: usize) -> bool {
    let Some(rest) = strip_indent(line, indent) else {
        return false;
    };
    let Some(after) = rest.strip_prefix('<') else {
        return false;
    };
    if after.starts_with("!--") {
        return true;
    }
    match after.chars().next() {
        Some(ch) if ch.is_ascii_alphabetic() => {}
        _ => return false,
    }
    let line_end = rest.find('\n').unwrap_or(rest.len());
    rest[1..line_end].contains('>')
}

/// `blockquoteBeginRegex(indent)`: `^ {0,N}>`.
fn blockquote_begin(line: &str, indent: usize) -> bool {
    strip_indent(line, indent).is_some_and(|rest| rest.starts_with('>'))
}

/// `^ {0,N}` at the start of `line`, returning the rest; `None` when there is more indentation.
fn strip_indent(line: &str, indent: usize) -> Option<&str> {
    let mut index = 0;
    while line.as_bytes().get(index) == Some(&b' ') {
        index += 1;
        if index > indent {
            return None;
        }
    }
    Some(&line[index..])
}

/// The cached-indent clamp marked applies to the list's per-item regexes:
/// `Math.max(0, Math.min(3, indent - 1))`.
fn indent_cap(indent: usize) -> usize {
    indent.saturating_sub(1).min(3)
}

impl Lexer<'_> {
    /// `space`: one or more blank lines.
    pub(crate) fn space(&mut self, src: &str) -> Option<Token> {
        let end = scanners_block::newline(src)?;
        Some(Token::Space(Space {
            raw: src[..end].to_string(),
        }))
    }

    /// `code`: an indented code block.
    pub(crate) fn code(&mut self, src: &str) -> Option<Token> {
        let end = scanners_block::code(src)?;
        let raw = trim_trailing_blank_lines(&src[..end]);
        let text = remove_code_indent(&raw);
        Some(Token::Code(Code {
            raw,
            lang: None,
            code_block_style: Some(CodeBlockStyle::Indented),
            text,
        }))
    }

    /// `fences`: a fenced code block.
    pub(crate) fn fences(&mut self, src: &str) -> Option<Token> {
        let fence = scanners_block::fences(src)?;
        let raw = &src[..fence.end];
        let text = indent_code_compensation(raw, fence.body.unwrap_or(""));
        // `cap[2] ? cap[2].trim().replace(anyPunctuation, '$1') : cap[2]`: an empty info string is
        // kept as it is, not trimmed and unescaped.
        let lang = if fence.info.is_empty() {
            String::new()
        } else {
            unescape_punctuation(trim(fence.info))
        };
        Some(Token::Code(Code {
            raw: raw.to_string(),
            lang: Some(lang),
            code_block_style: None,
            text,
        }))
    }

    /// `heading`: an ATX heading.
    pub(crate) fn heading(&mut self, src: &str) -> Option<Token> {
        let atx = scanners_block::heading(src)?;
        let mut text = trim(atx.text).to_string();
        if text.ends_with('#') {
            let trimmed = rtrim(&text, '#', false);
            // CommonMark requires a space before the closing hashes.
            if trimmed.is_empty() || trimmed.ends_with(' ') {
                text = trim(&trimmed).to_string();
            }
        }
        let inline_slot = self.inline(&text);
        Some(Token::Heading(Heading {
            raw: rtrim(&src[..atx.end], '\n', false),
            depth: atx.hashes as u8,
            text,
            tokens: Vec::new(),
            inline_slot,
        }))
    }

    /// `hr`: a thematic break.
    pub(crate) fn hr(&mut self, src: &str) -> Option<Token> {
        let end = scanners_block::hr(src)?;
        Some(Token::Hr(Hr {
            raw: rtrim(&src[..end], '\n', false),
        }))
    }

    /// `lheading`: a setext heading.
    pub(crate) fn lheading(&mut self, src: &str) -> Option<Token> {
        let setext = scanners_block::lheading(src, self.options.gfm)?;
        let text = trim(setext.text).to_string();
        let inline_slot = self.inline(&text);
        Some(Token::Heading(Heading {
            raw: rtrim(&src[..setext.end], '\n', false),
            depth: if setext.level == '=' { 1 } else { 2 },
            text,
            tokens: Vec::new(),
            inline_slot,
        }))
    }

    /// `blockquote`: a blockquote, whose own tokens are lexed as top-level blocks.
    pub(crate) fn blockquote(&mut self, src: &str) -> Option<Token> {
        let end = blockquote_scan(src, self.options.gfm)?;
        let content = rtrim(&src[..end], '\n', false);
        let mut lines: Vec<String> = content.split('\n').map(str::to_string).collect();
        let mut raw = String::new();
        let mut text = String::new();
        let mut tokens: Vec<Token> = Vec::new();

        while !lines.is_empty() {
            let mut in_blockquote = false;
            let mut current: Vec<String> = Vec::new();
            let mut consumed = 0;
            for (index, line) in lines.iter().enumerate() {
                if blockquote_start(line) {
                    current.push(line.clone());
                    in_blockquote = true;
                } else if !in_blockquote {
                    current.push(line.clone());
                } else {
                    consumed = index;
                    break;
                }
                consumed = index + 1;
            }
            lines = lines.split_off(consumed.min(lines.len()));

            let current_raw = current.join("\n");
            let current_text = strip_blockquote_markers(&indent_setext_continuations(&current_raw));
            raw = if raw.is_empty() {
                current_raw
            } else {
                format!("{raw}\n{current_raw}")
            };
            text = if text.is_empty() {
                current_text.clone()
            } else {
                format!("{text}\n{current_text}")
            };

            let top = self.state.top;
            self.state.top = true;
            self.block_tokens(&current_text, &mut tokens, true);
            self.state.top = top;

            if lines.is_empty() {
                break;
            }

            match tokens.last() {
                Some(Token::Code(_)) => break,
                Some(Token::Blockquote(_)) => {
                    // The continuation lines belong to the same nesting frame as the nested
                    // blockquote, which already had one marker stripped, so strip one from them
                    // too before re-lexing.
                    let continuation = lines.join("\n");
                    let old = match tokens.last() {
                        Some(Token::Blockquote(old)) => old.clone(),
                        _ => unreachable!("matched above"),
                    };
                    let new_text =
                        format!("{}\n{}", old.raw, strip_blockquote_markers(&continuation));
                    let new_token = self.blockquote(&new_text)?;
                    let new_text_value = match &new_token {
                        Token::Blockquote(token) => token.text.clone(),
                        _ => unreachable!("blockquote returns a blockquote"),
                    };
                    raw = format!("{raw}\n{continuation}");
                    let keep = text.len().saturating_sub(old.text.len());
                    text.truncate(keep);
                    text.push_str(&new_text_value);
                    *tokens.last_mut().expect("checked above") = new_token;
                    break;
                }
                Some(Token::List(_)) => {
                    let old = match tokens.last() {
                        Some(Token::List(old)) => old.clone(),
                        _ => unreachable!("matched above"),
                    };
                    let new_text = format!("{}\n{}", old.raw, lines.join("\n"));
                    let new_token = self.list(&new_text)?;
                    let new_raw = new_token.raw().to_string();
                    *tokens.last_mut().expect("checked above") = new_token;
                    raw.truncate(raw.len().saturating_sub(old.raw.len()));
                    raw.push_str(&new_raw);
                    text.truncate(text.len().saturating_sub(old.raw.len()));
                    text.push_str(&new_raw);
                    lines = new_text[new_raw.len()..]
                        .split('\n')
                        .map(str::to_string)
                        .collect();
                    continue;
                }
                _ => {}
            }
        }

        Some(Token::Blockquote(Blockquote { raw, tokens, text }))
    }

    /// `list`: an ordered or unordered list, with its items' blocks lexed.
    ///
    /// The item regex pulls one line plus the lines that stay inside the item; the item's child
    /// blocks are lexed at the end, after the last item's trailing blank lines have been trimmed.
    pub(crate) fn list(&mut self, src: &str) -> Option<Token> {
        let indent = leading_up_to_three(src)?;
        let kind = ["*", "+", "-"]
            .into_iter()
            .map(|marker| Bullet::Unordered(marker.chars().next().expect("one character")))
            .chain([Bullet::Ordered('.'), Bullet::Ordered(')')])
            .find(|kind| list_line(src, *kind).is_some())?;
        let first = list_line(src, kind)?;

        let bullet = &src[indent..first.bullet_len];
        let ordered = bullet.len() > 1;
        let start = if ordered {
            bullet[..bullet.len() - 1].parse::<u64>().ok()
        } else {
            None
        };

        let mut list = List {
            raw: String::new(),
            ordered,
            start,
            loose: false,
            items: Vec::new(),
        };
        let mut src = src;
        let mut ends_with_blank_line = false;

        while !src.is_empty() {
            let Some(line_match) = list_line(src, kind) else {
                break;
            };
            // End the list if the bullet was really a thematic break.
            if scanners_block::hr(src).is_some() {
                break;
            }

            let mut raw = src[..line_match.len].to_string();
            let bullet_len = line_match.bullet_len;
            // `cap[2].split('\n', 1)[0]`, expanded from the bullet's own column.
            let cap2 = &src[line_match.rest.0..line_match.rest.1];
            let mut line = expand_tabs(first_line(cap2), bullet_len);
            src = &src[line_match.len..];

            let mut next_line = first_line(src);
            let mut blank_line = line.trim().is_empty();
            let mut item_contents;
            let indent_column;
            if blank_line {
                indent_column = bullet_len + 1;
                item_contents = String::new();
            } else {
                let found = first_non_space(&line).unwrap_or(0);
                // An indented code block (> 4 spaces) counts as having only one indent.
                let found = if found > 4 { 1 } else { found };
                item_contents = slice_from(&line, found).to_string();
                indent_column = found + bullet_len;
            }
            let indent = indent_column;

            let mut end_early = false;
            if blank_line && is_blank_line(next_line) {
                // Items begin with at most one blank line.
                raw.push_str(next_line);
                raw.push('\n');
                src = skip_line(src, next_line);
                end_early = true;
            }

            if !end_early {
                let cap = indent_cap(indent);
                while !src.is_empty() {
                    let raw_line = first_line(src);
                    next_line = raw_line;
                    let next_line_without_tabs = next_line.replace('\t', "    ");

                    if fences_begin(next_line, cap)
                        || heading_begin(next_line, cap)
                        || html_begin(next_line, cap)
                        || blockquote_begin(next_line, cap)
                        || next_bullet(next_line, cap)
                        || hr_line(next_line, cap)
                    {
                        break;
                    }

                    let reached = first_non_space(&next_line_without_tabs);
                    if reached.is_some_and(|index| index >= indent) || next_line.trim().is_empty() {
                        item_contents.push('\n');
                        item_contents.push_str(slice_from(&next_line_without_tabs, indent));
                    } else {
                        if blank_line {
                            break;
                        }
                        // Paragraph continuation, unless the line before was another block.
                        let previous = line.replace('\t', "    ");
                        if first_non_space(&previous).is_some_and(|index| index >= 4)
                            || fences_begin(&line, cap)
                            || heading_begin(&line, cap)
                            || hr_line(&line, cap)
                        {
                            break;
                        }
                        item_contents.push('\n');
                        item_contents.push_str(next_line);
                    }

                    blank_line = next_line.trim().is_empty();
                    raw.push_str(raw_line);
                    raw.push('\n');
                    src = skip_line(src, raw_line);
                    line = slice_from(&next_line_without_tabs, indent).to_string();
                }
            }

            if !list.loose {
                if ends_with_blank_line {
                    list.loose = true;
                } else if has_double_blank_line_end(&raw) {
                    ends_with_blank_line = true;
                }
            }

            list.raw.push_str(&raw);
            list.items.push(Token::ListItem(ListItem {
                raw,
                task: self.options.gfm && is_task_item(&item_contents),
                loose: false,
                text: item_contents,
                tokens: Vec::new(),
                checked: None,
            }));
        }

        // Do not consume the newlines at the end of the final item.
        match list.items.last_mut() {
            Some(Token::ListItem(item)) => {
                item.raw = trim_end_str(&item.raw);
                item.text = trim_end_str(&item.text);
            }
            _ => return None,
        }
        list.raw = trim_end_str(&list.raw);

        // The items' child blocks are lexed here because the final item had to be trimmed first.
        for item in &mut list.items {
            let Token::ListItem(entry) = item else {
                continue;
            };
            self.state.top = false;
            let mut item_tokens: Vec<Token> = Vec::new();
            self.block_tokens(&entry.text, &mut item_tokens, false);
            if !list.loose {
                // A list is loose when a space token inside an item spans a blank line.
                let mut any_spacer = false;
                let mut has_multiple_line_breaks = false;
                for token in &item_tokens {
                    if let Token::Space(space) = token {
                        any_spacer = true;
                        has_multiple_line_breaks |= any_line(&space.raw);
                    }
                }
                list.loose = any_spacer && has_multiple_line_breaks;
            }
            entry.tokens = item_tokens;
        }

        // Task checkboxes are placed after `loose` is final, because loose items get one too.
        for item in &mut list.items {
            let Token::ListItem(entry) = item else {
                continue;
            };
            if !entry.task {
                continue;
            }
            if !matches!(
                entry.tokens.first(),
                Some(Token::Text(_)) | Some(Token::Paragraph(_))
            ) {
                entry.task = false;
                continue;
            }
            let task_raw = find_task_checkbox(&entry.raw).map(str::to_string);
            entry.text = replace_task_marker(&entry.text);
            // The marker is stripped from the last queued source that looks like a task item,
            // which is the item's own block only when nothing was queued after it.
            if let Some(queue_index) = (0..self.inline_queue.len())
                .rev()
                .find(|&index| is_task_item(&self.inline_queue[index].src))
            {
                let stripped = replace_task_marker(&self.inline_queue[queue_index].src);
                self.inline_queue[queue_index].src = stripped;
            }
            match entry.tokens.first_mut() {
                Some(Token::Text(text)) => {
                    text.raw = replace_task_marker(&text.raw);
                    text.text = replace_task_marker(&text.text);
                }
                Some(Token::Paragraph(paragraph)) => {
                    paragraph.raw = replace_task_marker(&paragraph.raw);
                    paragraph.text = replace_task_marker(&paragraph.text);
                }
                _ => {}
            }
            let Some(marker) = task_raw else {
                continue;
            };
            let checkbox = Checkbox {
                raw: format!("{marker} "),
                checked: marker != "[ ]",
            };
            entry.checked = Some(checkbox.checked);
            let token = Token::Checkbox(checkbox.clone());
            if list.loose {
                // A loose item keeps the checkbox in the first block's `raw` and `text`, and the
                // checkbox token goes in front of the tokens that block's queued scan produced.
                // The queued source itself was stripped above, so the scanned text is the item
                // text without the marker.
                let slot = match entry.tokens.first_mut() {
                    Some(Token::Text(text)) => {
                        text.raw = format!("{}{}", checkbox.raw, text.raw);
                        text.text = format!("{}{}", checkbox.raw, text.text);
                        text.inline_slot
                    }
                    Some(Token::Paragraph(paragraph)) => {
                        paragraph.raw = format!("{}{}", checkbox.raw, paragraph.raw);
                        paragraph.text = format!("{}{}", checkbox.raw, paragraph.text);
                        Some(paragraph.inline_slot)
                    }
                    _ => None,
                };
                if let Some(slot) = slot
                    && let Some(queued) = self.inline_queue.get_mut(slot)
                {
                    queued.tokens.insert(0, token);
                }
            } else {
                entry.tokens.insert(0, token);
            }
        }

        if list.loose {
            for item in &mut list.items {
                if let Token::ListItem(entry) = item {
                    entry.loose = true;
                    for token in &mut entry.tokens {
                        if let Token::Text(text) = token {
                            *token = Token::Paragraph(Paragraph {
                                raw: text.raw.clone(),
                                text: text.text.clone(),
                                tokens: text.tokens.take().unwrap_or_default(),
                                inline_slot: text.inline_slot.unwrap_or_default(),
                            });
                        }
                    }
                }
            }
        }

        Some(Token::List(list))
    }

    /// `html`: a block HTML token.
    pub(crate) fn html(&mut self, src: &str) -> Option<Token> {
        let block = scanners_block::html(src)?;
        let raw = trim_trailing_blank_lines(&src[..block.end]);
        let pre = matches!(block.raw_tag.as_deref(), Some("pre" | "script" | "style"));
        Some(Token::Html(Html {
            raw: raw.clone(),
            in_link: None,
            in_raw_block: None,
            block: true,
            pre: Some(pre),
            text: raw,
        }))
    }

    /// `def`: a link reference definition, recorded in the link table.
    pub(crate) fn def(&mut self, src: &str) -> Option<Token> {
        let block = scanners_block::def(src)?;
        let tag = collapse_spaces(&block.label.to_lowercase());
        let href = unescape_punctuation(strip_angle_brackets(block.href));
        // The scanner reports the span between the title's delimiters, already unquoted.
        let title = block.title.map(unescape_punctuation);
        Some(Token::Def(Def {
            tag,
            raw: rtrim(&src[..block.end], '\n', false),
            href,
            title,
        }))
    }

    /// `table`: a GFM table.
    pub(crate) fn table(&mut self, src: &str) -> Option<Token> {
        let block = scanners_block::table(src)?;
        // The delimiter row must hold a pipe or a colon, otherwise it is a setext heading.
        if !block.delimiter.contains(['|', ':']) {
            return None;
        }
        let headers = split_cells(block.header, None);
        let aligns: Vec<&str> = block
            .delimiter
            .trim_start_matches(['|', ' ', '\t'])
            .trim_end_matches(['|', ' ', '\t'])
            .split('|')
            .map(str::trim)
            .collect();
        let rows: Vec<&str> = match block.body {
            Some(body) if !body.trim().is_empty() => body
                .trim_end_matches([' ', '\t', '\n'])
                .split('\n')
                .collect(),
            _ => Vec::new(),
        };
        if headers.len() != aligns.len() {
            return None;
        }
        let align: Vec<Option<Align>> = aligns.iter().map(|cell| align_of(cell)).collect();
        let header: Vec<TableCell> = headers
            .iter()
            .enumerate()
            .map(|(index, text)| TableCell {
                text: text.clone(),
                tokens: Vec::new(),
                header: true,
                align: align[index],
                inline_slot: self.inline(text),
            })
            .collect();
        let mut table = Table {
            raw: rtrim(&src[..block.end], '\n', false),
            header,
            align,
            rows: Vec::new(),
        };
        let count = table.header.len();
        for row in rows {
            let cells: Vec<TableCell> = split_cells(row, Some(count))
                .into_iter()
                .enumerate()
                .map(|(index, text)| {
                    let inline_slot = self.inline(&text);
                    TableCell {
                        text,
                        tokens: Vec::new(),
                        header: false,
                        align: table.align[index],
                        inline_slot,
                    }
                })
                .collect();
            table.rows.push(cells);
        }
        Some(Token::Table(table))
    }

    /// `paragraph`: a top-level paragraph.
    pub(crate) fn paragraph(&mut self, src: &str) -> Option<Token> {
        // `blockGfm.paragraph` is the only variant that lets a table interrupt.
        let end = scanners_block::paragraph(src, self.options.gfm, false, true)?;
        let raw = &src[..end];
        // `cap[1]` minus one trailing newline, which is what the inline source is.
        let text = raw.strip_suffix('\n').unwrap_or(raw).to_string();
        let inline_slot = self.inline(&text);
        Some(Token::Paragraph(Paragraph {
            raw: raw.to_string(),
            text,
            tokens: Vec::new(),
            inline_slot,
        }))
    }

    /// `text`: one line of block text inside a container.
    pub(crate) fn text(&mut self, src: &str) -> Option<Token> {
        let end = scanners_block::text(src)?;
        let raw = src[..end].to_string();
        let inline_slot = self.inline(&raw);
        Some(Token::Text(Text {
            raw: raw.clone(),
            text: raw,
            escaped: None,
            tokens: Some(Vec::new()),
            inline_slot: Some(inline_slot),
        }))
    }
}

/// `blockquote`: `^( {0,3}> ?(paragraph|[^\n]*)(?:\n|$))+`.
fn blockquote_scan(src: &str, gfm: bool) -> Option<usize> {
    let mut index = 0;
    let mut matched = false;
    while let Some(indent) = leading_up_to_three(&src[index..]) {
        let marker = index + indent;
        if src.as_bytes().get(marker) != Some(&b'>') {
            break;
        }
        let mut after = marker + 1;
        if src.as_bytes().get(after) == Some(&b' ') {
            after += 1;
        }
        // The paragraph alternative is tried first and may swallow lazy continuation lines.
        // `blockquoteParagraph` has the table interrupter stripped, like every `createParagraph`.
        after += match scanners_block::paragraph(&src[after..], gfm, true, false) {
            Some(len) => len,
            None => src[after..].find('\n').unwrap_or(src.len() - after),
        };
        match src.as_bytes().get(after) {
            Some(b'\n') => after += 1,
            Some(_) => break,
            None => {}
        }
        matched = true;
        index = after;
        if index >= src.len() {
            break;
        }
    }
    if matched { Some(index) } else { None }
}

/// `^ {0,3}>`: a line inside a blockquote.
fn blockquote_start(line: &str) -> bool {
    leading_up_to_three(line).is_some_and(|indent| line.as_bytes().get(indent) == Some(&b'>'))
}

/// `blockquoteSetextReplace = /\n {0,3}((?:=+|-+) *)(?=\n|$)/g` → `"\n    $1"`.
///
/// The four spaces keep a setext continuation from being read as a setext heading inside the
/// blockquote, because it is now indented.
fn indent_setext_continuations(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut lines = raw.split('\n');
    if let Some(first) = lines.next() {
        out.push_str(first);
    }
    for line in lines {
        let indent = line.len() - line.trim_start_matches(' ').len();
        if indent > 3 {
            out.push('\n');
            out.push_str(line);
            continue;
        }
        let marker_len = underline_run(line, indent);
        if marker_len == 0 {
            out.push('\n');
            out.push_str(line);
            continue;
        }
        let mut end = indent + marker_len;
        while line.as_bytes().get(end) == Some(&b' ') {
            end += 1;
        }
        if end == line.len() {
            out.push_str("\n    ");
            out.push_str(&line[indent..end]);
        } else {
            out.push('\n');
            out.push_str(line);
        }
    }
    out
}

/// The length of a `=+|-+` run at `index`, if there is one.
fn underline_run(line: &str, index: usize) -> usize {
    let marker = match line.as_bytes().get(index) {
        Some(b'=') => b'=',
        Some(b'-') => b'-',
        _ => return 0,
    };
    let mut end = index;
    while line.as_bytes().get(end) == Some(&marker) {
        end += 1;
    }
    end - index
}

/// `blockquoteSetextReplace2 = /^ {0,3}>[ \t]?/gm` → `''`.
fn strip_blockquote_markers(raw: &str) -> String {
    raw.split('\n')
        .map(|line| {
            let indent = line.len() - line.trim_start_matches(' ').len();
            if indent > 3 || line.as_bytes().get(indent) != Some(&b'>') {
                return line.to_string();
            }
            let mut start = indent + 1;
            if matches!(line.as_bytes().get(start), Some(b' ') | Some(b'\t')) {
                start += 1;
            }
            line[start..].to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `codeRemoveIndent = /^(?: {1,4}| {0,3}\t)/gm`: drop one indentation level from every line.
fn remove_code_indent(raw: &str) -> String {
    raw.split('\n')
        .map(|line| {
            let spaces = line.len() - line.trim_start_matches(' ').len();
            if spaces > 0 {
                &line[spaces.min(4)..]
            } else if let Some(rest) = line.strip_prefix('\t') {
                rest
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `indentCodeCompensation`: strip the opening fence's own indentation from every body line.
fn indent_code_compensation(raw: &str, text: &str) -> String {
    let indent_chars = raw
        .chars()
        .take_while(|&ch| crate::chars::is_space(ch))
        .count();
    let after_indent = char_slice_from(raw, indent_chars);
    if indent_chars == 0 || !after_indent.starts_with("```") {
        return text.to_string();
    }
    text.split('\n')
        .map(|line| {
            let line_indent = line
                .chars()
                .take_while(|&ch| crate::chars::is_space(ch))
                .count();
            if line_indent >= indent_chars {
                char_slice_from(line, indent_chars)
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `align` for one delimiter cell: right, center, left, or none.
fn align_of(cell: &str) -> Option<Align> {
    let starts = cell.starts_with(':');
    let ends = cell.ends_with(':');
    let dashes = cell.trim_matches(':');
    if dashes.is_empty() || !dashes.bytes().all(|byte| byte == b'-') {
        return None;
    }
    match (starts, ends) {
        (true, true) => Some(Align::Center),
        (true, false) => Some(Align::Left),
        (false, true) => Some(Align::Right),
        (false, false) => None,
    }
}

/// `^<(.*)>$` → the inside, for a definition's href.
fn strip_angle_brackets(href: &str) -> &str {
    match href
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
    {
        Some(inner) => inner,
        None => href,
    }
}

/// `listIsTask = /^\[[ xX]\] +\S/`.
fn is_task_item(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 4
        || bytes[0] != b'['
        || bytes[2] != b']'
        || !matches!(bytes[1], b' ' | b'x' | b'X')
    {
        return false;
    }
    let mut index = 3;
    while bytes.get(index) == Some(&b' ') {
        index += 1;
    }
    index > 3
        && bytes
            .get(index)
            .is_some_and(|byte| !byte.is_ascii_whitespace())
}

/// `listReplaceTask = /^\[[ xX]\] +/` → `''`.
fn replace_task_marker(text: &str) -> String {
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'['
        && bytes[2] == b']'
        && matches!(bytes[1], b' ' | b'x' | b'X')
    {
        let mut index = 3;
        while bytes.get(index) == Some(&b' ') {
            index += 1;
        }
        if index > 3 {
            return text[index..].to_string();
        }
    }
    text.to_string()
}

/// `listTaskCheckbox = /\[[ xX]\]/`: the checkbox marker in an item's raw source.
fn find_task_checkbox(raw: &str) -> Option<&str> {
    let bytes = raw.as_bytes();
    for index in 0..bytes.len().saturating_sub(2) {
        if bytes[index] == b'['
            && bytes[index + 2] == b']'
            && matches!(bytes[index + 1], b' ' | b'x' | b'X')
        {
            return Some(&raw[index..index + 3]);
        }
    }
    None
}

/// `anyLine = /\n.*\n/`.
fn any_line(raw: &str) -> bool {
    let Some(first) = raw.find('\n') else {
        return false;
    };
    raw[first + 1..].contains('\n')
}

/// `doubleBlankLine = /\n[ \t]*\n[ \t]*$/`: the source ends with a blank line.
fn has_double_blank_line_end(raw: &str) -> bool {
    let trimmed = raw.trim_end_matches([' ', '\t']);
    let Some(without_last) = trimmed.strip_suffix('\n') else {
        return false;
    };
    without_last.trim_end_matches([' ', '\t']).ends_with('\n')
}

/// The first line of `src`, without its newline.
fn first_line(src: &str) -> &str {
    match src.find('\n') {
        Some(index) => &src[..index],
        None => src,
    }
}

/// `src.substring(line.length + 1)`: drop one line and its newline.
fn skip_line<'a>(src: &'a str, line: &str) -> &'a str {
    let skip = (line.len() + 1).min(src.len());
    &src[skip..]
}

/// The character index of the first character that is not a space.
fn first_non_space(line: &str) -> Option<usize> {
    line.chars().position(|ch| ch != ' ')
}

/// `str.slice(index)` by characters: an index past the end gives `""`.
fn slice_from(text: &str, index: usize) -> &str {
    char_slice_from(text, index)
}

/// `str.slice(index)` by characters.
fn char_slice_from(text: &str, index: usize) -> &str {
    match text.char_indices().nth(index) {
        Some((byte, _)) => &text[byte..],
        None => "",
    }
}

/// JS `String.prototype.trimEnd`.
fn trim_end_str(text: &str) -> String {
    crate::helpers::trim_end(text).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_line_matches_a_bullet_line() {
        let line = list_line("- a\nb", Bullet::Unordered('-')).expect("line");
        assert_eq!(line.len, 4);
        assert_eq!(line.bullet_len, 1);
        assert_eq!(&"- a\nb"[line.rest.0..line.rest.1], " a\n");
        assert!(list_line("1) a", Bullet::Ordered(')')).is_some());
        assert!(list_line("1) a", Bullet::Ordered('.')).is_none());
    }

    #[test]
    fn align_of_reads_colons() {
        assert_eq!(align_of(":--:"), Some(Align::Center));
        assert_eq!(align_of("--:"), Some(Align::Right));
        assert_eq!(align_of(":--"), Some(Align::Left));
        assert_eq!(align_of("---"), None);
    }

    #[test]
    fn indent_cap_clamps_like_the_cached_regex() {
        assert_eq!(indent_cap(0), 0);
        assert_eq!(indent_cap(1), 0);
        assert_eq!(indent_cap(2), 1);
        assert_eq!(indent_cap(4), 3);
        assert_eq!(indent_cap(9), 3);
    }
}
