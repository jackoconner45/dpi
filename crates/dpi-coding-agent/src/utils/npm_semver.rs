// npm's semver, as `core/package-manager.ts` uses it.
//
// ## Why this is a port and not a dependency
//
// `package-manager.ts` imports six functions from the `semver` package: `valid`, `validRange`, `gt`,
// `satisfies`, `maxSatisfying` and `rcompare`. "Use Rust's `semver` crate" is the obvious move and it is
// wrong: npm's dialect is not the crate's. npm accepts `^`, `~`, `x`/`*` wildcards, `||` unions, hyphen
// ranges and space-separated conjunctions, and it has a prerelease rule the crate does not share - a
// prerelease version only satisfies a range that names a prerelease of the same tuple. The recorded
// oracle shows the difference concretely: `^1.2.3` normalizes to `>=1.2.3 <2.0.0-0`, an upper bound
// with a prerelease tag, which is how npm excludes `2.0.0-rc.1`.
//
// So this implements npm's rules, and `tools/suites/coding_agent_semver.mjs` records the real package's
// answers for the cases below. Nothing here is reasoned about that the oracle could have decided.
//
// ## Scope
//
// Only what the caller uses. `satisfies`, `max_satisfying` and `gt` are implemented over the same parsed
// range representation, so there is one grammar rather than three matchers that could disagree.

use std::cmp::Ordering;

/// A parsed semver version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// The major component.
    pub major: u64,
    /// The minor component.
    pub minor: u64,
    /// The patch component.
    pub patch: u64,
    /// Prerelease identifiers, already split on `.`.
    pub prerelease: Vec<String>,
    /// Build metadata, which never affects precedence.
    pub build: Vec<String>,
}

impl Version {
    /// `valid`: the normalized version a string names, or `None` when it is not a version.
    ///
    /// npm accepts a leading `v` or `=` and surrounding whitespace, then normalizes by dropping them.
    /// Build metadata is kept in the parsed value but never compared.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        let body = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('='))
            .unwrap_or(trimmed);
        // A build suffix is not part of the comparison, so it is split off before the numeric parts.
        let (core_and_pre, build) = match body.split_once('+') {
            Some((left, right)) => (left, right.split('.').map(str::to_owned).collect()),
            None => (body, Vec::new()),
        };
        let (core, pre) = match core_and_pre.split_once('-') {
            Some((left, right)) => (left, right),
            None => (core_and_pre, ""),
        };

        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() != 3 {
            return None;
        }
        let number = |part: &str| -> Option<u64> {
            // A numeric identifier may not carry leading zeros beyond a single `0`, which npm rejects.
            if part.is_empty() || (part.len() > 1 && part.starts_with('0')) {
                return None;
            }
            part.parse::<u64>().ok()
        };
        let major = number(parts[0])?;
        let minor = number(parts[1])?;
        let patch = number(parts[2])?;

        let prerelease: Vec<String> = if pre.is_empty() {
            Vec::new()
        } else {
            let identifiers: Vec<String> = pre.split('.').map(str::to_owned).collect();
            // An empty identifier (`1.2.3-`) is invalid.
            if identifiers.iter().any(String::is_empty) {
                return None;
            }
            identifiers
        };

        Some(Self {
            major,
            minor,
            patch,
            prerelease,
            build,
        })
    }

    /// The normalized text `valid` answers.
    ///
    /// npm's normalized form keeps the core and the prerelease and DROPS the build metadata, so
    /// `valid("1.2.3+build.5")` answers `"1.2.3"`. The build is still parsed (it just never affects
    /// precedence), which is why it is kept on the struct and omitted here.
    #[must_use]
    pub fn to_normalized(&self) -> String {
        let mut text = format!("{}.{}.{}", self.major, self.minor, self.patch);
        if !self.prerelease.is_empty() {
            text.push('-');
            text.push_str(&self.prerelease.join("."));
        }
        text
    }

    /// Whether this is a prerelease, which decides whether it can satisfy a plain range.
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        !self.prerelease.is_empty()
    }

    /// The `(major, minor, patch)` tuple, which the prerelease rule compares.
    #[must_use]
    pub fn tuple(&self) -> (u64, u64, u64) {
        (self.major, self.minor, self.patch)
    }

    /// Semver precedence, ignoring build metadata.
    fn compare_precedence(&self, other: &Self) -> Ordering {
        let core =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if core != Ordering::Equal {
            return core;
        }
        // A release outranks any prerelease of the same tuple.
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => compare_prerelease(&self.prerelease, &other.prerelease),
        }
    }
}

/// Prerelease identifier precedence: a numeric identifier compares numerically and ranks below an
/// alphanumeric one, and a shorter list that is a prefix ranks lower.
fn compare_prerelease(left: &[String], right: &[String]) -> Ordering {
    for (a, b) in left.iter().zip(right.iter()) {
        let a_numeric = a.chars().all(|c| c.is_ascii_digit());
        let b_numeric = b.chars().all(|c| c.is_ascii_digit());
        let ordering = match (a_numeric, b_numeric) {
            (true, true) => a
                .parse::<u64>()
                .unwrap_or(u64::MAX)
                .cmp(&b.parse::<u64>().unwrap_or(u64::MAX)),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => a.cmp(b),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

/// `gt`: whether `left` has higher precedence than `right`.
#[must_use]
pub fn gt(left: &Version, right: &Version) -> bool {
    left.compare_precedence(right) == Ordering::Greater
}

/// `rcompare`: descending precedence, for picking the newest version.
#[must_use]
pub fn rcompare(left: &Version, right: &Version) -> Ordering {
    right.compare_precedence(left)
}

/// One comparator in a range, such as `>=1.2.3`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operator {
    /// `>=`.
    GreaterOrEqual,
    /// `>`.
    Greater,
    /// `<=`.
    LessOrEqual,
    /// `<`.
    Less,
    /// `=`, the default for a bare version.
    Equal,
}

/// A bare version with at least one wildcard component, such as `1.2.x`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Partial {
    major: Option<u64>,
    minor: Option<u64>,
    patch: Option<u64>,
    /// Prerelease identifiers, only meaningful when every numeric part is present.
    prerelease: Vec<String>,
}

impl Partial {
    /// Parses a possibly-partial version, where `x`, `X` or `*` means "any".
    fn parse(text: &str) -> Option<Self> {
        if text.is_empty() || text == "*" || text.eq_ignore_ascii_case("x") {
            return Some(Self {
                major: None,
                minor: None,
                patch: None,
                prerelease: Vec::new(),
            });
        }
        let (core, pre) = match text.split_once('-') {
            Some((left, right)) => (left, Some(right)),
            None => (text, None),
        };
        let numeric = |part: &str| -> Option<Option<u64>> {
            if part.eq_ignore_ascii_case("x") || part == "*" {
                return Some(None);
            }
            if part.is_empty() || (part.len() > 1 && part.starts_with('0')) {
                return None;
            }
            part.parse::<u64>().ok().map(Some)
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() > 3 {
            return None;
        }
        let major = numeric(parts[0])?;
        // A wildcard at one level makes every deeper level wild too, which is npm's `1.x.5` rule.
        //
        // A MISSING component is different from a wildcard one only in how the range is written: `~1`
        // and `~1.x` mean the same thing, so a missing minor/patch is simply `None`. An earlier version
        // returned "any version" for a lone major, which made `~1` mean `>=0.0.0` and let `2.0.0`
        // satisfy it.
        let minor = match parts.get(1) {
            Some(part) if major.is_some() => numeric(part)?,
            _ => None,
        };
        let patch = match parts.get(2) {
            Some(part) if minor.is_some() => numeric(part)?,
            _ => None,
        };
        let prerelease = match pre {
            Some(pre) if !pre.is_empty() => pre.split('.').map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        Some(Self {
            major,
            minor,
            patch,
            prerelease,
        })
    }

    /// The lowest version the partial admits, with `None` components read as zero.
    fn floor(&self) -> Version {
        Version {
            major: self.major.unwrap_or(0),
            minor: self.minor.unwrap_or(0),
            patch: self.patch.unwrap_or(0),
            prerelease: self.prerelease.clone(),
            build: Vec::new(),
        }
    }

    /// The version just past the partial's last fixed component, as a `-0` prerelease so that a
    /// prerelease of the next tuple is excluded.
    fn ceiling(&self) -> Option<Version> {
        match (self.major, self.minor, self.patch) {
            (None, _, _) => None,
            (Some(major), None, _) => Some(Version {
                major: major + 1,
                minor: 0,
                patch: 0,
                prerelease: vec!["0".to_owned()],
                build: Vec::new(),
            }),
            (Some(major), Some(minor), None) => Some(Version {
                major,
                minor: minor + 1,
                patch: 0,
                prerelease: vec!["0".to_owned()],
                build: Vec::new(),
            }),
            (Some(major), Some(minor), Some(patch)) => Some(Version {
                major,
                minor,
                patch: patch + 1,
                prerelease: Vec::new(),
                build: Vec::new(),
            }),
        }
    }
}

/// A testable comparator: an operator and the version it applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Comparator {
    operator: Operator,
    version: Version,
}

impl Comparator {
    /// Whether `candidate` passes this comparator, ignoring the prerelease rule.
    fn test(&self, candidate: &Version) -> bool {
        let ordering = candidate.compare_precedence(&self.version);
        match self.operator {
            Operator::GreaterOrEqual => ordering != Ordering::Less,
            Operator::Greater => ordering == Ordering::Greater,
            Operator::LessOrEqual => ordering != Ordering::Greater,
            Operator::Less => ordering == Ordering::Less,
            Operator::Equal => ordering == Ordering::Equal,
        }
    }
}

/// A parsed range: a union of conjunctions of comparators. `None` comparators mean "any version".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Range {
    /// One entry per `||` alternative; each is a conjunction. An empty conjunction matches everything.
    sets: Vec<Vec<Comparator>>,
    /// The normalized text `validRange` answers.
    normalized: String,
}

impl Range {
    /// `validRange`: the normalized range a string names, or `None` when it is not a range.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        // An empty string and a lone `*` both mean "any version", and npm normalizes them to `*`.
        if trimmed.is_empty() || trimmed == "*" {
            return Some(Self {
                sets: vec![Vec::new()],
                normalized: "*".to_owned(),
            });
        }

        let mut sets = Vec::new();
        for alternative in trimmed.split("||") {
            let mut comparators = Vec::new();
            // A `None` here means the alternative is not a range at all, such as the dist-tag
            // `latest`, which makes the whole range invalid.
            let tokens = expand_hyphen(alternative.trim())?;
            for token in tokens {
                let parsed = parse_comparator(&token)?;
                comparators.extend(parsed);
            }
            sets.push(comparators);
        }

        let normalized = sets
            .iter()
            .map(|set| {
                set.iter()
                    .map(describe_comparator)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>()
            .join("||");
        Some(Self { sets, normalized })
    }

    /// The normalized text, which is `validRange`'s answer.
    #[must_use]
    pub fn normalized(&self) -> &str {
        &self.normalized
    }

    /// `satisfies`: whether `candidate` is in this range, applying npm's prerelease rule.
    ///
    /// A prerelease only satisfies a comparator set that names a prerelease of the same
    /// `(major, minor, patch)` tuple. That rule is why `2.0.0-rc.1` is outside `^1.2.3` but inside
    /// `>=2.0.0-rc.1`: the first set has no prerelease at that tuple, so the candidate is excluded even
    /// though its ordering would pass.
    #[must_use]
    pub fn satisfies(&self, candidate: &Version) -> bool {
        self.sets.iter().any(|set| {
            if !set.iter().all(|comparator| comparator.test(candidate)) {
                return false;
            }
            if !candidate.is_prerelease() {
                return true;
            }
            set.iter().any(|comparator| {
                comparator.version.is_prerelease()
                    && comparator.version.tuple() == candidate.tuple()
            })
        })
    }
}

/// Expands a hyphen range (`1.2 - 1.4`) into comparator tokens.
///
/// Returns `None` when a side is not a version, which makes the whole range invalid.
fn expand_hyphen(text: &str) -> Option<Vec<String>> {
    if let Some((left, right)) = text.split_once(" - ") {
        let low = Partial::parse(left.trim())?;
        let high = Partial::parse(right.trim())?;
        let mut tokens = vec![format!(">={}", low.floor().to_normalized())];
        // A COMPLETE upper version is inclusive (`1.2.3 - 1.4.0` is `<=1.4.0`), while a partial one
        // bounds by its last fixed component (`1.2 - 1.4` admits every `1.4.x`, so it is `<1.5.0-0`).
        // Getting this wrong excludes or includes exactly the published version a package pins.
        match (high.major, high.minor, high.patch) {
            (Some(_), Some(_), Some(_)) => {
                tokens.push(format!("<={}", high.floor().to_normalized()));
            }
            _ => {
                if let Some(ceiling) = high.ceiling() {
                    tokens.push(format!("<{}", ceiling.to_normalized()));
                }
            }
        }
        return Some(tokens);
    }
    // Space-separated conjunctions.
    Some(text.split_whitespace().map(str::to_owned).collect())
}

/// Parses one comparator token into its comparators.
///
/// Each operator expands into a pair of bounds, which is what makes `validRange`'s normalized form
/// carry `<x.y.z-0` upper bounds.
fn parse_comparator(token: &str) -> Option<Vec<Comparator>> {
    let (operator, rest) = if let Some(rest) = token.strip_prefix(">=") {
        ("manual", rest)
    } else if let Some(rest) = token.strip_prefix("<=") {
        ("manual", rest)
    } else if let Some(rest) = token.strip_prefix('>') {
        ("manual", rest)
    } else if let Some(rest) = token.strip_prefix('<') {
        ("manual", rest)
    } else if let Some(rest) = token.strip_prefix('=') {
        ("manual", rest)
    } else if let Some(rest) = token.strip_prefix('^') {
        ("caret", rest)
    } else if let Some(rest) = token.strip_prefix('~') {
        ("tilde", rest)
    } else {
        ("plain", token)
    };

    let prefix = match token.chars().take(2).collect::<String>().as_str() {
        ">=" => Some(Operator::GreaterOrEqual),
        "<=" => Some(Operator::LessOrEqual),
        _ => match token.chars().next() {
            Some('>') => Some(Operator::Greater),
            Some('<') => Some(Operator::Less),
            Some('=') => Some(Operator::Equal),
            _ => None,
        },
    };

    let partial = Partial::parse(rest)?;
    let mut comparators = Vec::new();
    match operator {
        "manual" => {
            comparators.push(Comparator {
                operator: prefix.unwrap_or(Operator::Equal),
                version: partial.floor(),
            });
        }
        "caret" => {
            // A caret holds the leftmost *nonzero* component fixed.
            let floor = partial.floor();
            let ceiling = match (partial.major, partial.minor, partial.patch) {
                (None, _, _) => None,
                (Some(0), None, _) => Some(Version {
                    major: 1,
                    minor: 0,
                    patch: 0,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
                (Some(0), Some(0), None) => Some(Version {
                    major: 0,
                    minor: 1,
                    patch: 0,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
                (Some(0), Some(0), Some(_)) => Some(Version {
                    major: 0,
                    minor: 0,
                    patch: floor.patch + 1,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
                (Some(0), Some(minor), None) => Some(Version {
                    major: 0,
                    minor: minor + 1,
                    patch: 0,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
                (Some(0), Some(minor), Some(_)) => Some(Version {
                    major: 0,
                    minor: minor + 1,
                    patch: 0,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
                (Some(major), _, _) => Some(Version {
                    major: major + 1,
                    minor: 0,
                    patch: 0,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
            };
            comparators.push(Comparator {
                operator: Operator::GreaterOrEqual,
                version: floor,
            });
            if let Some(ceiling) = ceiling {
                comparators.push(Comparator {
                    operator: Operator::Less,
                    version: ceiling,
                });
            }
        }
        "tilde" => {
            // A tilde holds the minor fixed when one is given, the major otherwise.
            let floor = partial.floor();
            let ceiling = match (partial.major, partial.minor) {
                (None, _) => None,
                (Some(major), None) => Some(Version {
                    major: major + 1,
                    minor: 0,
                    patch: 0,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
                (Some(major), Some(minor)) => Some(Version {
                    major,
                    minor: minor + 1,
                    patch: 0,
                    prerelease: vec!["0".to_owned()],
                    build: Vec::new(),
                }),
            };
            comparators.push(Comparator {
                operator: Operator::GreaterOrEqual,
                version: floor,
            });
            if let Some(ceiling) = ceiling {
                comparators.push(Comparator {
                    operator: Operator::Less,
                    version: ceiling,
                });
            }
        }
        _ => {
            // A bare version or wildcard: a wildcard becomes a bounded range, an exact version equals.
            match (partial.major, partial.minor, partial.patch) {
                (None, _, _) => {}
                (Some(_), m, p) if m.is_none() || p.is_none() => {
                    comparators.push(Comparator {
                        operator: Operator::GreaterOrEqual,
                        version: partial.floor(),
                    });
                    if let Some(ceiling) = partial.ceiling() {
                        comparators.push(Comparator {
                            operator: Operator::Less,
                            version: ceiling,
                        });
                    }
                }
                _ => comparators.push(Comparator {
                    operator: Operator::Equal,
                    version: partial.floor(),
                }),
            }
        }
    }
    Some(comparators)
}

/// The text `validRange` writes for one comparator.
fn describe_comparator(comparator: &Comparator) -> String {
    let operator = match comparator.operator {
        Operator::GreaterOrEqual => ">=",
        Operator::Greater => ">",
        Operator::LessOrEqual => "<=",
        Operator::Less => "<",
        Operator::Equal => "",
    };
    format!("{operator}{}", comparator.version.to_normalized())
}

/// `valid`: the normalized version, or `None`.
#[must_use]
pub fn valid(text: &str) -> Option<String> {
    Version::parse(text).map(|version| version.to_normalized())
}

/// `validRange`: the normalized range, or `None`.
#[must_use]
pub fn valid_range(text: &str) -> Option<String> {
    Range::parse(text).map(|range| range.normalized().to_owned())
}

/// `satisfies`: whether a version string is in a range string.
///
/// An invalid version satisfies nothing, which is npm's answer rather than an error.
#[must_use]
pub fn satisfies(version: &str, range: &str) -> bool {
    match (Version::parse(version), Range::parse(range)) {
        (Some(version), Some(range)) => range.satisfies(&version),
        _ => false,
    }
}

/// `maxSatisfying`: the newest version in the range, from a list.
#[must_use]
pub fn max_satisfying<'a>(versions: &'a [String], range: &str) -> Option<&'a String> {
    let range = Range::parse(range)?;
    // The parsed best is held by value beside the text it came from, so nothing is leaked and the
    // returned reference borrows from `versions` rather than from a temporary.
    let mut best: Option<(Version, &'a String)> = None;
    for text in versions {
        let Some(version) = Version::parse(text) else {
            continue;
        };
        if !range.satisfies(&version) {
            continue;
        }
        let replaces = match &best {
            Some((current, _)) => version.compare_precedence(current) == Ordering::Greater,
            None => true,
        };
        if replaces {
            best = Some((version, text));
        }
    }
    best.map(|(_, text)| text)
}

/// `gt` on version strings, answering `false` for an invalid pair.
#[must_use]
pub fn gt_strings(left: &str, right: &str) -> bool {
    match (Version::parse(left), Version::parse(right)) {
        (Some(left), Some(right)) => gt(&left, &right),
        _ => false,
    }
}
