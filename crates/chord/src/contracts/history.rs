// The type-level history of a contract: every version's members and the changes that produced it.
//
// The original's `history.ts` is almost entirely TypeScript type machinery: `CurrentStep`, `StepAt`,
// `OlderVersions`, `ChangesAfter`, `Increment`. All of it exists so `evolve` can check, at compile time,
// which mappings an `accepts` table owes. Rust has no per-version literal types, so what remains is the
// runtime half: [`Change`], the one fact `checkAccepts` reads.
//
// The design's own rule is not typed here either: versions are numbers in a `Vec<VersionData>` and the
// checks are made when a contract declares an `accepts` table, where the original also checks them again
// at runtime (`checkAccepts`).

/// A member's side that an edit changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChangeSide {
    /// A state member's schema.
    State,
    /// A method's arguments.
    Args,
    /// A method's result.
    Result,
    /// A keyed member's schema.
    Keyed,
    /// An event member's schema.
    Event,
}

impl ChangeSide {
    /// The side as the original's `Change` tuple spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            ChangeSide::State => "state",
            ChangeSide::Args => "args",
            ChangeSide::Result => "result",
            ChangeSide::Keyed => "keyed",
            ChangeSide::Event => "event",
        }
    }
}

/// What one edit changed: one side of one member.
///
/// `keyed` is a `local` contract's keyed member, `event` an event member.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Change {
    /// The member's name.
    pub member: String,
    /// The side the edit changed.
    pub side: ChangeSide,
}

impl Change {
    /// The change of one member's side.
    pub fn new(member: impl Into<String>, side: ChangeSide) -> Change {
        Change {
            member: member.into(),
            side,
        }
    }

    /// The change as the original's `[member, side]` tuple.
    pub fn to_json(&self) -> dpi_schema::Value {
        dpi_schema::Value::array([
            dpi_schema::Value::string(self.member.as_str()),
            dpi_schema::Value::string(self.side.as_str()),
        ])
    }
}
