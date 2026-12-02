// Resource conflicts and warnings a loaded configuration can report.
//
// `core/diagnostics.ts` is types only: an extension, a skill, a prompt and a theme all compete for
// names, and the loser of that competition is reported rather than silently dropped. The types are
// here, unchanged, because the loaders in both this crate and its callers build them.

/// One name that two loaded resources claim.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceCollision {
    /// What kind of resource collided.
    pub resource_type: ResourceType,
    /// The contended name: a skill name, a command/tool/flag name, a prompt name or a theme name.
    pub name: String,
    /// The path that won, which is the one later loaders see.
    pub winner_path: String,
    /// The path that lost.
    pub loser_path: String,
    /// Where the winner came from, such as `npm:foo`, `git:...` or `local`.
    pub winner_source: Option<String>,
    /// Where the loser came from.
    pub loser_source: Option<String>,
}

/// The kinds of resource that claim names in one namespace.
///
/// The original writes this union inline in the field. Naming it keeps the tag typed rather than
/// compared as a string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceType {
    /// An extension.
    Extension,
    /// A skill.
    Skill,
    /// A prompt.
    Prompt,
    /// A theme.
    Theme,
}

impl ResourceType {
    /// The wire spelling, which is also the original's union member.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ResourceType::Extension => "extension",
            ResourceType::Skill => "skill",
            ResourceType::Prompt => "prompt",
            ResourceType::Theme => "theme",
        }
    }
}

/// Something worth telling the owner about while loading configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceDiagnostic {
    /// How serious it is.
    pub level: DiagnosticLevel,
    /// The text a caller renders.
    pub message: String,
    /// The file it concerns, when it concerns one.
    pub path: Option<String>,
    /// The collision, present exactly when `level` is [`DiagnosticLevel::Collision`].
    pub collision: Option<ResourceCollision>,
}

/// The severity of a [`ResourceDiagnostic`].
///
/// The original distinguishes a collision from a warning because a collision has structured fields a
/// caller renders differently. It is a separate variant here, and keeping a `collision` member as
/// well means the payload a `match` does not read is still reachable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticLevel {
    /// Degraded but usable.
    Warning,
    /// Not usable.
    Error,
    /// Two resources claimed one name; the winner is in use.
    Collision,
}
