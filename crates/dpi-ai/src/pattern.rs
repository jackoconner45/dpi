// The regular-expression subset the provider-error patterns are written in.
//
// `utils/retry.ts` builds two big `RegExp`s from literal lists and tests error text against them. The
// workspace takes no regex dependency (and `dpi-ai` must not gain one for two patterns), so this is a
// small backtracking matcher for exactly the constructs those patterns use:
//
//   * literals, `.` (any character except a line terminator, as JavaScript's is), escapes `\s`,
//     `\S`, `\d`, `\D` and `\\`/`\"` style literals;
//   * character classes, negated or not, with ranges (`[a-z0-9_]`);
//   * the quantifiers `?`, `*` and `+`, greedy with backtracking, on any atom including a group;
//   * groups, capturing or not (`(?:…)`), with `|` inside and at the top level;
//   * negative lookarounds, `(?<!…)` and `(?!…)`, which is how the patterns keep a status code from
//     matching inside a longer number.
//
// Matching is case-insensitive, because every pattern is built with the `i` flag. Canonicalisation
// follows the specification's rule for a non-`u` pattern: an ASCII character folds to its ASCII
// uppercase, and any other character to its uppercase mapping, so `ſ` matches `s` as it does in
// JavaScript.
//
// Anything outside the subset is a parse error at construction, which is the honest failure: a
// pattern this matcher silently mis-read would make an error classification wrong in a way no test
// would attribute to the matcher.

/// A compiled pattern: one or more alternatives, each a sequence.
#[derive(Clone, Debug)]
pub struct Pattern {
    ast: Ast,
}

/// One node of the parsed pattern.
#[derive(Clone, Debug)]
enum Ast {
    /// An alternation of sequences, tried left to right.
    Alt(Vec<Ast>),
    /// A sequence of nodes, matched in order.
    Seq(Vec<Ast>),
    /// A repeated node: `min` to `max` (`None` is unbounded).
    Repeat {
        /// The repeated node.
        node: Box<Ast>,
        /// The fewest repetitions.
        min: usize,
        /// The most repetitions, or `None` for unbounded.
        max: Option<usize>,
    },
    /// One literal character, already canonicalised.
    Char(char),
    /// `.`: any character that is not a line terminator.
    Any,
    /// A character class.
    Class {
        /// Whether the class is inverted (`[^…]`).
        negated: bool,
        /// The class's ranges and single characters, in source order.
        ranges: Vec<(char, char)>,
    },
    /// `\s` or `\S`.
    Space {
        /// Whether this is the inverted form.
        negated: bool,
    },
    /// `\d` or `\D`.
    Digit {
        /// Whether this is the inverted form.
        negated: bool,
    },
    /// A lookaround: `(?<!…)`, `(?!…)`, `(?<=…)` or `(?=…)`.
    Look {
        /// Whether the assertion looks at the text before the position.
        behind: bool,
        /// Whether the assertion is negated.
        negated: bool,
        /// The asserted node.
        node: Box<Ast>,
    },
    /// The end of the text, `$`.
    End,
}

/// Why a pattern could not be compiled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatternError {
    /// What is unsupported or malformed, and where.
    pub message: String,
}

impl std::fmt::Display for PatternError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PatternError {}

impl Pattern {
    /// Compiles a pattern, which is matched case-insensitively.
    pub fn new(source: &str) -> Result<Self, PatternError> {
        let chars: Vec<char> = source.chars().collect();
        let mut parser = Parser { chars, index: 0 };
        let ast = parser.alternation()?;
        if parser.index != parser.chars.len() {
            return Err(parser.error("unexpected trailing input"));
        }
        Ok(Self { ast })
    }

    /// Whether the pattern matches anywhere in `text`, as `RegExp.prototype.test` does.
    #[must_use]
    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().map(canonicalize).collect();
        (0..=chars.len()).any(|start| !match_at(&self.ast, &chars, start).is_empty())
    }
}

/// The characters JavaScript's `.` does not match: the four line terminators.
fn is_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// The specification's case folding for a non-`u` pattern.
fn canonicalize(character: char) -> char {
    if character.is_ascii() {
        character.to_ascii_uppercase()
    } else {
        // `toUpperCase` of a multi-character expansion (ß -> SS) cannot fold to one character; the
        // first is the closest single-character approximation and no pattern here spans it.
        character.to_uppercase().next().unwrap_or(character)
    }
}

/// Whether `character` is in a class's ranges, under case folding.
fn class_contains(ranges: &[(char, char)], character: char) -> bool {
    let candidates = [character, canonicalize(character)];
    candidates.iter().any(|candidate| {
        let folded = canonicalize(*candidate);
        ranges.iter().any(|(low, high)| {
            (*low..=*high).contains(candidate) || (*low..=*high).contains(&folded)
        })
    })
}

/// Every position the node can end at, starting from `start`.
///
/// The whole matcher is this one function: a set of candidate positions, refined node by node. The
/// patterns are short and the texts are error messages, so enumerating positions costs nothing a
/// caller notices, and it makes alternation and greedy backtracking one rule instead of two.
fn match_at(node: &Ast, chars: &[char], start: usize) -> Vec<usize> {
    match node {
        Ast::Alt(branches) => {
            let mut ends = Vec::new();
            for branch in branches {
                for end in match_at(branch, chars, start) {
                    if !ends.contains(&end) {
                        ends.push(end);
                    }
                }
            }
            ends
        }
        Ast::Seq(nodes) => {
            let mut positions = vec![start];
            for inner in nodes {
                let mut next = Vec::new();
                for position in positions {
                    for end in match_at(inner, chars, position) {
                        if !next.contains(&end) {
                            next.push(end);
                        }
                    }
                }
                if next.is_empty() {
                    return next;
                }
                positions = next;
            }
            positions
        }
        Ast::Repeat { node, min, max } => {
            let limit = max.unwrap_or(chars.len() + 1);
            // Breadth-first over the number of repetitions, so every count from `min` to `limit` is
            // reachable: greedy order is the caller's concern, not correctness's.
            let mut ends = Vec::new();
            let mut frontier = vec![start];
            let mut count = 0;
            loop {
                if count >= *min {
                    for position in &frontier {
                        if !ends.contains(position) {
                            ends.push(*position);
                        }
                    }
                }
                if count >= limit || frontier.is_empty() {
                    break;
                }
                let mut next = Vec::new();
                for position in frontier {
                    for end in match_at(node, chars, position) {
                        // A zero-width repetition would loop forever; it adds nothing after the
                        // first round, so it is dropped.
                        if end != position && !next.contains(&end) {
                            next.push(end);
                        }
                    }
                }
                frontier = next;
                count += 1;
                if frontier.is_empty() {
                    break;
                }
            }
            ends
        }
        Ast::Char(expected) => {
            if chars.get(start) == Some(expected) {
                vec![start + 1]
            } else {
                Vec::new()
            }
        }
        Ast::Any => match chars.get(start) {
            Some(character) if !is_line_terminator(*character) => vec![start + 1],
            _ => Vec::new(),
        },
        Ast::Class { negated, ranges } => match chars.get(start) {
            Some(character) => {
                if class_contains(ranges, *character) != *negated {
                    vec![start + 1]
                } else {
                    Vec::new()
                }
            }
            None => Vec::new(),
        },
        Ast::Space { negated } => match chars.get(start) {
            Some(character) if character.is_whitespace() != *negated => vec![start + 1],
            _ => Vec::new(),
        },
        Ast::Digit { negated } => match chars.get(start) {
            Some(character) if character.is_ascii_digit() != *negated => vec![start + 1],
            _ => Vec::new(),
        },
        Ast::Look {
            behind,
            negated,
            node,
        } => {
            let holds = if *behind {
                (0..=start).any(|candidate| match_at(node, chars, candidate).contains(&start))
            } else {
                !match_at(node, chars, start).is_empty()
            };
            if holds != *negated {
                vec![start]
            } else {
                Vec::new()
            }
        }
        Ast::End => {
            if start == chars.len() {
                vec![start]
            } else {
                Vec::new()
            }
        }
    }
}

/// The recursive-descent parser for the subset.
struct Parser {
    chars: Vec<char>,
    index: usize,
}

impl Parser {
    fn error(&self, message: &str) -> PatternError {
        PatternError {
            message: format!("{message} at index {}", self.index),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn eat(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    /// `sequence ('|' sequence)*`.
    fn alternation(&mut self) -> Result<Ast, PatternError> {
        let mut branches = vec![self.sequence()?];
        while self.eat('|') {
            branches.push(self.sequence()?);
        }
        Ok(if branches.len() == 1 {
            branches.pop().expect("one branch")
        } else {
            Ast::Alt(branches)
        })
    }

    /// A run of quantified atoms.
    fn sequence(&mut self) -> Result<Ast, PatternError> {
        let mut nodes = Vec::new();
        while let Some(character) = self.peek() {
            if character == '|' || character == ')' {
                break;
            }
            let atom = self.atom()?;
            nodes.push(self.quantifier(atom)?);
        }
        Ok(Ast::Seq(nodes))
    }

    /// The `?`, `*`, `+` and `{m,n}` quantifiers, applied to the atom just parsed.
    fn quantifier(&mut self, atom: Ast) -> Result<Ast, PatternError> {
        let (min, max) = match self.peek() {
            Some('?') => {
                self.index += 1;
                (0, Some(1))
            }
            Some('*') => {
                self.index += 1;
                (0, None)
            }
            Some('+') => {
                self.index += 1;
                (1, None)
            }
            Some('{') => return self.braced_quantifier(atom),
            _ => return Ok(atom),
        };
        // A lazy quantifier changes which match a capturing group would report, not whether one
        // exists, and no pattern here uses one for anything but speed.
        self.eat('?');
        Ok(Ast::Repeat {
            node: Box::new(atom),
            min,
            max,
        })
    }

    fn braced_quantifier(&mut self, atom: Ast) -> Result<Ast, PatternError> {
        let start = self.index;
        self.eat('{');
        let min = self
            .number()?
            .ok_or_else(|| self.error("expected a count"))?;
        let max = if self.eat(',') {
            self.number()?
        } else {
            Some(min)
        };
        if !self.eat('}') {
            self.index = start;
            return Err(self.error("unterminated quantifier"));
        }
        self.eat('?');
        Ok(Ast::Repeat {
            node: Box::new(atom),
            min,
            max,
        })
    }

    fn number(&mut self) -> Result<Option<usize>, PatternError> {
        let mut digits = String::new();
        while let Some(character) = self.peek() {
            if !character.is_ascii_digit() {
                break;
            }
            digits.push(character);
            self.index += 1;
        }
        if digits.is_empty() {
            return Ok(None);
        }
        digits
            .parse()
            .map(Some)
            .map_err(|_| self.error("count is too large"))
    }

    /// One atom: a group, a class, an escape or a literal.
    fn atom(&mut self) -> Result<Ast, PatternError> {
        match self.peek() {
            Some('(') => self.group(),
            Some('[') => self.class(),
            Some('.') => {
                self.index += 1;
                Ok(Ast::Any)
            }
            Some('^') => {
                // `^` is not used by any pattern here, and anchoring at the start of the text is not
                // the same as matching anywhere: refusing it keeps a mis-ported pattern loud.
                Err(self.error("`^` is not supported"))
            }
            Some('$') => {
                self.index += 1;
                Ok(Ast::End)
            }
            Some('\\') => {
                self.index += 1;
                let escaped = self
                    .peek()
                    .ok_or_else(|| self.error("trailing backslash"))?;
                self.index += 1;
                Ok(match escaped {
                    's' => Ast::Space { negated: false },
                    'S' => Ast::Space { negated: true },
                    'd' => Ast::Digit { negated: false },
                    'D' => Ast::Digit { negated: true },
                    'n' => Ast::Char('\n'),
                    'r' => Ast::Char('\r'),
                    't' => Ast::Char('\t'),
                    other => Ast::Char(canonicalize(other)),
                })
            }
            Some(character) => {
                self.index += 1;
                Ok(Ast::Char(canonicalize(character)))
            }
            None => Err(self.error("unexpected end of pattern")),
        }
    }

    /// A group: `(?:…)`, `(?!…)`, `(?<!…)`, `(?<=…)` or a capturing `(…)`.
    fn group(&mut self) -> Result<Ast, PatternError> {
        self.eat('(');
        if self.eat('?') {
            // `(?<…` is a lookbehind; every other `(?` form is one of the three below, and anything
            // else is refused rather than guessed at.
            let behind = self.eat('<');
            match self.peek() {
                Some(':') if !behind => {
                    self.index += 1;
                }
                Some('!') => {
                    self.index += 1;
                    let node = self.alternation()?;
                    self.expect_close()?;
                    return Ok(Ast::Look {
                        behind,
                        negated: true,
                        node: Box::new(node),
                    });
                }
                Some('=') if behind => {
                    self.index += 1;
                    let node = self.alternation()?;
                    self.expect_close()?;
                    return Ok(Ast::Look {
                        behind: true,
                        negated: false,
                        node: Box::new(node),
                    });
                }
                Some(other) => return Err(self.error(&format!("`(?{other}` is not supported"))),
                None => return Err(self.error("unexpected end of pattern")),
            }
        }
        let node = self.alternation()?;
        self.expect_close()?;
        Ok(node)
    }

    fn expect_close(&mut self) -> Result<(), PatternError> {
        if self.eat(')') {
            Ok(())
        } else {
            Err(self.error("expected `)`"))
        }
    }

    /// A character class, with ranges and the escapes that can appear inside one.
    fn class(&mut self) -> Result<Ast, PatternError> {
        self.eat('[');
        let negated = self.eat('^');
        let mut ranges = Vec::new();
        loop {
            let character = self
                .peek()
                .ok_or_else(|| self.error("unterminated class"))?;
            if character == ']' {
                self.index += 1;
                break;
            }
            self.index += 1;
            let low = match character {
                '\\' => {
                    let escaped = self
                        .peek()
                        .ok_or_else(|| self.error("trailing backslash"))?;
                    self.index += 1;
                    match escaped {
                        'd' => {
                            ranges.push(('0', '9'));
                            continue;
                        }
                        's' => {
                            ranges.push((' ', ' '));
                            ranges.push(('\t', '\t'));
                            ranges.push(('\n', '\n'));
                            ranges.push(('\r', '\r'));
                            continue;
                        }
                        other => canonicalize(other),
                    }
                }
                other => canonicalize(other),
            };
            // `a-z`, but a `-` at the end of the class is a literal.
            if self.peek() == Some('-')
                && self
                    .chars
                    .get(self.index + 1)
                    .is_some_and(|next| *next != ']')
            {
                self.index += 1;
                let high = self.chars[self.index];
                self.index += 1;
                ranges.push((low, canonicalize(high)));
            } else {
                ranges.push((low, low));
            }
        }
        Ok(Ast::Class { negated, ranges })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(source: &str) -> Pattern {
        Pattern::new(source).unwrap_or_else(|error| panic!("{source}: {error}"))
    }

    #[test]
    fn literals_and_dot_match_case_insensitively_and_dot_stops_at_a_newline() {
        let literal = pattern("Overloaded");
        assert!(literal.is_match("an OVERLOADED server"));
        assert!(literal.is_match("overloaded"));
        assert!(!literal.is_match("over load ed"));

        let dot = pattern("a.b");
        assert!(dot.is_match("axb"));
        assert!(dot.is_match("a b"));
        assert!(!dot.is_match("a\nb"));
    }

    #[test]
    fn optional_characters_make_both_spellings_match() {
        let optional = pattern("rate.?limit");
        assert!(optional.is_match("rate limit"));
        assert!(optional.is_match("rate-limit"));
        assert!(optional.is_match("ratelimit"));
        assert!(!optional.is_match("rate--limit"));
    }

    #[test]
    fn a_negative_lookbehind_keeps_a_code_out_of_a_longer_number() {
        let codes = pattern(r"(?<![a-z0-9])(?:429|503)(?![a-z0-9])");
        assert!(codes.is_match("error 503"));
        assert!(codes.is_match("503"));
        assert!(codes.is_match("status:429."));
        assert!(!codes.is_match("error 5030"));
        assert!(!codes.is_match("request 4291"));
        assert!(!codes.is_match("x503"));
        // The lookaround's class is `[a-z0-9]`, so an underscore is not a blocker.
        assert!(codes.is_match("(503_x"));
    }

    #[test]
    fn a_quoted_field_pattern_matches_both_json_spellings() {
        let code = pattern(r#""code"\s*:\s*"?1308(?![0-9])"#);
        assert!(code.is_match(r#"{"code":1308}"#));
        assert!(code.is_match(r#"{"code": "1308"}"#));
        // The field name is quoted in the pattern, so a bare `code: 1308` is not a match: that is
        // the original's rule, and the corpus records the verdict.
        assert!(!code.is_match("code: 1308"));
        assert!(!code.is_match(r#"{"code":13080}"#));
        assert!(!code.is_match(r#"{"code":11308}"#));
    }

    #[test]
    fn classes_and_ranges_match_their_members_only() {
        let word = pattern(r"(?<![a-z0-9_])(?:ECONNRESET|EPIPE)(?![a-z0-9_])");
        assert!(word.is_match("read ECONNRESET"));
        assert!(word.is_match("write EPIPE"));
        assert!(!word.is_match("ECONNRESETX"));
        assert!(!word.is_match("xECONNRESET"));
        assert!(word.is_match("econnreset"));
    }

    #[test]
    fn an_unsupported_construct_is_a_parse_error() {
        assert!(Pattern::new("^abc").is_err());
        assert!(Pattern::new("(?#comment)").is_err());
        assert!(Pattern::new("(abc").is_err());
        assert!(Pattern::new("[abc").is_err());
    }
}
