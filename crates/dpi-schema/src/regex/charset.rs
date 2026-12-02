// The character sets a pattern node matches: literals, ranges, ASCII classes and Unicode properties.

use crate::unicode;

/// A set of code points, as a union of members, optionally negated.
///
/// A single-character node carries one of these. The common cases (`\d`, a literal, `[a-z]`) keep a
/// dedicated shape so matching them does not scan a list; a class that mixes members (`[\d\s_]`, `[\D]`)
/// keeps the list. Negation is a flag on the whole set, as `[^...]` writes it, and a member can be
/// negated too, as `[\D]` writes it, which is why a member is itself a set.
#[derive(Debug)]
pub(crate) struct CharSet {
    negated: bool,
    members: Members,
}

#[derive(Debug)]
enum Members {
    /// A fast path for one member, which covers `\d`, `\w`, `\s`, one `\p{...}` and a range.
    Single(Member),
    /// A union of members.
    Union(Vec<Member>),
}

/// One member of a set.
#[derive(Clone, Debug)]
enum Member {
    /// A literal range, inclusive.
    Range(u32, u32),
    /// `\d`.
    Digit,
    /// `\w`.
    Word,
    /// `\s`, which is `\p{White_Space}`.
    Space,
    /// `\p{...}`.
    Property(&'static [(u32, u32)]),
    /// `\D`, `\W`, `\S`: a class's complement.
    NotClass(AsciiClass),
    /// `\P{...}`. The complement of `\p{ASCII}` is not a special case: it is a table like any other
    /// property, so one variant covers every `\P{...}`.
    NotProperty(&'static [(u32, u32)]),
}

/// The three ASCII classes ECMAScript defines.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AsciiClass {
    /// `\d`: `[0-9]`.
    Digit,
    /// `\w`: `[A-Za-z0-9_]`.
    Word,
    /// `\s`: the ECMAScript whitespace set, which includes non-ASCII code points.
    Space,
}

impl CharSet {
    /// A set of one literal code point.
    pub(crate) fn literal(code_point: u32) -> CharSet {
        CharSet {
            negated: false,
            members: Members::Single(Member::Range(code_point, code_point)),
        }
    }

    /// `\d`, `\w` or `\s`, or their negations.
    pub(crate) fn class(class: AsciiClass, negated: bool) -> CharSet {
        let member = match class {
            AsciiClass::Digit => Member::Digit,
            AsciiClass::Word => Member::Word,
            AsciiClass::Space => Member::Space,
        };
        CharSet {
            negated,
            members: Members::Single(member),
        }
    }

    /// `\p{...}` or `\P{...}`.
    pub(crate) fn property(table: &'static [(u32, u32)], negated: bool) -> CharSet {
        CharSet {
            negated: false,
            members: Members::Single(if negated {
                Member::NotProperty(table)
            } else {
                Member::Property(table)
            }),
        }
    }

    /// An empty set, for `[]`.
    pub(crate) fn empty() -> CharSet {
        CharSet {
            negated: false,
            members: Members::Union(Vec::new()),
        }
    }

    /// Adds a member to the set, widening the fast path to a union when needed.
    fn push(&mut self, member: Member) {
        match &mut self.members {
            Members::Single(existing) => {
                let existing = existing.clone();
                self.members = Members::Union(vec![existing, member]);
            }
            Members::Union(members) => members.push(member),
        }
    }

    /// Adds a literal code point.
    pub(crate) fn push_literal(&mut self, code_point: u32) {
        self.push(Member::Range(code_point, code_point));
    }

    /// Adds a range.
    pub(crate) fn push_range(&mut self, start: u32, end: u32) {
        self.push(Member::Range(start, end));
    }

    /// Adds `\d`, `\w`, `\s` or a complement of one.
    pub(crate) fn push_class(&mut self, class: AsciiClass, negated: bool) {
        self.push(if negated {
            Member::NotClass(class)
        } else {
            match class {
                AsciiClass::Digit => Member::Digit,
                AsciiClass::Word => Member::Word,
                AsciiClass::Space => Member::Space,
            }
        });
    }

    /// Adds `\p{...}` or `\P{...}`.
    pub(crate) fn push_property(&mut self, table: &'static [(u32, u32)], negated: bool) {
        self.push(if negated {
            Member::NotProperty(table)
        } else {
            Member::Property(table)
        });
    }

    /// `[^...]`.
    pub(crate) fn negate(&mut self) {
        self.negated = !self.negated;
    }

    /// Whether the set matches `code_point`.
    pub(crate) fn contains(&self, code_point: u32) -> bool {
        let member = match &self.members {
            Members::Single(member) => member.matches(code_point),
            Members::Union(members) => members.iter().any(|member| member.matches(code_point)),
        };
        member != self.negated
    }
}

impl Member {
    fn matches(&self, code_point: u32) -> bool {
        match self {
            Member::Range(start, end) => (*start..=*end).contains(&code_point),
            Member::Digit => is_ascii_digit(code_point),
            Member::Word => is_word(code_point),
            Member::Space => in_white_space(code_point),
            Member::Property(table) => unicode::in_ranges(table, code_point),
            Member::NotClass(class) => !class_member(*class, code_point),
            Member::NotProperty(table) => !unicode::in_ranges(table, code_point),
        }
    }
}

fn class_member(class: AsciiClass, code_point: u32) -> bool {
    match class {
        AsciiClass::Digit => is_ascii_digit(code_point),
        AsciiClass::Word => is_word(code_point),
        AsciiClass::Space => in_white_space(code_point),
    }
}

/// `\d`: `[0-9]`, and deliberately not `\p{Nd}`, which includes every scripts' digits.
pub(crate) fn is_ascii_digit(code_point: u32) -> bool {
    (0x30..=0x39).contains(&code_point)
}

/// `\w`: `[A-Za-z0-9_]`.
pub(crate) fn is_word(code_point: u32) -> bool {
    (0x30..=0x39).contains(&code_point)
        || (0x41..=0x5a).contains(&code_point)
        || (0x5f == code_point)
        || (0x61..=0x7a).contains(&code_point)
}

/// `\s`: the ECMAScript white-space set, which is `\p{White_Space}` plus U+FEFF.
pub(crate) fn in_white_space(code_point: u32) -> bool {
    code_point == 0xfeff || unicode::in_ranges(unicode::WHITE_SPACE, code_point)
}

/// Whether a code point is a line terminator, which `.` and a `u`-mode `$` exclude.
pub(crate) fn is_line_terminator(code_point: u32) -> bool {
    matches!(code_point, 0x0a | 0x0d | 0x2028 | 0x2029)
}
