// Inline-level scanners, one function per rule marked writes as `rules.inline.*`.
//
// Every scanner takes the inline source as `&[char]` and is anchored at index 0, because the
// lexer always calls it on the remainder of the string. Working in characters rather than bytes is
// what lets the ports of marked's `slice`, `lastIndex` and `[...match].length` line up: those are
// UTF-16 code units in JavaScript, and every place they matter here is a delimiter (`*`, `_`, `~`)
// or a single code point.
//
// The emphasis and strikethrough patterns are in `delimiters.rs`; the `text` rule and the
// `_backpedal` loop are here because they are the ones with a lazy quantifier that decides where a
// token ends.

use crate::chars::is_space;

/// The ASCII punctuation `escape` accepts: `[!"#$%&'()*+,\-./:;<=>?@\[\]\\^_`{|}~]`.
const ESCAPABLE: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~";

/// `escape`: `^\\([!"#$%&'()*+,\-./:;<=>?@\[\]\\^_`{|}~])`.
pub(crate) fn escape(src: &[char]) -> Option<usize> {
    if src.first() != Some(&'\\') {
        return None;
    }
    let next = *src.get(1)?;
    ESCAPABLE.contains(next).then_some(2)
}

/// `autolink`: `^<(scheme:[^\s\x00-\x1f<>]*|email)>`.
pub(crate) struct Autolink {
    pub len: usize,
    /// The `(@)` capture participated, so the link is an email address.
    pub is_email: bool,
    /// The span of `cap[1]`, the link text.
    pub text: (usize, usize),
}

pub(crate) fn autolink(src: &[char]) -> Option<Autolink> {
    if src.first() != Some(&'<') {
        return None;
    }
    // `scheme`: `[a-zA-Z][a-zA-Z0-9+.-]{1,31}` then `:`.
    let mut index = 1;
    if src.get(index).is_some_and(|ch| ch.is_ascii_alphabetic()) {
        index += 1;
        let mut length = 1;
        while length < 32
            && src
                .get(index)
                .is_some_and(|&ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'))
        {
            index += 1;
            length += 1;
        }
        if length >= 2 && src.get(index) == Some(&':') {
            index += 1;
            while let Some(&ch) = src.get(index) {
                if is_space(ch) || ch < '\u{20}' || matches!(ch, '<' | '>') {
                    break;
                }
                index += 1;
            }
            if src.get(index) == Some(&'>') {
                return Some(Autolink {
                    len: index + 1,
                    is_email: false,
                    text: (1, index),
                });
            }
        }
    }
    let email_end = email_end(src, 1, EmailRule::Autolink)?;
    if src.get(email_end) == Some(&'>') {
        return Some(Autolink {
            len: email_end + 1,
            is_email: true,
            text: (1, email_end),
        });
    }
    None
}

/// Which of the two email shapes a scan expects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EmailRule {
    /// Autolink: `[a-zA-Z0-9.!#$%&'*+/=?^_`{|}~-]+(@)[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?(\.[…])+(?![-_])`
    Autolink,
    /// Bare URL: `[A-Za-z0-9._+-]+(@)[a-zA-Z0-9-_]+(\.[a-zA-Z0-9-_]*[a-zA-Z0-9])+(?![-_])`
    Url,
}

/// The end of an email address starting at `start`, if one matches there.
fn email_end(src: &[char], start: usize, rule: EmailRule) -> Option<usize> {
    let mut index = start;
    match rule {
        EmailRule::Autolink => {
            while src.get(index).is_some_and(|&ch| {
                ch.is_ascii_alphanumeric()
                    || matches!(
                        ch,
                        '.' | '!'
                            | '#'
                            | '$'
                            | '%'
                            | '&'
                            | '\''
                            | '*'
                            | '+'
                            | '/'
                            | '='
                            | '?'
                            | '^'
                            | '_'
                            | '`'
                            | '{'
                            | '|'
                            | '}'
                            | '~'
                            | '-'
                    )
            }) {
                index += 1;
            }
        }
        EmailRule::Url => {
            while src.get(index).is_some_and(|&ch| {
                ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '+' | '-')
            }) {
                index += 1;
            }
        }
    }
    if index == start || src.get(index) != Some(&'@') {
        return None;
    }
    index += 1;
    // The first label, then one or more `.label` groups.
    let label_end = domain_label_end(src, index, rule)?;
    index = label_end;
    let mut dots = 0;
    loop {
        if src.get(index) != Some(&'.') {
            break;
        }
        let label_start = index + 1;
        let Some(end) = domain_label_end(src, label_start, rule) else {
            break;
        };
        index = end;
        dots += 1;
    }
    if dots == 0 {
        return None;
    }
    // `(?![-_])`
    if src.get(index).is_some_and(|&ch| ch == '-' || ch == '_') {
        return None;
    }
    Some(index)
}

/// One domain label: `[a-zA-Z0-9]([a-zA-Z0-9-]{0,61}[a-zA-Z0-9])?` for an autolink, and a looser
/// `[a-zA-Z0-9-_]+` with a mandatory final `[a-zA-Z0-9]` for a bare URL.
fn domain_label_end(src: &[char], start: usize, rule: EmailRule) -> Option<usize> {
    match rule {
        EmailRule::Autolink => {
            if !src.get(start).is_some_and(|ch| ch.is_ascii_alphanumeric()) {
                return None;
            }
            let mut index = start + 1;
            let mut inner = 0;
            while inner < 61
                && src
                    .get(index)
                    .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == '-')
            {
                index += 1;
                inner += 1;
            }
            // The optional tail ends on an alphanumeric; backtrack one if it did not.
            if index > start + 1 && src.get(index - 1).is_some_and(|&ch| ch == '-') {
                index -= 1;
            }
            Some(index)
        }
        EmailRule::Url => {
            let mut index = start;
            while src
                .get(index)
                .is_some_and(|&ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
            {
                index += 1;
            }
            if index == start || !src[index - 1].is_ascii_alphanumeric() {
                return None;
            }
            Some(index)
        }
    }
}

/// `url`: `^((protocol)://|www\.)(?:[a-zA-Z0-9\-]+\.?)+[^\s<]*|^email`.
pub(crate) struct BareUrl {
    pub len: usize,
    pub is_email: bool,
    /// `cap[1] === 'www.'`, which decides the `http://` prefix.
    pub is_www: bool,
}

pub(crate) fn url(src: &[char]) -> Option<BareUrl> {
    if let Some((prefix_len, is_www)) = url_prefix(src) {
        let mut index = prefix_len;
        // `(?:[a-zA-Z0-9\-]+\.?)+`: at least one label, so `www.!!!` is not a URL.
        let mut labels = 0;
        loop {
            let label_start = index;
            while src
                .get(index)
                .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == '-')
            {
                index += 1;
            }
            if index == label_start {
                break;
            }
            labels += 1;
            if src.get(index) == Some(&'.') {
                index += 1;
            }
        }
        if labels > 0 {
            // `[^\s<]*`
            while let Some(&ch) = src.get(index) {
                if is_space(ch) || ch == '<' {
                    break;
                }
                index += 1;
            }
            return Some(BareUrl {
                len: index,
                is_email: false,
                is_www,
            });
        }
    }
    let end = email_end(src, 0, EmailRule::Url)?;
    Some(BareUrl {
        len: end,
        is_email: true,
        is_www: false,
    })
}

/// `(protocol)://|www\.` at the start of `src`: its length and whether it is `www.`.
fn url_prefix(src: &[char]) -> Option<(usize, bool)> {
    if src.starts_with(&['w', 'w', 'w', '.']) {
        return Some((4, true));
    }
    for protocol in ["https", "http", "ftp"] {
        // Compared in place: collecting the protocol into a `Vec<char>` here allocated on every call,
        // and the text scan calls this for every character it reads.
        if protocol_at(src, 0, protocol) {
            return Some((protocol.len() + 3, false));
        }
    }
    None
}

/// Whether `protocol`, case-insensitively, then `://` sits at `index`.
fn protocol_at(src: &[char], index: usize, protocol: &str) -> bool {
    let length = protocol.len();
    if src.len() < index + length + 3 {
        return false;
    }
    let matches = protocol
        .chars()
        .zip(&src[index..index + length])
        .all(|(expected, &actual)| actual.eq_ignore_ascii_case(&expected));
    matches && src[index + length..index + length + 3] == [':', '/', '/']
}

/// `_backpedal`: `(?:[^?!.,:;*_'"~()&]+|\([^)]*\)|&(?![a-zA-Z0-9]+;$)|[?!.,:;*_'"~)]+(?!$))+`.
///
/// The lexer applies it repeatedly until it stops changing, which trims a trailing punctuation
/// run and keeps balanced parentheses. The scan records every end position the repetition can
/// reach and returns the largest, which is what the greedy regex finds; when the source starts
/// with punctuation the pattern cannot match at index 0, and `exec` starts further in.
pub(crate) fn backpedal(src: &[char]) -> (usize, usize) {
    for start in 0..src.len() {
        let end = backpedal_from(src, start);
        if end > start {
            return (start, end);
        }
    }
    (0, 0)
}

/// The longest end the repetition reaches when it starts at `start`.
fn backpedal_from(src: &[char], start: usize) -> usize {
    let mut reachable = vec![false; src.len() + 1];
    reachable[start] = true;
    let mut longest = start;
    for index in start..=src.len() {
        if !reachable[index] {
            continue;
        }
        longest = index.max(longest);
        let Some(&ch) = src.get(index) else {
            continue;
        };
        // `[^?!.,:;*_'"~()&]+`: every prefix of the run can be the one the repetition stops at.
        if !matches!(
            ch,
            '?' | '!' | '.' | ',' | ':' | ';' | '*' | '_' | '\'' | '"' | '~' | '(' | ')' | '&'
        ) {
            let mut end = index;
            while let Some(&next) = src.get(end) {
                if matches!(
                    next,
                    '?' | '!'
                        | '.'
                        | ','
                        | ':'
                        | ';'
                        | '*'
                        | '_'
                        | '\''
                        | '"'
                        | '~'
                        | '('
                        | ')'
                        | '&'
                ) {
                    break;
                }
                end += 1;
            }
            reachable[index + 1..=end].fill(true);
            continue;
        }
        // `\([^)]*\)`
        if ch == '('
            && let Some(offset) = src[index + 1..].iter().position(|&next| next == ')')
        {
            reachable[index + 1 + offset + 1] = true;
        }
        // `&(?![a-zA-Z0-9]+;$)` — the lookahead is anchored at the end of the whole string.
        if ch == '&' {
            let rest = &src[index + 1..];
            let digits = rest
                .iter()
                .take_while(|ch| ch.is_ascii_alphanumeric())
                .count();
            let at_end =
                index + 1 + digits + 1 == src.len() && src.get(index + 1 + digits) == Some(&';');
            if !at_end {
                reachable[index + 1] = true;
            }
        }
        // `[?!.,:;*_'"~)]+(?!$)`
        if matches!(
            ch,
            '?' | '!' | '.' | ',' | ':' | ';' | '*' | '_' | '\'' | '"' | '~' | ')'
        ) {
            let mut end = index;
            while src.get(end).is_some_and(|&next| {
                matches!(
                    next,
                    '?' | '!' | '.' | ',' | ':' | ';' | '*' | '_' | '\'' | '"' | '~' | ')'
                )
            }) {
                end += 1;
            }
            // `(?!$)` keeps the run from reaching the end of the source.
            let limit = end.min(src.len().saturating_sub(1));
            if limit > index {
                reachable[index + 1..=limit].fill(true);
            }
        }
    }
    longest
}

/// `link`: `^!?\[(label)\]\(\s*(href)(?:(?:[ \t]+(?:\n[ \t]*)?|\n[ \t]*)(title))?\s*\)`.
pub(crate) struct Link {
    /// Length of the whole match in characters.
    pub len: usize,
    pub label: (usize, usize),
    pub href: (usize, usize),
    pub title: Option<(usize, usize)>,
}

pub(crate) fn link(src: &[char]) -> Option<Link> {
    let mut index = 0;
    if src.first() == Some(&'!') {
        index = 1;
    }
    if src.get(index) != Some(&'[') {
        return None;
    }
    let label_start = index + 1;
    let label_end = inline_label_end(src, label_start, '(')?;
    if src.get(label_end) != Some(&']') || src.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let mut index = label_end + 2;
    // `\s*`
    while src.get(index).is_some_and(|&ch| is_space(ch)) {
        index += 1;
    }
    let href_start = index;
    let greedy = href_end(src, index)?;
    // The href run is greedy, but the regex engine backtracks it until the optional title and the
    // closing parenthesis fit, which is what makes `[a](/x)` keep `/x` and drop nothing.
    let mut candidate = Some(greedy);
    while let Some(end) = candidate {
        if let Some((title, len)) = link_tail(src, end) {
            return Some(Link {
                len,
                label: (label_start, label_end),
                href: (href_start, end),
                title,
            });
        }
        candidate = if end > href_start {
            Some(end - 1)
        } else {
            None
        };
    }
    None
}

/// `(?:(?:[ \t]+(?:\n[ \t]*)?|\n[ \t]*)(title))?\s*\)` at `start`: the title and the length
/// of the whole link, or `None` when the tail does not fit there.
fn link_tail(src: &[char], start: usize) -> Option<(Option<(usize, usize)>, usize)> {
    if let Some((span, after_title)) = link_title(src, start) {
        let mut index = after_title;
        while src.get(index).is_some_and(|&ch| is_space(ch)) {
            index += 1;
        }
        if src.get(index) == Some(&')') {
            return Some((Some(span), index + 1));
        }
    }
    let mut index = start;
    while src.get(index).is_some_and(|&ch| is_space(ch)) {
        index += 1;
    }
    (src.get(index) == Some(&')')).then_some((None, index + 1))
}

/// `<(?:\\[\s\S]|[^\n<>\\])+>|[^ \t\n\x00-\x1f]+|(?=\))` at `start`.
fn href_end(src: &[char], start: usize) -> Option<usize> {
    if src.get(start) == Some(&'<') {
        let mut index = start + 1;
        let mut any = false;
        while let Some(&ch) = src.get(index) {
            if ch == '>' {
                return if any { Some(index + 1) } else { None };
            }
            if ch == '\\' {
                index += 1;
                let next = *src.get(index)?;
                if next == '\n' {
                    index += 1;
                    continue;
                }
                index += 1;
                any = true;
                continue;
            }
            if matches!(ch, '\n' | '<' | '\\') {
                return None;
            }
            index += 1;
            any = true;
        }
        return None;
    }
    let mut index = start;
    while let Some(&ch) = src.get(index) {
        if is_space(ch) || ch < '\u{20}' {
            break;
        }
        index += 1;
    }
    if index > start {
        return Some(index);
    }
    src.get(index).filter(|&&ch| ch == ')').map(|_| index)
}

/// `(?:(?:[ \t]+(?:\n[ \t]*)?|\n[ \t]*)(title))?` at `start`: the title span and the index after it.
fn link_title(src: &[char], start: usize) -> Option<((usize, usize), usize)> {
    let mut index = start;
    let mut spaces = 0;
    while matches!(src.get(index), Some(&' ') | Some(&'\t')) {
        index += 1;
        spaces += 1;
    }
    let mut after_newline = false;
    if src.get(index) == Some(&'\n') {
        index += 1;
        while matches!(src.get(index), Some(&' ') | Some(&'\t')) {
            index += 1;
        }
        after_newline = true;
    } else if spaces > 0 {
        // `[ \t]+` matched and the optional newline did not.
    } else {
        return None;
    }
    let _ = after_newline;
    let (span, end) = inline_title(src, index)?;
    Some((span, end))
}

/// `"(?:\"?|[^"\\])*"|'(?:\\'?|[^'\\])*'|\((?:\\\)?|[^)\\])*\)` at `start`.
fn inline_title(src: &[char], start: usize) -> Option<((usize, usize), usize)> {
    let close = match src.get(start)? {
        '"' => '"',
        '\'' => '\'',
        '(' => ')',
        _ => return None,
    };
    let mut index = start + 1;
    while let Some(&ch) = src.get(index) {
        if ch == '\\' {
            index += 1;
            src.get(index)?;
            index += 1;
            continue;
        }
        if ch == close {
            return Some(((start + 1, index), index + 1));
        }
        index += 1;
    }
    None
}

/// `_inlineLabel`: `(?:\[(?:\\.|[^\[\]\\])*\]|\\.|`+(?!`)[^`]*?`+(?!`)|``+(?=\])|[^\[\]\\`])*?`.
///
/// Lazy, so it stops at the first `]` followed by `next` (the character the rest of the pattern
/// needs); a nested `[...]` is consumed whole.
fn inline_label_end(src: &[char], start: usize, next: char) -> Option<usize> {
    let mut index = start;
    while index < src.len() {
        match src[index] {
            '\\' => {
                index += 1;
                src.get(index)?;
                index += 1;
            }
            '`' => {
                let mut run = 0;
                while src.get(index + run) == Some(&'`') {
                    run += 1;
                }
                // The code-span alternative: a closing backtick run of its own.
                let mut scan = index + run;
                let mut closed = None;
                while scan < src.len() {
                    if src[scan] == '`' {
                        closed = Some(scan);
                        break;
                    }
                    scan += 1;
                }
                match closed {
                    Some(close_start) => {
                        let mut close_run = 0;
                        while src.get(close_start + close_run) == Some(&'`') {
                            close_run += 1;
                        }
                        index = close_start + close_run;
                    }
                    None => {
                        // ` ``+(?=\]) `
                        if run >= 2 && src.get(index + run) == Some(&']') {
                            index += run;
                        } else {
                            return None;
                        }
                    }
                }
            }
            '[' => {
                let mut scan = index + 1;
                let mut closed = false;
                while let Some(&ch) = src.get(scan) {
                    if ch == '\\' {
                        scan += 1;
                        src.get(scan)?;
                        scan += 1;
                        continue;
                    }
                    if ch == '[' {
                        return None;
                    }
                    if ch == ']' {
                        closed = true;
                        break;
                    }
                    scan += 1;
                }
                if !closed {
                    return None;
                }
                index = scan + 1;
            }
            ']' => {
                return if src.get(index + 1) == Some(&next) {
                    Some(index)
                } else {
                    None
                };
            }
            _ => index += 1,
        }
    }
    None
}

/// `reflink`: `^!?\[(label)\]\[(ref)\]`.
pub(crate) struct RefLink {
    pub len: usize,
    pub label: (usize, usize),
    pub reference: (usize, usize),
}

pub(crate) fn reflink(src: &[char]) -> Option<RefLink> {
    let mut index = 0;
    if src.first() == Some(&'!') {
        index = 1;
    }
    if src.get(index) != Some(&'[') {
        return None;
    }
    let label_start = index + 1;
    let label_end = inline_label_end(src, label_start, '[')?;
    if src.get(label_end) != Some(&']') || src.get(label_end + 1) != Some(&'[') {
        return None;
    }
    let reference_start = label_end + 2;
    let reference_end = block_label_end(src, reference_start)?;
    if src.get(reference_end) != Some(&']') {
        return None;
    }
    Some(RefLink {
        len: reference_end + 1,
        label: (label_start, label_end),
        reference: (reference_start, reference_end),
    })
}

/// `nolink`: `^!?\[(ref)\](?:\[\])?`.
pub(crate) fn nolink(src: &[char]) -> Option<RefLink> {
    let mut index = 0;
    if src.first() == Some(&'!') {
        index = 1;
    }
    if src.get(index) != Some(&'[') {
        return None;
    }
    let reference_start = index + 1;
    let reference_end = block_label_end(src, reference_start)?;
    if src.get(reference_end) != Some(&']') {
        return None;
    }
    let mut len = reference_end + 1;
    if src.get(len) == Some(&'[') && src.get(len + 1) == Some(&']') {
        len += 2;
    }
    Some(RefLink {
        len,
        label: (reference_start, reference_end),
        reference: (reference_start, reference_end),
    })
}

/// `_blockLabel`: `(?!\s*\])(?:\\[\s\S]|[^\[\]\\])+`.
fn block_label_end(src: &[char], start: usize) -> Option<usize> {
    let mut end = start;
    while let Some(&ch) = src.get(end) {
        match ch {
            '\\' => {
                end += 1;
                src.get(end)?;
                end += 1;
            }
            '[' | ']' => break,
            _ => end += 1,
        }
    }
    if end == start {
        return None;
    }
    // `(?!\s*\])` at the start rejects a whitespace-only label.
    if src[start..end].iter().all(|&ch| is_space(ch)) {
        return None;
    }
    Some(end)
}

/// `code`: `^(`+)([^`]|[^`][\s\S]*?[^`])\1(?!`)`.
pub(crate) struct Codespan {
    pub len: usize,
    /// The span of `cap[2]`, before the space handling the tokenizer applies.
    pub text: (usize, usize),
}

pub(crate) fn codespan(src: &[char]) -> Option<Codespan> {
    let mut run = 0;
    while src.get(run) == Some(&'`') {
        run += 1;
    }
    if run == 0 {
        return None;
    }
    // Find a backtick run of exactly `run` characters, not followed by another backtick, with at
    // least one character before it for group 2.
    let mut index = run;
    while index < src.len() {
        if src[index] == '`' {
            let start = index;
            let mut length = 0;
            while src.get(index + length) == Some(&'`') {
                length += 1;
            }
            if length == run && start > run && src.get(index + length) != Some(&'`') {
                return Some(Codespan {
                    len: index + length,
                    text: (run, start),
                });
            }
            index += length;
            continue;
        }
        index += 1;
    }
    None
}

/// `br`: `^( {2,}|\\)\n(?!\s*$)`, with `{2,}` relaxed to `*` when `breaks` is on.
pub(crate) fn br(src: &[char], breaks: bool) -> Option<usize> {
    let mut index = 0;
    while src.get(index) == Some(&' ') {
        index += 1;
    }
    if index > 0 && (breaks || index >= 2) && src.get(index) == Some(&'\n') {
        return after_hard_break(src, index);
    }
    if src.first() == Some(&'\\') && src.get(1) == Some(&'\n') {
        return after_hard_break(src, 1);
    }
    None
}

/// `\n(?!\s*$)` at the newline `index`: a break that is not the last thing in the source.
fn after_hard_break(src: &[char], index: usize) -> Option<usize> {
    let rest = &src[index + 1..];
    if rest.iter().all(|&ch| is_space(ch)) {
        return None;
    }
    Some(index + 1)
}

/// `del`: `^(~~)(?=[^\s~])((?:\\.|[^\\])*?(?:\\.|[^\s~\\]))\1(?=[^~]|$)`, the TUI's strict
/// strikethrough rule.
pub(crate) struct StrictDel {
    pub len: usize,
    pub text: (usize, usize),
}

pub(crate) fn strict_del(src: &[char]) -> Option<StrictDel> {
    if src.first() != Some(&'~') || src.get(1) != Some(&'~') {
        return None;
    }
    let opening = 2;
    if src
        .get(opening)
        .is_none_or(|ch| is_space(*ch) || *ch == '~')
    {
        return None;
    }
    let mut index = opening;
    while index < src.len() {
        // A backslash can only be consumed as part of an escape pair.
        if src[index] == '\\' && src.get(index + 1).is_none_or(|&ch| ch == '\n') {
            return None;
        }
        let end_of_text = index;
        // The final unit of group 2: an escape pair, or one character that is not blank, `~`, or
        // a backslash.
        let unit_len = if src[index] == '\\' {
            match src.get(index + 1) {
                Some(&next) if next != '\n' => 2,
                _ => 0,
            }
        } else if is_space(src[index]) || src[index] == '~' || src[index] == '\\' {
            0
        } else {
            1
        };
        if unit_len > 0 {
            let close = end_of_text + unit_len;
            if src.get(close) == Some(&'~')
                && src.get(close + 1) == Some(&'~')
                && src.get(close + 2) != Some(&'~')
            {
                return Some(StrictDel {
                    len: close + 2,
                    text: (opening, close),
                });
            }
        }
        // Advance one unit of the lazy prefix.
        index += if src[index] == '\\' { 2 } else { 1 };
    }
    None
}

/// `text`: where the GFM inline text rule ends, starting at 0.
///
/// The pattern is ``^(`+|~+|[^`~])(?:(?=[`~])|(?= {2,}\n)|(?=[email]+@)|[\s\S]*?(?:(?=[\\<!\[`*~_]|\b_|
/// protocol://|www\.|$)|[^ ](?= {2,}\n)|[^email](?=[email]+@)))``, so after the first character the
/// rule either stops at once or expands lazily to the earliest position where one of the three
/// stop alternatives holds.
pub(crate) fn text(src: &[char], breaks: bool) -> Option<usize> {
    if src.is_empty() {
        return None;
    }
    let mut first = 1;
    match src[0] {
        '`' | '~' => {
            while src.get(first) == Some(&src[0]) {
                first += 1;
            }
        }
        _ => {}
    }
    let mut index = first;
    loop {
        if index >= src.len() {
            return Some(index);
        }
        if stops_text(src, index, breaks) {
            return Some(index);
        }
        // `(?= {2,}\n)` and `(?=[email]+@)` come before the lazy expansion, so they only apply at
        // its first position; later positions use the forms that consume a character.
        if index == first && (at_break_run(src, index, breaks) || at_email(src, index)) {
            return Some(index);
        }
        // `[^ ](?= {2,}\n)` and `[^email](?=[email]+@)` consume the character they stand on.
        if src[index] != ' ' && at_break_run(src, index + 1, breaks) {
            return Some(index + 1);
        }
        if !is_email_char(src[index]) && at_email(src, index + 1) {
            return Some(index + 1);
        }
        index += 1;
    }
}

/// The zero-width stop alternatives: `[\\<!\[`*~_]`, `\b_`, `protocol://`, `www.`, `$`, and for
/// `breaks` also ` {2,}\n`.
fn stops_text(src: &[char], index: usize, breaks: bool) -> bool {
    let ch = src[index];
    // Ordinary prose is scanned with this one comparison per character: a letter or digit that cannot
    // begin a protocol is neither a delimiter nor a line break, so the run continues. Every other
    // character falls through to the exact rules below.
    if ch.is_ascii_alphanumeric() && !matches!(ch, 'h' | 'H' | 'f' | 'F' | 'w') {
        return false;
    }
    if matches!(ch, '\\' | '<' | '!' | '[' | '`' | '*' | '~' | '_') {
        return true;
    }
    if breaks && at_break_run(src, index, true) {
        return true;
    }
    // `\b_`: the next character is `_` and the one before it is not a word character.
    if ch == '_' {
        let word_before = index > 0 && is_word_char(src[index - 1]);
        if !word_before {
            return true;
        }
    }
    // The protocol and `www.` alternatives can only match where a word starts, so they are gated on
    // the character that can begin one. Without the gate every character of every text run paid for
    // four comparisons against "https", "http", "ftp" and "www." - most of the cost of scanning prose.
    matches!(ch, 'h' | 'H' | 'f' | 'F' | 'w')
        && (starts_protocol(src, index) || src[index..].starts_with(&['w', 'w', 'w', '.']))
}

/// `protocol://` at `index`, with `protocol` any case of `http`, `https`, or `ftp`.
fn starts_protocol(src: &[char], index: usize) -> bool {
    for protocol in ["https", "http", "ftp"] {
        let chars: Vec<char> = protocol.chars().collect();
        if src.len() >= index + chars.len() + 3
            && src[index..index + chars.len()]
                .iter()
                .zip(&chars)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
            && src[index + chars.len()..index + chars.len() + 3] == [':', '/', '/']
        {
            return true;
        }
    }
    false
}

/// ` {2,}\n` at `index` (with `{2,}` relaxed to `*` when `breaks` is on).
fn at_break_run(src: &[char], index: usize, breaks: bool) -> bool {
    let mut spaces = 0;
    while src.get(index + spaces) == Some(&' ') {
        spaces += 1;
    }
    if !breaks && spaces < 2 {
        return false;
    }
    src.get(index + spaces) == Some(&'\n')
}

/// `[email]+@` at `index`.
fn at_email(src: &[char], index: usize) -> bool {
    let mut count = 0;
    while src.get(index + count).is_some_and(|&ch| is_email_char(ch)) {
        count += 1;
    }
    count > 0 && src.get(index + count) == Some(&'@')
}

/// The GFM text rule's email local-part class `[a-zA-Z0-9.!#$%&'*+\/=?_`{|}~-]`.
pub(crate) fn is_email_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '.' | '!'
                | '#'
                | '$'
                | '%'
                | '&'
                | '\''
                | '*'
                | '+'
                | '/'
                | '='
                | '?'
                | '_'
                | '`'
                | '{'
                | '|'
                | '}'
                | '~'
                | '-'
        )
}

/// JS `\w`: `[A-Za-z0-9_]`.
fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// The inline `tag` rule: `<!--…-->|</name>|<open>|<?…?>|<!X …>|<![CDATA[…]]>`.
pub(crate) fn tag(src: &[char]) -> Option<usize> {
    if src.first() != Some(&'<') {
        return None;
    }
    let rest = &src[1..];
    // `<!--(?:-?>|[\s\S]*?-->)`
    if rest.starts_with(&['!', '-', '-']) {
        let after = &rest[3..];
        if after.starts_with(&['>']) || after.starts_with(&['-', '>']) {
            return Some(4);
        }
        let close = after
            .windows(3)
            .position(|window| window == ['-', '-', '>'])?;
        return Some(4 + close + 3);
    }
    // `</[a-zA-Z][\w:-]*\s*>`
    if rest.first() == Some(&'/') {
        if !rest.get(1).is_some_and(|ch| ch.is_ascii_alphabetic()) {
            return None;
        }
        let mut index = 2;
        while rest
            .get(index)
            .is_some_and(|&ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':' | '-'))
        {
            index += 1;
        }
        while rest.get(index).is_some_and(|&ch| is_space(ch)) {
            index += 1;
        }
        if rest.get(index) == Some(&'>') {
            return Some(1 + index + 1);
        }
        return None;
    }
    // `<?php … ?>`
    if rest.first() == Some(&'?') {
        let close = rest[1..]
            .windows(2)
            .position(|window| window == ['?', '>'])?;
        return Some(1 + 1 + close + 2);
    }
    // `<![CDATA[ … ]]>`
    if rest.starts_with(&['!', '[', 'C', 'D', 'A', 'T', 'A', '[']) {
        let after = &rest[8..];
        let close = after
            .windows(3)
            .position(|window| window == [']', ']', '>'])?;
        return Some(1 + 8 + close + 3);
    }
    // `<!DOCTYPE html>`: `^<![a-zA-Z]+\s[\s\S]*?>`
    if rest.first() == Some(&'!') {
        let mut index = 1;
        while rest.get(index).is_some_and(|ch| ch.is_ascii_alphabetic()) {
            index += 1;
        }
        if index > 1 && rest.get(index).is_some_and(|&ch| is_space(ch)) {
            let close = rest[index..].iter().position(|&ch| ch == '>')?;
            return Some(1 + index + close + 1);
        }
        return None;
    }
    // `^<[a-zA-Z][\w-]*(?:attribute)*?\s*/?>`
    if !rest.first().is_some_and(|ch| ch.is_ascii_alphabetic()) {
        return None;
    }
    let mut index = 1;
    while rest
        .get(index)
        .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        index += 1;
    }
    loop {
        let mut scan = index;
        while rest.get(scan).is_some_and(|&ch| is_space(ch)) {
            scan += 1;
        }
        if rest.get(scan) == Some(&'>') {
            return Some(1 + scan + 1);
        }
        if rest.get(scan) == Some(&'/') && rest.get(scan + 1) == Some(&'>') {
            return Some(1 + scan + 2);
        }
        index = inline_attribute(rest, index)?;
    }
}

/// `\s+[a-zA-Z:_][\w.:-]*(?:\s*=\s*"[^"]*"|\s*=\s*'[^']*'|\s*=\s*[^\s"'=<>`]+)?`.
fn inline_attribute(src: &[char], start: usize) -> Option<usize> {
    let mut index = start;
    let spaces = index;
    while src.get(index).is_some_and(|&ch| is_space(ch)) {
        index += 1;
    }
    if index == spaces {
        return None;
    }
    match src.get(index) {
        Some(&ch) if ch.is_ascii_alphabetic() || ch == ':' || ch == '_' => index += 1,
        _ => return None,
    }
    while src
        .get(index)
        .is_some_and(|&ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-'))
    {
        index += 1;
    }
    let before_equals = index;
    while src.get(index).is_some_and(|&ch| is_space(ch)) {
        index += 1;
    }
    if src.get(index) != Some(&'=') {
        return Some(before_equals);
    }
    index += 1;
    while src.get(index).is_some_and(|&ch| is_space(ch)) {
        index += 1;
    }
    match src.get(index) {
        Some(&quote @ ('"' | '\'')) => {
            let mut end = index + 1;
            while let Some(&ch) = src.get(end) {
                if ch == quote {
                    return Some(end + 1);
                }
                end += 1;
            }
            None
        }
        Some(_) => {
            let mut end = index;
            while let Some(&ch) = src.get(end) {
                if is_space(ch) || matches!(ch, '"' | '\'' | '=' | '<' | '>' | '`') {
                    break;
                }
                end += 1;
            }
            if end == index { None } else { Some(end) }
        }
        None => None,
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn chars(text: &str) -> Vec<char> {
        text.chars().collect()
    }

    #[test]
    fn link_matches_inline_links() {
        let src = chars("[a](/x)");
        let m = link(&src).expect("link");

        assert_eq!(m.len, src.len());
        assert_eq!(
            (m.label, m.href),
            ((1, 2), (4, 6)),
            "label and href spans exclude their delimiters"
        );
    }
}
