// String helpers marked's tokenizers use, ported from `src/helpers.ts`.
//
// The originals operate on JS strings, whose indices are UTF-16 code units. Only `expandTabs`
// depends on that: its tab stops advance one column per code point, exactly as the original's
// `for (const char of line)` does, so the port iterates `chars()` and agrees.

/// Remove trailing `c` characters, the equivalent of `str.replace(/c*$/, '')`.
///
/// Ported as a loop rather than a regex for the reason the original gives: `/c*$/` is vulnerable to
/// REDOS. `invert` removes the trailing run of anything that is *not* `c`.
pub(crate) fn rtrim(text: &str, c: char, invert: bool) -> String {
    let mut end = text.len();
    for (index, ch) in text.char_indices().rev() {
        let matches = if invert { ch != c } else { ch == c };
        if !matches {
            break;
        }
        end = index;
    }
    text[..end].to_string()
}

/// Drop trailing blank lines, keeping a single trailing one.
///
/// The original returns the input unchanged when at most one line was blank (`lines.length - end
/// <= 2`), which is what keeps a fenced block's final newline.
pub(crate) fn trim_trailing_blank_lines(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut end = lines.len() as isize - 1;
    while end >= 0 && is_blank_line(lines[end as usize]) {
        end -= 1;
    }
    if lines.len() as isize - end <= 2 {
        return text.to_string();
    }
    if end < 0 {
        return String::new();
    }
    lines[..=end as usize].join("\n")
}

/// JS `/^[ \t]*$/`: a line of spaces and tabs only.
pub(crate) fn is_blank_line(line: &str) -> bool {
    line.bytes().all(|byte| byte == b' ' || byte == b'\t')
}

/// Expand tabs to the next multiple-of-four column, starting at column `indent`.
///
/// The original counts one column per code point, not per display cell, so this matches it.
pub(crate) fn expand_tabs(line: &str, indent: usize) -> String {
    let mut col = indent;
    let mut expanded = String::with_capacity(line.len());
    for ch in line.chars() {
        if ch == '\t' {
            let added = 4 - (col % 4);
            expanded.push_str(&" ".repeat(added));
            col += added;
        } else {
            expanded.push(ch);
            col += 1;
        }
    }
    expanded
}

/// Split a GFM table row into trimmed cells, padding or truncating to `count`.
///
/// An escaped `\|` is a literal pipe, so every cell-delimiting pipe is normalised to ` |` first, as
/// the original's `findPipe` replacement does by counting the backslashes before it.
pub(crate) fn split_cells(row: &str, count: Option<usize>) -> Vec<String> {
    let mut normalised = String::with_capacity(row.len() + 8);
    let mut index = 0;
    while index < row.len() {
        let ch = row[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        if ch != '|' {
            normalised.push(ch);
            index += ch.len_utf8();
            continue;
        }
        // Odd number of backslashes means this pipe is escaped: leave it alone.
        let mut backslashes = 0;
        for previous in row[..index].chars().rev() {
            if previous != '\\' {
                break;
            }
            backslashes += 1;
        }
        if backslashes % 2 == 1 {
            normalised.push('|');
        } else {
            normalised.push_str(" |");
        }
        index += 1;
    }

    let mut cells: Vec<String> = normalised.split(" |").map(str::to_string).collect();

    // A first or last cell with no adjacent pipe is not a cell.
    if cells.first().is_some_and(|cell| cell.trim().is_empty()) {
        cells.remove(0);
    }
    if cells.last().is_some_and(|cell| cell.trim().is_empty()) {
        cells.pop();
    }

    if let Some(count) = count
        && count > 0
    {
        if cells.len() > count {
            cells.truncate(count);
        } else {
            while cells.len() < count {
                cells.push(String::new());
            }
        }
    }

    cells
        .into_iter()
        .map(|cell| cell.trim().replace("\\|", "|"))
        .collect()
}

/// Collapse every whitespace run to one space, the `multipleSpaceGlobal` replacement.
pub(crate) fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for ch in text.chars() {
        if crate::chars::is_space(ch) {
            in_space = true;
            continue;
        }
        if in_space && !out.is_empty() {
            out.push(' ');
        }
        in_space = false;
        out.push(ch);
    }
    out
}

/// `replace(anyPunctuation, '$1')`: drop a backslash that escapes a punctuation or symbol
/// character, leaving every other backslash alone.
pub(crate) fn unescape_punctuation(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.clone().next()
            && crate::chars::is_punct_or_symbol(next)
        {
            chars.next();
            out.push(next);
            continue;
        }
        out.push(ch);
    }
    out
}

/// Trim JS whitespace from both ends, the `String.prototype.trim` marked relies on.
pub(crate) fn trim(text: &str) -> &str {
    text.trim_matches(|ch: char| crate::chars::is_space(ch))
}

/// Trim trailing JS whitespace.
pub(crate) fn trim_end(text: &str) -> &str {
    text.trim_end_matches(|ch: char| crate::chars::is_space(ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtrim_removes_only_the_trailing_run() {
        assert_eq!(rtrim("a##", '#', false), "a");
        assert_eq!(rtrim("##", '#', false), "");
        assert_eq!(rtrim("a#b#", '#', false), "a#b");
    }

    #[test]
    fn trim_trailing_blank_lines_keeps_one() {
        assert_eq!(trim_trailing_blank_lines("x\n\n\n"), "x");
        assert_eq!(trim_trailing_blank_lines("x\n\n"), "x");
        assert_eq!(trim_trailing_blank_lines("x\n"), "x\n");
        assert_eq!(trim_trailing_blank_lines("x"), "x");
    }

    #[test]
    fn split_cells_handles_padding_and_escapes() {
        assert_eq!(split_cells("| a | b |", None), vec!["a", "b"]);
        assert_eq!(split_cells("a | b", None), vec!["a", "b"]);
        assert_eq!(split_cells("| a |", Some(2)), vec!["a", ""]);
        assert_eq!(split_cells("| a\\|b |", None), vec!["a|b"]);
    }

    #[test]
    fn expand_tabs_uses_four_column_stops() {
        assert_eq!(expand_tabs("\tx", 0), "    x");
        assert_eq!(expand_tabs("a\tb", 0), "a   b");
    }
}
