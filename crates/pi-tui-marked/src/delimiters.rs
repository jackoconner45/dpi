// The delimiter scanners behind emphasis, strong, and strikethrough.
//
// marked writes the left-delimiter and right-delimiter rules as regexes whose alternatives are
// "the text before this delimiter is punctuation / whitespace / neither", used to decide whether a
// run of `*`, `_` or `~` may open, close, or both. Two engines drive them: `marked` itself and
// `marked-cjk-friendly`, which swaps the character classes so that CJK characters flank like
// punctuation. Rust's `regex` crate cannot express those patterns (they are anchored alternations
// with lookarounds applied at every step of a `lastIndex` loop), so this module scans them by hand,
// alternative by alternative, in the order the regexes try them.

use crate::chars::{is_cjk, is_punct_or_symbol, is_space};

/// Which delimiter class a scan uses.
///
/// `Marked` is `[\p{P}\p{S}]` with `[\s\p{P}\p{S}]` and `[^\s\p{P}\p{S}]` around it; `Gfm` excludes
/// `~` from those classes so that GFM strikethrough can live inside emphasis; `Cjk` adds the
/// plugin's CJK ranges and excludes `*`/`_`; `CjkGfm` adds the CJK ranges and excludes `~`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Marked,
    Gfm,
    Cjk,
    CjkGfm,
}

fn in_cjk_class(ch: char, class: Class) -> bool {
    match class {
        Class::Marked | Class::Gfm => false,
        Class::Cjk | Class::CjkGfm => is_cjk(ch),
    }
}

/// The `punct` class: `[\p{P}\p{S}]`, plus CJK for the plugin, minus the delimiter characters.
pub(crate) fn is_punct(ch: char, class: Class) -> bool {
    if is_punct_or_symbol(ch) || in_cjk_class(ch, class) {
        return match class {
            Class::Marked => true,
            Class::Gfm => ch != '~',
            Class::Cjk | Class::CjkGfm => ch != '*' && ch != '_',
        };
    }
    false
}

/// The `punctSpace` class: `[\s\p{P}\p{S}]` with the same per-class exclusions.
pub(crate) fn is_punct_space(ch: char, class: Class) -> bool {
    if is_space(ch) || is_punct_or_symbol(ch) || in_cjk_class(ch, class) {
        return match class {
            Class::Marked => true,
            Class::Gfm => ch != '~',
            Class::Cjk | Class::CjkGfm => ch != '*' && ch != '_',
        };
    }
    false
}

/// The `notPunctSpace` class: `[^\s\p{P}\p{S}]`, which the delimiter characters themselves rejoin
/// in the variants that need them to be able to sit between two runs.
pub(crate) fn is_not_punct_space(ch: char, class: Class) -> bool {
    if is_space(ch) || is_punct_or_symbol(ch) || in_cjk_class(ch, class) {
        return match class {
            Class::Marked => false,
            Class::Gfm => ch == '~',
            Class::Cjk | Class::CjkGfm => ch == '*' || ch == '_',
        };
    }
    true
}

/// `rules.inline.punctuation = /^((?![*_])[\s\p{P}\p{S}])/`: the test a surrounding character
/// must pass for a delimiter to be able to open or close.
pub(crate) fn is_inline_punctuation(ch: char) -> bool {
    !matches!(ch, '*' | '_') && (is_space(ch) || is_punct_or_symbol(ch))
}

/// The `punct` class the CJK plugin uses for its own `(?![*_])` flavours, which is the `Cjk` one.
pub(crate) fn is_cjk_punct_for_prev(ch: char) -> bool {
    // `punctuationCjk = /^((?![*_])[\s\p{P}\p{S}CJK])/`.
    !matches!(ch, '*' | '_') && (is_space(ch) || is_punct_or_symbol(ch) || is_cjk(ch))
}

/// Which delimiter an emphasis scan looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// `emStrongRDelimAst`: `*` runs.
    Ast,
    /// `emStrongRDelimUnd`: `_` runs, which have no "can be either" rule.
    Und,
    /// `delRDelim`: `~` runs of one or two.
    Del,
}

impl Kind {
    fn char(self) -> char {
        match self {
            Kind::Ast => '*',
            Kind::Und => '_',
            Kind::Del => '~',
        }
    }

    /// The class the right-delimiter pattern is built with.
    fn right_class(self, cjk: bool) -> Class {
        match (self, cjk) {
            (Kind::Ast, false) => Class::Gfm,
            (Kind::Ast, true) => Class::CjkGfm,
            (Kind::Und, false) | (Kind::Del, false) => Class::Marked,
            (Kind::Und, true) | (Kind::Del, true) => Class::Cjk,
        }
    }
}

/// A match of a right-delimiter pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Run {
    /// Index in the searched slice where the match starts.
    pub index: usize,
    /// Length of the whole match in characters.
    pub len: usize,
    /// Length of the captured delimiter run; zero for the two non-capturing alternatives.
    pub run: usize,
    /// Which capture matched, `1..=6`, or `0` for the non-capturing alternatives.
    pub group: u8,
}

/// The left-delimiter match: the run plus the one character after it, when it participates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LDelim {
    /// Length of the whole match in characters: the run, plus the following character if any.
    pub len: usize,
    /// Which capture matched, `1..=4`, or `0` when neither did.
    pub group: u8,
    /// The character the capture matched: the punctuation for groups 1 and 3, the non-space
    /// character for groups 2 and 4.
    pub ch: Option<char>,
}

impl LDelim {
    /// `match[1] || match[3]`: the opening punctuation, which must be a punctuation character.
    pub fn punctuation(&self) -> Option<char> {
        match self.group {
            1 | 3 => self.ch,
            _ => None,
        }
    }

    /// `match[4]`: the `_` alternative's "any non-blank character", the intraword test.
    pub fn underscore_word_char(&self) -> bool {
        self.group == 4
    }
}

/// `emStrongLDelim`: `^(?:\*+(?:((?!\*)punct)|([^\s*]))?)|^_+(?:((?!_)punct)|([^\s_]))?`.
pub(crate) fn l_delim(src: &[char], class: Class) -> Option<LDelim> {
    let delimiter = match src.first()? {
        '*' => '*',
        '_' => '_',
        _ => return None,
    };
    let mut run = 0;
    while src.get(run) == Some(&delimiter) {
        run += 1;
    }
    let len = src.len();
    if run < len {
        let next = src[run];
        // `((?!\*)punct)` before `([^\s*])`, in that order.
        if next != delimiter && is_punct(next, class) {
            return Some(LDelim {
                len: run + 1,
                group: if delimiter == '*' { 1 } else { 3 },
                ch: Some(next),
            });
        }
        if !is_space(next) && next != delimiter {
            return Some(LDelim {
                len: run + 1,
                group: if delimiter == '*' { 2 } else { 4 },
                ch: Some(next),
            });
        }
    }
    Some(LDelim {
        len: run,
        group: 0,
        ch: None,
    })
}

/// `delLDelim`: `^~~?(?:((?!~)punct)|[^\s~])`.
pub(crate) fn del_l_delim(src: &[char], class: Class) -> Option<LDelim> {
    let mut run = 0;
    while src.get(run) == Some(&'~') && run < 2 {
        run += 1;
    }
    if run == 0 {
        return None;
    }
    let next = *src.get(run)?;
    if next != '~' && is_punct(next, class) {
        return Some(LDelim {
            len: run + 1,
            group: 1,
            ch: Some(next),
        });
    }
    if !is_space(next) && next != '~' {
        return Some(LDelim {
            len: run + 1,
            group: 2,
            ch: Some(next),
        });
    }
    // The optional group did not participate: the run alone is not a left delimiter, because
    // `delLDelim` has no `?` after the group — `(?:...|...)` is required.
    None
}

/// The next right-delimiter match at or after `from`, as `regex.exec` with `lastIndex` finds it.
///
/// The leftmost position wins; at each position the alternatives are tried in the order the regex
/// lists them, which is why the anchored `^` alternatives only ever match at index 0.
pub(crate) fn find_right_delim(src: &[char], from: usize, kind: Kind, cjk: bool) -> Option<Run> {
    let class = kind.right_class(cjk);
    let mut index = from;
    while index < src.len() {
        if let Some(run) = right_delim_at(src, index, kind, class) {
            return Some(run);
        }
        index += 1;
    }
    None
}

/// Try every alternative of the right-delimiter pattern at `index`.
fn right_delim_at(src: &[char], index: usize, kind: Kind, class: Class) -> Option<Run> {
    if index == 0
        && let Some(len) = orphan_skip(src, kind)
    {
        return Some(Run {
            index: 0,
            len,
            run: 0,
            group: 0,
        });
    }
    if kind != Kind::Del
        && let Some(len) = consume_to_delim(src, index, kind.char())
    {
        return Some(Run {
            index,
            len,
            run: 0,
            group: 0,
        });
    }
    // The six capture alternatives.
    let leading = *src.get(index)?;
    let run_start = index + 1;
    let run_len = delim_run(src, run_start, kind);
    if run_len == 0 {
        return None;
    }
    let after = run_start + run_len;
    let following = src.get(after).copied();
    let group = |group: u8| {
        Some(Run {
            index,
            len: 1 + run_len,
            run: run_len,
            group,
        })
    };
    // (1) `(?!delim)punct(delim+)(?=[\s]|$)`.
    if leading != kind.char() && is_punct(leading, class) && following.is_none_or(is_space) {
        return group(1);
    }
    // (2) `notPunctSpace(delim+)(?!delim)(?=punctSpace|$)`.
    if is_not_punct_space(leading, class) && following.is_none_or(|ch| is_punct_space(ch, class)) {
        return group(2);
    }
    // (3) `(?!delim)punctSpace(delim+)(?=notPunctSpace)`.
    if leading != kind.char()
        && is_punct_space(leading, class)
        && following.is_some_and(|ch| is_not_punct_space(ch, class))
    {
        return group(3);
    }
    // (4) `[\s](delim+)(?!delim)(?=punct)`.
    if is_space(leading) && following.is_some_and(|ch| is_punct(ch, class)) {
        return group(4);
    }
    // (5) `(?!delim)punct(delim+)(?!delim)(?=punct)`.
    if leading != kind.char()
        && is_punct(leading, class)
        && following.is_some_and(|ch| is_punct(ch, class))
    {
        return group(5);
    }
    // (6) `notPunctSpace(delim+)(?=notPunctSpace)`. `emStrongRDelimUnd` has no such alternative:
    // an underscore between two word characters can never close emphasis.
    if kind != Kind::Und
        && is_not_punct_space(leading, class)
        && following.is_some_and(|ch| is_not_punct_space(ch, class))
    {
        return group(6);
    }
    None
}

/// `[^*]+(?=[^*])`, `[^_]+(?=[^_])`, or `[^~]+(?=[^~])`: a run of non-delimiter characters one
/// character short of its end, so the lookahead sees a non-delimiter.
fn consume_to_delim(src: &[char], index: usize, delimiter: char) -> Option<usize> {
    if src.get(index) == Some(&delimiter) {
        return None;
    }
    let mut end = index;
    while end < src.len() && src[end] != delimiter {
        end += 1;
    }
    let run = end - index;
    if run >= 2 { Some(run - 1) } else { None }
}

/// The length of a delimiter run at `start`: `\*+` for `*`, `_+` for `_`, and `~~?` for `~`, which
/// may not be part of a longer run (the `(?!~)` guard in every capture alternative).
fn delim_run(src: &[char], start: usize, kind: Kind) -> usize {
    let delimiter = kind.char();
    let mut len = 0;
    while src.get(start + len) == Some(&delimiter) {
        len += 1;
    }
    if kind == Kind::Del && len > 2 { 0 } else { len }
}

/// The non-capturing `^…` alternative that skips an orphan delimiter inside a longer strong run.
///
/// `*`: `^[^_*]*?__[^_*]*?\*[^_*]*?(?=__)`. `_`: `^[^_*]*?\*\*[^_*]*?_[^_*]*?(?=\*\*)`. `~`: the
/// `[^~]+(?=[^~])` alternative, which is also anchored.
fn orphan_skip(src: &[char], kind: Kind) -> Option<usize> {
    match kind {
        Kind::Del => consume_to_delim(src, 0, '~'),
        Kind::Ast => skip_orphan(src, "__", '*', "__"),
        Kind::Und => skip_orphan(src, "**", '_', "**"),
    }
}

/// The shared shape of the orphan alternatives: `<open><delim><close>` where every stretch between
/// them holds no `_` or `*`.
fn skip_orphan(src: &[char], open: &str, delimiter: char, close: &str) -> Option<usize> {
    let open = open.chars().collect::<Vec<_>>();
    let close = close.chars().collect::<Vec<_>>();
    let first = plain_run_end(src, 0);
    if !src[first..].starts_with(&open) {
        return None;
    }
    let after_open = first + open.len();
    let middle = plain_run_end(src, after_open);
    // `[^_*]*?\*`: the middle must be followed by the delimiter itself.
    if src.get(middle) != Some(&delimiter) {
        return None;
    }
    let after_delim = middle + 1;
    let tail = plain_run_end(src, after_delim);
    if src[tail..].starts_with(&close) {
        Some(tail)
    } else {
        None
    }
}

/// The end of the run of characters that are neither `_` nor `*` starting at `start`.
fn plain_run_end(src: &[char], start: usize) -> usize {
    let mut end = start;
    while end < src.len() && src[end] != '_' && src[end] != '*' {
        end += 1;
    }
    end
}

/// `isPrevCharCjk`: whether the character before an emphasis run is CJK for flanking purposes.
///
/// The plugin recovers the real code point from `maskedSrc` when marked hands it a lone surrogate,
/// and treats a variation selector after an astral character as CJK. With real characters in hand
/// the recovery collapses to these three tests.
pub(crate) fn is_prev_char_cjk(prev: char) -> bool {
    is_cjk_punct_for_prev(prev)
        || is_cjk(prev)
        // U+E0100..=U+E01EF, the variation selector supplement.
        || ('\u{e0100}'..='\u{e01ef}').contains(&prev)
}

/// `isCjkAdjacentToDelimiter`: whether a right delimiter touches CJK text on either side.
pub(crate) fn is_cjk_adjacent(run: &Run, src: &[char]) -> bool {
    if run.group == 0 {
        return false;
    }
    let before = src[run.index];
    let after = run.index + run.len;
    is_cjk(before) || src.get(after).is_some_and(|&ch| is_cjk(ch))
}
