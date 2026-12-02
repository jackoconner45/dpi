// Removing terminal escape sequences from text that a model or a log will read.
//
// `utils/ansi.ts`, which carries `ansi-regex`/`strip-ansi` (MIT, Sindre Sorhus). The original is two
// expressions; the port is a scanner that recognises the same two shapes, because the crate has no
// regular-expression dependency:
//
//   * **OSC**: `ESC ]` up to the first string terminator (BEL, `ESC \`, or U+009C). Lazy, so the
//     first terminator ends it.
//   * **CSI**: an introducer (`ESC [` or U+009B) with an optional private prefix from `< = >` or a
//     run of intermediate bytes, then optional parameters, then one final byte from
//     `[\dA-PR-TZcf-nq-uy=><~]`. Greedy with backtracking, which is why a parameter run that ends in
//     a digit can lose that digit to the final byte.
//
// Two consequences of the shapes are visible on real output and are preserved: a private prefix is
// accepted only directly after a real CSI introducer, so `ESC[<35;59;1M` (an SGR mouse report) is
// removed whole and a bare `ESC =` (keypad mode) keeps the digits after it; and an OSC that never
// terminates is not removed at all.

/// The escape character, which starts every 7-bit sequence.
const ESC: char = '\u{1B}';

/// The 8-bit CSI introducer.
const CSI: char = '\u{9B}';

/// The 8-bit string terminator.
const ST8: char = '\u{9C}';

/// The longest unfinished sequence held back while streaming; longer ones are processed as-is.
const MAX_PENDING_ANSI_LENGTH: usize = 256;

/// Streamed text split into the part that is safe to process now and a trailing unfinished sequence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitIncompleteAnsi {
    /// Text with no unfinished sequence at its end.
    pub complete: String,
    /// The trailing unfinished sequence, to prepend to the next chunk.
    pub pending: String,
}

/// Splits streamed text into a safe prefix and a trailing unfinished escape sequence.
///
/// An escape sequence cut in half by a chunk boundary must not be removed, and must not reach the
/// display half-stripped either: the caller prepends `pending` to the next chunk.
#[must_use]
pub fn split_incomplete_ansi_suffix(value: &str) -> SplitIncompleteAnsi {
    if !contains_introducer(value) {
        return SplitIncompleteAnsi {
            complete: value.to_owned(),
            pending: String::new(),
        };
    }
    let chars: Vec<char> = value.chars().collect();
    let window_start = pending_window_start(&chars);
    let window = &chars[window_start..];
    for offset in 0..window.len() {
        if unfinished_osc_to_end(window, offset) || unfinished_csi_to_end(window, offset) {
            return SplitIncompleteAnsi {
                complete: chars[..window_start + offset].iter().collect(),
                pending: window[offset..].iter().collect(),
            };
        }
    }
    SplitIncompleteAnsi {
        complete: value.to_owned(),
        pending: String::new(),
    }
}

/// Removes every complete escape sequence from `value`.
///
/// An unfinished sequence at the end is left alone, as the original's expression leaves it: the
/// remaining bytes of a sequence that has not arrived yet are not the caller's to delete.
#[must_use]
pub fn strip_ansi(value: &str) -> String {
    if !contains_introducer(value) {
        return value.to_owned();
    }
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < chars.len() {
        if let Some(end) = complete_sequence_end(&chars, index) {
            index = end;
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// Whether the text holds anything that could start an escape sequence.
fn contains_introducer(value: &str) -> bool {
    value.contains(ESC) || value.contains(CSI)
}

/// The end of the escape sequence starting at `start`, when a complete one does.
fn complete_sequence_end(chars: &[char], start: usize) -> Option<usize> {
    osc_end(chars, start).or_else(|| csi_end(chars, start))
}

/// The end of the OSC sequence starting at `start`, which needs a terminator.
fn osc_end(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&ESC) || chars.get(start + 1) != Some(&']') {
        return None;
    }
    let mut index = start + 2;
    while index < chars.len() {
        if let Some(length) = string_terminator_length(chars, index) {
            return Some(index + length);
        }
        index += 1;
    }
    None
}

/// The end of the CSI sequence starting at `start`, which needs a final byte.
fn csi_end(chars: &[char], start: usize) -> Option<usize> {
    let first = *chars.get(start)?;
    if !is_introducer(first) {
        return None;
    }
    // A private prefix is accepted only directly after a real CSI introducer.
    if let Some(prefix_at) = private_prefix_position(chars, start) {
        if chars
            .get(prefix_at)
            .is_some_and(|next| matches!(next, '<' | '=' | '>'))
        {
            if let Some(end) = parameters_then_final(chars, prefix_at + 1) {
                return Some(end);
            }
        }
    }
    let mut run = start + 1;
    while chars
        .get(run)
        .is_some_and(|character| is_intermediate(*character))
    {
        run += 1;
    }
    // Intermediate bytes are never digits nor final bytes, so the longest run is the only run that
    // can reach a final byte; the loop states that without relying on it.
    for after in (start + 1..=run).rev() {
        if let Some(end) = parameters_then_final(chars, after) {
            return Some(end);
        }
    }
    None
}

/// The end of an optional parameter group followed by one final byte.
///
/// The parameters are greedy, so the candidate end that the expression tries first is the longest;
/// a shorter one is only reached when no final byte follows the longest.
fn parameters_then_final(chars: &[char], start: usize) -> Option<usize> {
    let mut ends = parameter_ends(chars, start);
    ends.sort_unstable();
    ends.dedup();
    ends.into_iter()
        .rev()
        .find(|end| {
            chars
                .get(*end)
                .is_some_and(|character| is_final(*character))
        })
        .map(|end| end + 1)
}

/// Every position the optional parameter group can end at, given that it starts at `start`.
///
/// The group is `\d{1,4}(?:[;:]\d{0,4})*`, and it may match nothing at all. A position is visited
/// once, so a long parameter chain costs linear time rather than the expression's backtracking
/// tree.
fn parameter_ends(chars: &[char], start: usize) -> Vec<usize> {
    let mut seen = vec![false; chars.len() + 1];
    let mut ends = Vec::new();
    let mut stack = Vec::new();
    for count in 0..=digit_run(chars, start, 4) {
        stack.push(start + count);
    }
    while let Some(position) = stack.pop() {
        if seen[position] {
            continue;
        }
        seen[position] = true;
        ends.push(position);
        if chars
            .get(position)
            .is_some_and(|character| matches!(character, ';' | ':'))
        {
            for count in 0..=digit_run(chars, position + 1, 4) {
                stack.push(position + 1 + count);
            }
        }
    }
    ends
}

/// How many ASCII digits start at `start`, capped at `limit`.
fn digit_run(chars: &[char], start: usize, limit: usize) -> usize {
    let mut count = 0;
    while count < limit && chars.get(start + count).is_some_and(char::is_ascii_digit) {
        count += 1;
    }
    count
}

/// Whether an OSC that starts at `start` runs to the end of the window without a terminator.
///
/// The body is `(?:[^\u0007\u009C\u001B]|ESC(?!\\))*`, so an escape is allowed only when a backslash
/// does not follow it, and any terminator byte means the sequence is complete after all.
fn unfinished_osc_to_end(chars: &[char], start: usize) -> bool {
    if chars.get(start) != Some(&ESC) || chars.get(start + 1) != Some(&']') {
        return false;
    }
    let mut index = start + 2;
    while index < chars.len() {
        match chars[index] {
            '\u{7}' | ST8 => return false,
            ESC => {
                if chars.get(index + 1) == Some(&'\\') {
                    return false;
                }
                index += 1;
            }
            _ => index += 1,
        }
    }
    true
}

/// Whether a CSI introducer at `start` consumes the rest of the window without a final byte.
fn unfinished_csi_to_end(chars: &[char], start: usize) -> bool {
    let Some(first) = chars.get(start).copied() else {
        return false;
    };
    if !is_introducer(first) {
        return false;
    }
    if let Some(prefix_at) = private_prefix_position(chars, start) {
        if chars
            .get(prefix_at)
            .is_some_and(|next| matches!(next, '<' | '=' | '>'))
            && parameters_to_end(chars, prefix_at + 1)
        {
            return true;
        }
    }
    let mut run = start + 1;
    while chars
        .get(run)
        .is_some_and(|character| is_intermediate(*character))
    {
        run += 1;
    }
    for after in (start + 1..=run).rev() {
        if parameters_to_end(chars, after) {
            return true;
        }
    }
    false
}

/// Whether the optional parameter group at `start` consumes everything that is left.
fn parameters_to_end(chars: &[char], start: usize) -> bool {
    start == chars.len() || parameter_ends(chars, start).contains(&chars.len())
}

/// The length of the string terminator at `index`, when one starts there.
fn string_terminator_length(chars: &[char], index: usize) -> Option<usize> {
    match chars.get(index) {
        Some('\u{7}') | Some(&ST8) => Some(1),
        Some(&ESC) if chars.get(index + 1) == Some(&'\\') => Some(2),
        _ => None,
    }
}

/// Whether a character is a CSI introducer: the 7-bit or the 8-bit one.
fn is_introducer(character: char) -> bool {
    character == ESC || character == CSI
}

/// The position of a CSI's private prefix, when the introducer is a real CSI (`ESC [` or U+009B).
///
/// A bare `ESC` is an intermediate-byte carrier, not a CSI introducer: `ESC =` is a keypad mode, and
/// the expression must not read the digits after it as parameters.
fn private_prefix_position(chars: &[char], start: usize) -> Option<usize> {
    match (chars.get(start), chars.get(start + 1)) {
        (Some(&ESC), Some(&'[')) => Some(start + 2),
        (Some(&CSI), _) => Some(start + 1),
        _ => None,
    }
}

/// Whether a character is one of the intermediate bytes a CSI may carry.
fn is_intermediate(character: char) -> bool {
    matches!(character, '[' | ']' | '(' | ')' | '#' | ';' | '?')
}

/// Whether a character can be a CSI's final byte.
fn is_final(character: char) -> bool {
    matches!(character,
        '0'..='9'
        | 'A'..='P'
        | 'R'..='T'
        | 'Z'
        | 'c'
        | 'f'..='n'
        | 'q'..='u'
        | 'y'
        | '='
        | '>'
        | '<'
        | '~')
}

/// Where the 256-unit window that may hold an unfinished sequence starts.
///
/// The original measures in UTF-16 code units; here the boundary is moved out to the start of the
/// character that contains it, so the window can be one unit longer but never splits a character.
fn pending_window_start(chars: &[char]) -> usize {
    let mut units = 0;
    for (index, character) in chars.iter().enumerate().rev() {
        units += character.len_utf16();
        if units >= MAX_PENDING_ANSI_LENGTH {
            return index;
        }
    }
    0
}
