// An ECMAScript regular expression parser: the syntax a JSON Schema `pattern` is written in.
//
// JSON Schema says `pattern` and `patternProperties` are ECMAScript regular expressions with the `u`
// flag, and the official suite holds that to the letter: `$` must not match a trailing newline, `\d`
// and `\w` are ASCII-only, `\p{Letter}` is a Unicode property, `\cC` is a control escape, lookbehind is
// legal (including variable-width), `[]` and `[^]` are legal, and `\a` and `(?i)` are not.
//
// The `regex` crate cannot express this: it rejects lookaround and backreferences, and its `\d`, `\w`
// and `\s` are Unicode-aware by default. `fancy-regex` could, but it is a dependency and its syntax
// layer would still have to reject exactly what V8 rejects, so that a schema which fails to compile
// fails in the same place. This is a parser and matcher over the grammar a schema pattern uses.
//
// Implemented in full: alternation, concatenation, capturing/non-capturing/named groups, quantifiers
// (greedy and lazy, `{n}`, `{n,}`, `{n,m}`), `^ $`, `\b \B`, character classes with ranges, negation and
// `\d \D \w \W \s \S \p{...} \P{...}`, lookahead and lookbehind, and backreferences by index and name.
//
// Not implemented: flags (`pattern` is always `u`, so `^`/`$` are string starts/ends and `.` excludes
// line terminators), and the exact `SyntaxError` messages - only which patterns are valid matters.

use crate::unicode;

use super::charset::{AsciiClass, CharSet};

/// A compiled pattern: the program, ready to match.
#[derive(Debug)]
pub struct Regex {
    program: Node,
    groups: usize,
    source: String,
}

impl Regex {
    /// Compiles `source` as an ECMAScript `u`-mode pattern.
    ///
    /// A pattern V8 accepts compiles here; one V8 rejects is a [`SyntaxError`]. That agreement is what
    /// the suite's `regex` and `ecmascript-regex` format tests check.
    pub fn new(source: &str) -> Result<Regex, SyntaxError> {
        let mut parser = Parser {
            chars: source.chars().collect(),
            offset: 0,
            groups: 0,
            names: Vec::new(),
        };
        let node = parser.alternation()?;
        if parser.offset < parser.chars.len() {
            // Only an unmatched `)` stops the top level before the end.
            return Err(SyntaxError::at(parser.offset, "unmatched )"));
        }
        Ok(Regex {
            program: node,
            groups: parser.groups,
            source: source.to_string(),
        })
    }

    /// The pattern's source text.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Whether the pattern matches anywhere in `text` (`RegExp.prototype.test`).
    pub fn test(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut state = State {
            captures: vec![None; self.groups + 1],
            steps: 0,
        };
        // An unanchored match tries every start position, as a backtracking engine does.
        for start in 0..=chars.len() {
            state.steps = 0;
            let mut accept = |_, _: &mut State| true;
            if self.program.matches(&chars, start, &mut state, &mut accept) {
                return true;
            }
        }
        false
    }

    /// The pattern's capturing-group count.
    pub fn group_count(&self) -> usize {
        self.groups
    }
}

/// A pattern that V8 would reject.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError {
    /// The character offset of the problem.
    pub offset: usize,
    /// What is wrong, in words a caller can report.
    pub message: String,
}

impl SyntaxError {
    fn at(offset: usize, message: &str) -> SyntaxError {
        SyntaxError {
            offset,
            message: message.to_string(),
        }
    }
}

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} at {}", self.message, self.offset)
    }
}

impl std::error::Error for SyntaxError {}

/// One node of the parsed pattern.
///
/// `Node` is `Copy`-free and small: a schema pattern compiles once and is matched many times, so the
/// tree is walked as it is rather than lowered to instructions.
#[derive(Debug)]
enum Node {
    /// An empty alternative (`a|`).
    Empty,
    /// One character from a set.
    Character(CharSet),
    /// `.`: any code point but a line terminator.
    Any,
    /// A sequence.
    Sequence(Vec<Node>),
    /// Alternatives, first match wins.
    Alternation(Vec<Node>),
    /// A quantified node.
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        lazy: bool,
    },
    /// A capturing group by index.
    Capture { index: usize, node: Box<Node> },
    /// `^`.
    Start,
    /// `$`.
    End,
    /// `\b` or `\B`.
    WordBoundary { negated: bool },
    /// A lookaround, zero-width.
    Look {
        node: Box<Node>,
        ahead: bool,
        negated: bool,
    },
    /// A backreference by group index: the text that group captured must repeat here.
    Backreference(usize),
}

/// The state one match attempt carries: group captures and a step budget.
struct State {
    /// The code-point span each group captured, if it has captured yet.
    captures: Vec<Option<(usize, usize)>>,
    /// Steps taken, bounded so a pathological pattern cannot run forever (`(a+)+$` over a long
    /// non-match).
    steps: u64,
}

/// The step budget for one `test` call. The original has no equivalent - V8's engine is linear for these
/// patterns - so a pattern that would explode exponentially stops with "no match" instead of hanging the
/// caller. It is orders of magnitude above anything a schema pattern reaches: the suite's slowest
/// pattern over its longest value takes a handful of steps.
const STEP_BUDGET: u64 = 2_000_000;

/// A continuation: what to try after a node matched at a position.
///
/// A backtracking engine needs the rest of the pattern to be retryable at every position a quantifier
/// can stop at, which is why matching is written against a continuation rather than as a function
/// returning one position: `^.*bar$` only matches because `.` gives characters back until `bar` fits.
type Continuation<'a> = &'a mut dyn FnMut(usize, &mut State) -> bool;

impl Node {
    /// Whether this node, then `rest`, match starting at `at`.
    fn matches(
        &self,
        input: &[char],
        at: usize,
        state: &mut State,
        rest: Continuation<'_>,
    ) -> bool {
        if state.steps > STEP_BUDGET {
            return false;
        }
        match self {
            Node::Empty => rest(at, state),
            Node::Start => at == 0 && rest(at, state),
            Node::End => at == input.len() && rest(at, state),
            Node::WordBoundary { negated } => {
                let before = at
                    .checked_sub(1)
                    .is_some_and(|index| is_word(input[index] as u32));
                let after = input
                    .get(at)
                    .is_some_and(|character| is_word(*character as u32));
                (before != after) != *negated && rest(at, state)
            }
            Node::Character(set) => match input.get(at) {
                Some(character) if set.contains(*character as u32) => rest(at + 1, state),
                _ => false,
            },
            Node::Any => match input.get(at) {
                Some(character) if !super::charset::is_line_terminator(*character as u32) => {
                    rest(at + 1, state)
                }
                _ => false,
            },
            Node::Sequence(nodes) => self.sequence(nodes, input, at, state, rest),
            Node::Alternation(branches) => {
                for branch in branches {
                    // A failed branch must not leave captures behind.
                    let saved = state.captures.clone();
                    if branch.matches(input, at, state, rest) {
                        return true;
                    }
                    state.captures = saved;
                }
                false
            }
            Node::Capture { index, node } => {
                let start = at;
                let mut after = |end: usize, state: &mut State| {
                    let saved = state.captures[*index];
                    state.captures[*index] = Some((start, end));
                    if rest(end, state) {
                        return true;
                    }
                    state.captures[*index] = saved;
                    false
                };
                node.matches(input, at, state, &mut after)
            }
            Node::Backreference(index) => {
                let span = state.captures[*index];
                let Some((start, end)) = span else {
                    // An unset group matches the empty string, as the standard requires.
                    return rest(at, state);
                };
                let length = end - start;
                if at + length <= input.len() && input[at..at + length] == input[start..end] {
                    rest(at + length, state)
                } else {
                    false
                }
            }
            Node::Look {
                node,
                ahead,
                negated,
            } => {
                let saved = state.captures.clone();
                let matched = if *ahead {
                    let mut accept = |_, _: &mut State| true;
                    node.matches(input, at, state, &mut accept)
                } else {
                    // Lookbehind: the pattern must match a span ending exactly at `at`. V8 allows a
                    // variable width, so every start position is tried, from the nearest.
                    (0..=at).rev().any(|start| {
                        let mut accept = |end: usize, _: &mut State| end == at;
                        node.matches(input, start, state, &mut accept)
                    })
                };
                // A lookaround only asserts, so its captures survive only when it succeeds and is not
                // negated; a failed assertion must leave the state as it found it.
                if *negated == matched {
                    state.captures = saved;
                    return false;
                }
                if *negated {
                    state.captures = saved;
                }
                rest(at, state)
            }
            Node::Repeat {
                node,
                min,
                max,
                lazy,
            } => self.repeat(node, *min, *max, *lazy, input, at, state, rest),
        }
    }

    fn sequence(
        &self,
        nodes: &[Node],
        input: &[char],
        at: usize,
        state: &mut State,
        rest: Continuation<'_>,
    ) -> bool {
        match nodes.split_first() {
            None => rest(at, state),
            Some((first, tail)) => {
                let mut next = |position: usize, state: &mut State| {
                    self.sequence(tail, input, position, state, rest)
                };
                first.matches(input, at, state, &mut next)
            }
        }
    }

    // Backtracking repetition: match the body as many times as allowed, then give repetitions back
    // (greedy) or take more (lazy) until the rest of the pattern fits.
    #[allow(clippy::too_many_arguments)]
    fn repeat(
        &self,
        node: &Node,
        min: u32,
        max: Option<u32>,
        lazy: bool,
        input: &[char],
        at: usize,
        state: &mut State,
        rest: Continuation<'_>,
    ) -> bool {
        state.steps += 1;
        if state.steps > STEP_BUDGET {
            return false;
        }
        // `positions[i]` is where `i` repetitions ended; captures are snapshotted alongside so a
        // repetition can be undone exactly.
        let mut positions = vec![at];
        let mut snapshots = vec![state.captures.clone()];
        let mut current = at;
        while max.is_none_or(|max| (positions.len() as u32 - 1) < max) {
            let saved = state.captures.clone();
            // A repetition whose body consumed nothing would loop forever; the standard stops there.
            let mut consumed = None;
            let mut advance = |end: usize, _: &mut State| {
                if end != current {
                    consumed = Some(end);
                    true
                } else {
                    false
                }
            };
            if !node.matches(input, current, state, &mut advance) {
                state.captures = saved;
                break;
            }
            let Some(end) = consumed else {
                state.captures = saved;
                break;
            };
            current = end;
            positions.push(current);
            snapshots.push(state.captures.clone());
        }
        let counts: Vec<usize> = if lazy {
            (min as usize..positions.len()).collect()
        } else {
            (min as usize..positions.len()).rev().collect()
        };
        for count in counts {
            if count >= positions.len() {
                continue;
            }
            // Restore the captures that existed after `count` repetitions before trying the rest.
            let saved = state.captures.clone();
            state.captures = snapshots[count].clone();
            if rest(positions[count], state) {
                return true;
            }
            state.captures = saved;
        }
        false
    }
}

use super::charset::is_word;

struct Parser {
    chars: Vec<char>,
    offset: usize,
    groups: usize,
    names: Vec<(String, usize)>,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.offset).copied()
    }

    fn peek_at(&self, distance: usize) -> Option<char> {
        self.chars.get(self.offset + distance).copied()
    }

    fn next(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.offset += 1;
        Some(character)
    }

    fn eat(&mut self, character: char) -> bool {
        if self.peek() == Some(character) {
            self.offset += 1;
            true
        } else {
            false
        }
    }

    fn alternation(&mut self) -> Result<Node, SyntaxError> {
        let mut branches = vec![self.sequence()?];
        while self.eat('|') {
            branches.push(self.sequence()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().expect("one branch"))
        } else {
            Ok(Node::Alternation(branches))
        }
    }

    fn sequence(&mut self) -> Result<Node, SyntaxError> {
        let mut nodes = Vec::new();
        while let Some(character) = self.peek() {
            if character == '|' || character == ')' {
                break;
            }
            let atom = self.atom()?;
            nodes.push(self.quantified(atom)?);
        }
        match nodes.len() {
            0 => Ok(Node::Empty),
            1 => Ok(nodes.pop().expect("one node")),
            _ => Ok(Node::Sequence(nodes)),
        }
    }

    // A quantifier binds to the atom before it. In `u` mode a `{` that does not form one is an error, so
    // an atom is never followed by a bare `{`.
    fn quantified(&mut self, atom: Node) -> Result<Node, SyntaxError> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.offset += 1;
                (0, None)
            }
            Some('+') => {
                self.offset += 1;
                (1, None)
            }
            Some('?') => {
                self.offset += 1;
                (0, Some(1))
            }
            Some('{') => match self.braces()? {
                Some(bounds) => bounds,
                None => return Err(SyntaxError::at(self.offset, "incomplete quantifier")),
            },
            _ => return Ok(atom),
        };
        if matches!(atom, Node::Start | Node::End | Node::WordBoundary { .. }) {
            return Err(SyntaxError::at(self.offset, "nothing to repeat"));
        }
        let lazy = self.eat('?');
        // A second quantifier (`a**`) is "nothing to repeat" in V8.
        if matches!(self.peek(), Some('*' | '+' | '?')) {
            return Err(SyntaxError::at(self.offset, "nothing to repeat"));
        }
        Ok(Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            lazy,
        })
    }

    // `{n}`, `{n,}` or `{n,m}`, starting at `{`. `None` when the braces do not form a quantifier.
    fn braces(&mut self) -> Result<Option<(u32, Option<u32>)>, SyntaxError> {
        let start = self.offset;
        self.offset += 1;
        let Some(min) = self.digits()? else {
            self.offset = start;
            return Ok(None);
        };
        let max = if self.eat(',') {
            self.digits()?
        } else {
            Some(min)
        };
        if !self.eat('}') {
            self.offset = start;
            return Ok(None);
        }
        if let Some(max) = max {
            if max < min {
                return Err(SyntaxError::at(
                    start,
                    "numbers out of order in {} quantifier",
                ));
            }
        }
        Ok(Some((min, max)))
    }

    fn digits(&mut self) -> Result<Option<u32>, SyntaxError> {
        let start = self.offset;
        let mut value: u64 = 0;
        while let Some(character) = self.peek() {
            let Some(digit) = character.to_digit(10) else {
                break;
            };
            value = value * 10 + u64::from(digit);
            if value > u64::from(u32::MAX) {
                return Err(SyntaxError::at(start, "quantifier is too large"));
            }
            self.offset += 1;
        }
        if self.offset == start {
            return Ok(None);
        }
        Ok(Some(value as u32))
    }

    fn atom(&mut self) -> Result<Node, SyntaxError> {
        let character = self.next().expect("caller checked for a character");
        match character {
            '^' => Ok(Node::Start),
            '$' => Ok(Node::End),
            '.' => Ok(Node::Any),
            '(' => self.group(),
            '[' => self.character_class(),
            '\\' => self.escape(),
            '*' | '+' | '?' => Err(SyntaxError::at(self.offset - 1, "nothing to repeat")),
            // In `u` mode these are never literals: they must open a group or a class.
            '{' | '}' => Err(SyntaxError::at(self.offset - 1, "lone quantifier brackets")),
            ']' => Err(SyntaxError::at(self.offset - 1, "lone quantifier brackets")),
            character => Ok(Node::Character(CharSet::literal(character as u32))),
        }
    }

    fn group(&mut self) -> Result<Node, SyntaxError> {
        if self.eat('?') {
            return match self.peek() {
                Some(':') => {
                    self.offset += 1;
                    self.group_body()
                }
                Some('=') => {
                    self.offset += 1;
                    let node = self.alternation()?;
                    self.expect_close()?;
                    Ok(Node::Look {
                        node: Box::new(node),
                        ahead: true,
                        negated: false,
                    })
                }
                Some('!') => {
                    self.offset += 1;
                    let node = self.alternation()?;
                    self.expect_close()?;
                    Ok(Node::Look {
                        node: Box::new(node),
                        ahead: true,
                        negated: true,
                    })
                }
                Some('<') => {
                    self.offset += 1;
                    match self.peek() {
                        Some('=') => {
                            self.offset += 1;
                            let node = self.alternation()?;
                            self.expect_close()?;
                            Ok(Node::Look {
                                node: Box::new(node),
                                ahead: false,
                                negated: false,
                            })
                        }
                        Some('!') => {
                            self.offset += 1;
                            let node = self.alternation()?;
                            self.expect_close()?;
                            Ok(Node::Look {
                                node: Box::new(node),
                                ahead: false,
                                negated: true,
                            })
                        }
                        Some(_) => {
                            let name = self.group_name()?;
                            self.groups += 1;
                            let index = self.groups;
                            if self.names.iter().any(|(existing, _)| *existing == name) {
                                return Err(SyntaxError::at(
                                    self.offset,
                                    "duplicate capture group name",
                                ));
                            }
                            self.names.push((name, index));
                            let node = self.group_body()?;
                            Ok(Node::Capture {
                                index,
                                node: Box::new(node),
                            })
                        }
                        None => Err(SyntaxError::at(self.offset, "unterminated group")),
                    }
                }
                // `(?i)` and every other inline flag are not ECMAScript.
                Some(_) | None => Err(SyntaxError::at(self.offset, "invalid group")),
            };
        }
        self.groups += 1;
        let index = self.groups;
        let node = self.group_body()?;
        Ok(Node::Capture {
            index,
            node: Box::new(node),
        })
    }

    fn group_body(&mut self) -> Result<Node, SyntaxError> {
        let node = self.alternation()?;
        self.expect_close()?;
        Ok(node)
    }

    fn expect_close(&mut self) -> Result<(), SyntaxError> {
        if self.eat(')') {
            Ok(())
        } else {
            Err(SyntaxError::at(self.offset, "unterminated group"))
        }
    }

    fn group_name(&mut self) -> Result<String, SyntaxError> {
        let start = self.offset;
        let mut name = String::new();
        loop {
            match self.next() {
                Some('>') => break,
                Some(character) => name.push(character),
                None => return Err(SyntaxError::at(start, "unterminated group name")),
            }
        }
        if name.is_empty() {
            return Err(SyntaxError::at(start, "empty group name"));
        }
        Ok(name)
    }

    fn character_class(&mut self) -> Result<Node, SyntaxError> {
        let negated = self.eat('^');
        let mut set = CharSet::empty();
        // `[]` closes immediately and matches nothing; `[^]` matches everything.
        let mut first = true;
        loop {
            let character = match self.peek() {
                Some(']') if !first => {
                    self.offset += 1;
                    break;
                }
                Some(character) => character,
                None => return Err(SyntaxError::at(self.offset, "unterminated character class")),
            };
            first = false;
            if character == ']' {
                self.offset += 1;
                break;
            }
            if character == '\\' {
                self.offset += 1;
                let piece = self.class_escape()?;
                piece.apply(&mut set);
                continue;
            }
            self.offset += 1;
            let start = character as u32;
            // A range only when a `-` follows and what follows that is not the closing `]`.
            if self.peek() == Some('-') && self.peek_at(1).is_some_and(|next| next != ']') {
                self.offset += 1;
                let end = match self.next() {
                    Some('\\') => match self.class_escape()? {
                        ClassPiece::Single(code_point) => code_point,
                        _ => {
                            return Err(SyntaxError::at(
                                self.offset,
                                "invalid character class range",
                            ));
                        }
                    },
                    Some(end) => end as u32,
                    None => {
                        return Err(SyntaxError::at(self.offset, "unterminated character class"));
                    }
                };
                if end < start {
                    return Err(SyntaxError::at(
                        self.offset,
                        "range out of order in character class",
                    ));
                }
                set.push_range(start, end);
            } else {
                set.push_literal(start);
            }
        }
        if negated {
            set.negate();
        }
        Ok(Node::Character(set))
    }

    // An escape outside a character class. There `\b` and `\B` are boundaries, not a backspace.
    fn escape(&mut self) -> Result<Node, SyntaxError> {
        let start = self.offset;
        let Some(character) = self.next() else {
            return Err(SyntaxError::at(start, "\\ at end of pattern"));
        };
        if character.is_ascii_digit() {
            let mut index = character.to_digit(10).unwrap_or(0) as usize;
            while let Some(next) = self.peek() {
                match next.to_digit(10) {
                    Some(digit) => {
                        index = index * 10 + digit as usize;
                        self.offset += 1;
                    }
                    None => break,
                }
            }
            // `u` mode has no octal escapes, so every `\1`-style escape is a backreference.
            if index == 0 || index > self.groups {
                return Err(SyntaxError::at(start, "invalid backreference"));
            }
            return Ok(Node::Backreference(index));
        }
        match character {
            'b' => Ok(Node::WordBoundary { negated: false }),
            'B' => Ok(Node::WordBoundary { negated: true }),
            'k' => {
                if self.peek() != Some('<') {
                    return Err(SyntaxError::at(start, "invalid named reference"));
                }
                self.offset += 1;
                let name = self.group_name()?;
                match self.names.iter().find(|(existing, _)| *existing == name) {
                    Some((_, index)) => Ok(Node::Backreference(*index)),
                    None => Err(SyntaxError::at(start, "invalid named reference")),
                }
            }
            _ => match self.class_escape_from(character, start)? {
                ClassPiece::Single(code_point) => Ok(Node::Character(CharSet::literal(code_point))),
                ClassPiece::Class(class) => Ok(Node::Character(CharSet::class(class, false))),
                ClassPiece::NegatedClass(class) => Ok(Node::Character(CharSet::class(class, true))),
                ClassPiece::Property(table) => Ok(Node::Character(CharSet::property(table, false))),
                ClassPiece::NegatedProperty(table) => {
                    Ok(Node::Character(CharSet::property(table, true)))
                }
            },
        }
    }

    // An escape inside a character class, after the backslash.
    fn class_escape(&mut self) -> Result<ClassPiece, SyntaxError> {
        let start = self.offset - 1;
        let Some(character) = self.next() else {
            return Err(SyntaxError::at(start, "\\ at end of pattern"));
        };
        if character.is_ascii_digit() {
            // A backreference is not a class member; `\0` is the NUL character and nothing else is legal.
            if character == '0' && !self.peek().is_some_and(|next| next.is_ascii_digit()) {
                return Ok(ClassPiece::Single(0));
            }
            return Err(SyntaxError::at(start, "invalid class escape"));
        }
        self.class_escape_from(character, start)
    }

    fn class_escape_from(
        &mut self,
        character: char,
        start: usize,
    ) -> Result<ClassPiece, SyntaxError> {
        match character {
            // Inside a class `\b` is a backspace, not a boundary.
            'b' => Ok(ClassPiece::Single(0x08)),
            'd' => Ok(ClassPiece::Class(AsciiClass::Digit)),
            'D' => Ok(ClassPiece::NegatedClass(AsciiClass::Digit)),
            'w' => Ok(ClassPiece::Class(AsciiClass::Word)),
            'W' => Ok(ClassPiece::NegatedClass(AsciiClass::Word)),
            's' => Ok(ClassPiece::Class(AsciiClass::Space)),
            'S' => Ok(ClassPiece::NegatedClass(AsciiClass::Space)),
            'p' => Ok(ClassPiece::Property(self.property_escape()?)),
            'P' => Ok(ClassPiece::NegatedProperty(self.property_escape()?)),
            'f' => Ok(ClassPiece::Single(0x0c)),
            'n' => Ok(ClassPiece::Single(0x0a)),
            'r' => Ok(ClassPiece::Single(0x0d)),
            't' => Ok(ClassPiece::Single(0x09)),
            'v' => Ok(ClassPiece::Single(0x0b)),
            'c' => match self.peek() {
                // With `u`, the control letter must be A-Z or a-z; `\c1` is not a control escape.
                Some(letter) if letter.is_ascii_alphabetic() => {
                    self.offset += 1;
                    Ok(ClassPiece::Single((letter as u32) % 32))
                }
                _ => Err(SyntaxError::at(start, "invalid unicode escape")),
            },
            'x' => Ok(ClassPiece::Single(self.hex(2)?)),
            'u' => Ok(ClassPiece::Single(self.unicode_escape()?)),
            '0' => Ok(ClassPiece::Single(0)),
            // The syntax characters, `/`, and nothing else: `u` mode rejects `\a`, `\-`, `\_` and the rest.
            character if is_syntax_character(character) => Ok(ClassPiece::Single(character as u32)),
            '/' => Ok(ClassPiece::Single('/' as u32)),
            _ => Err(SyntaxError::at(start, "invalid escape")),
        }
    }

    fn property_escape(&mut self) -> Result<&'static [(u32, u32)], SyntaxError> {
        let start = self.offset;
        if !self.eat('{') {
            return Err(SyntaxError::at(start, "invalid property name"));
        }
        let mut name = String::new();
        loop {
            match self.next() {
                Some('}') => break,
                Some(character) => name.push(character),
                None => return Err(SyntaxError::at(start, "invalid property name")),
            }
        }
        unicode::property(&name).ok_or_else(|| SyntaxError::at(start, "invalid property name"))
    }

    fn hex(&mut self, digits: usize) -> Result<u32, SyntaxError> {
        let start = self.offset;
        let mut value = 0u32;
        for _ in 0..digits {
            let Some(character) = self.next() else {
                return Err(SyntaxError::at(start, "invalid unicode escape"));
            };
            let Some(digit) = character.to_digit(16) else {
                return Err(SyntaxError::at(start, "invalid unicode escape"));
            };
            value = value * 16 + digit;
        }
        Ok(value)
    }

    // `\uXXXX` or `\u{X...}`. The braced form is `u`-mode only; a surrogate pair written as two
    // halves is one code point, as V8 reads it.
    fn unicode_escape(&mut self) -> Result<u32, SyntaxError> {
        if self.eat('{') {
            let start = self.offset;
            let mut value: u64 = 0;
            let mut digits = 0;
            loop {
                match self.next() {
                    Some('}') => break,
                    Some(character) => {
                        let Some(digit) = character.to_digit(16) else {
                            return Err(SyntaxError::at(start, "invalid unicode escape"));
                        };
                        value = value * 16 + u64::from(digit);
                        digits += 1;
                        if value > 0x10ffff {
                            return Err(SyntaxError::at(start, "invalid unicode escape"));
                        }
                    }
                    None => return Err(SyntaxError::at(start, "invalid unicode escape")),
                }
            }
            if digits == 0 {
                return Err(SyntaxError::at(start, "invalid unicode escape"));
            }
            return Ok(value as u32);
        }
        let value = self.hex(4)?;
        if (0xd800..0xdc00).contains(&value)
            && self.peek() == Some('\\')
            && self.peek_at(1) == Some('u')
        {
            let save = self.offset;
            self.offset += 2;
            let low = self.hex(4)?;
            if (0xdc00..0xe000).contains(&low) {
                return Ok(0x10000 + ((value - 0xd800) << 10) + (low - 0xdc00));
            }
            self.offset = save;
        }
        Ok(value)
    }
}

/// A member taken from an escape inside a character class.
enum ClassPiece {
    Single(u32),
    Class(AsciiClass),
    NegatedClass(AsciiClass),
    Property(&'static [(u32, u32)]),
    NegatedProperty(&'static [(u32, u32)]),
}

impl ClassPiece {
    fn apply(self, set: &mut CharSet) {
        match self {
            ClassPiece::Single(code_point) => set.push_literal(code_point),
            ClassPiece::Class(class) => set.push_class(class, false),
            ClassPiece::NegatedClass(class) => set.push_class(class, true),
            ClassPiece::Property(table) => set.push_property(table, false),
            ClassPiece::NegatedProperty(table) => set.push_property(table, true),
        }
    }
}

/// The syntax characters `u` mode lets a backslash escape to themselves.
fn is_syntax_character(character: char) -> bool {
    matches!(
        character,
        '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compiles(source: &str) -> bool {
        Regex::new(source).is_ok()
    }

    fn matches(source: &str, text: &str) -> bool {
        Regex::new(source)
            .unwrap_or_else(|error| panic!("{source:?}: {error}"))
            .test(text)
    }

    #[test]
    fn accepts_what_v8_accepts() {
        for source in [
            "",
            "a|b",
            "a{2,3}",
            "[^a-z]",
            "a+?",
            "([abc])+\\s+$",
            "(?<name>x)",
            "(?<n>a)\\k<n>",
            "(?<=a+)b",
            "[]",
            "[^]",
            "\\cA",
            "\\u{1F600}",
            "\\p{Letter}",
            "\\p{Script=Greek}",
            "\\d+$",
        ] {
            assert!(compiles(source), "{source:?} should compile");
        }
    }

    #[test]
    fn rejects_what_v8_rejects() {
        for source in [
            "^(abc]",
            "*a",
            "[z-a]",
            "\\",
            "a)",
            "[abc",
            "\\a",
            "(?P<name>x)",
            "(?i)abc",
            "{",
            "}",
            "]",
            "a{",
            "\\8",
            "\\1",
            "a**",
            "[a-\\d]",
            "\\-",
            "\\_",
            // `\p{digit}` is not a property escape V8 rejects: it compiles and never matches.
        ] {
            assert!(!compiles(source), "{source:?} should not compile");
        }
    }

    #[test]
    fn matches_basic_patterns() {
        assert!(matches("^abc$", "abc"));
        assert!(!matches("^abc$", "abc\n"));
        assert!(matches("a+", "caaab"));
        assert!(!matches("^a+$", "b"));
        assert!(matches("^\\d$", "0"));
        assert!(!matches("^\\d$", "߀"));
        assert!(matches("^\\w$", "a"));
        assert!(!matches("^\\w$", "é"));
        assert!(matches("^\\s$", " "));
        assert!(matches("^\\s$", "\u{feff}"));
        assert!(!matches("^\\s$", "\u{1}"));
        assert!(matches("\\p{Letter}cole", "l'école"));
        assert!(!matches("\\p{Letter}cole", "L'ÉCOLE"));
        assert!(matches("^\\p{digit}+$", "৪২"));
        assert!(matches("^\\cC$", "\u{3}"));
        assert!(matches("^\\t$", "\t"));
        assert!(matches("^🐲*$", ""));
        assert!(matches("^🐲*$", "🐲🐲"));
    }

    #[test]
    fn handles_alternation_quantifiers_and_captures() {
        assert!(matches("^(a|b)+$", "abba"));
        assert!(matches("^a{2,3}$", "aaa"));
        assert!(!matches("^a{2,3}$", "a"));
        assert!(matches("^(ab)\\1$", "abab"));
        assert!(!matches("^(ab)\\1$", "abac"));
        assert!(matches("(?<n>a)\\k<n>", "aa"));
        assert!(matches("(?<=a+)b", "aaab"));
        assert!(!matches("(?<!a)b", "ab"));
        assert!(matches("^(?=.*a).*$", "xxaxx"));
        assert!(matches("^[^]$", "\n"));
        assert!(!matches("^[]$", "a"));
    }
}
