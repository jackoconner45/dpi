// Accepted versions: the older versions a provider still serves, with the direct mappings their edits
// require (design §27, R6, Q10).
//
// An `accepts` table maps an older version to the mappings that version's edits require: a changed state
// member maps the current value back, a removed one maps the whole current state back or refuses, a changed
// method maps its arguments forwards and its result back, a removed one is served by the provider's own
// function or refused. **Validation never calls a mapping**: [`check_accepts`] compares the table's keys
// with what the history says each version needs.
//
// The mappings are closures here, as they are functions in the original. A Rust closure's type is not
// nameable in a struct's field, so a mapping is a `Box<dyn Fn(..) -> ..>` behind a [`Mapping`]; what the
// table is checked for is its *shape*, which is the part the original's runtime check also performs.

use std::collections::BTreeMap;

use dpi_schema::Value as JsonValue;

use crate::contracts::contract::Contract;
use crate::contracts::declare::DeclarationError;
use crate::contracts::history::{Change, ChangeSide};

/// An accepted older version and its fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedVersion {
    /// The version's number.
    pub version: u32,
    /// The fingerprint its own history computes.
    pub fingerprint: String,
}

/// One member mapping: a function from the current shape to the old one, or a refusal.
///
/// A refusal is static per provider and version (design §15 §8): a version with any refused member is
/// refused to every consumer, whatever its caller was granted.
pub enum Mapping {
    /// The mapping function, its argument and result of `Value` (JSON plus byte leaves).
    Map(Box<dyn Fn(&JsonValue) -> JsonValue>),
    /// The version's binding is refused.
    Refuse,
}

impl Mapping {
    /// A mapping from the current shape back to the old one.
    pub fn map(function: impl Fn(&JsonValue) -> JsonValue + 'static) -> Mapping {
        Mapping::Map(Box::new(function))
    }
}

impl std::fmt::Debug for Mapping {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Mapping::Map(_) => formatter.write_str("Mapping::Map(..)"),
            Mapping::Refuse => formatter.write_str("Mapping::Refuse"),
        }
    }
}

/// One side's mapping function: a value in, a value out.
pub type Mapper = Box<dyn Fn(&JsonValue) -> JsonValue>;

/// A method's mapping for one accepted version: a replacement function, the sides to map, or a refusal.
#[derive(Default)]
pub struct MethodMapping {
    /// The provider's own function for a removed or changed method; `None` maps the sides instead.
    pub call: Option<Mapper>,
    /// Maps an old call's arguments forward.
    pub args: Option<Mapper>,
    /// Maps a current result back.
    pub result: Option<Mapper>,
    /// The version's binding is refused for this method.
    pub refuse: bool,
}

impl std::fmt::Debug for MethodMapping {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MethodMapping")
            .field("call", &self.call.is_some())
            .field("args", &self.args.is_some())
            .field("result", &self.result.is_some())
            .field("refuse", &self.refuse)
            .finish()
    }
}

/// The mappings one accepted version's edits require.
#[derive(Debug, Default)]
pub struct VersionMappings {
    /// State member mappings.
    pub state: BTreeMap<String, Mapping>,
    /// Method mappings.
    pub methods: BTreeMap<String, MethodMapping>,
    /// Keyed member mappings, in a `local` contract.
    pub keyed: BTreeMap<String, Mapping>,
    /// Event member mappings: a changed event maps each current value back.
    pub events: BTreeMap<String, Mapping>,
}

/// An `accepts` table: older versions and their mappings, in version order.
#[derive(Debug, Default)]
pub struct AcceptsTable {
    /// The mappings, by version.
    pub versions: BTreeMap<u32, VersionMappings>,
}

impl AcceptsTable {
    /// An empty table.
    pub fn new() -> AcceptsTable {
        AcceptsTable::default()
    }

    /// Adds a version's mappings.
    pub fn with(mut self, version: u32, mappings: VersionMappings) -> AcceptsTable {
        self.versions.insert(version, mappings);
        self
    }
}

/// Validates an accepts table without calling any mapping: known older versions only, exactly the required
/// mappings with the right shapes.
///
/// The error names the path (`notes accepts[1].methods.add`).
pub fn check_accepts(
    contract: &Contract,
    accepts: &AcceptsTable,
) -> Result<Vec<AcceptedVersion>, DeclarationError> {
    let data = contract.data();
    let mut accepted = Vec::with_capacity(accepts.versions.len());
    for (version, mappings) in accepts.versions.iter() {
        let path = format!("{} accepts[{version}]", data.name);
        let Some(index) = data
            .versions
            .iter()
            .position(|data| data.version == *version)
        else {
            return Err(DeclarationError::new(format!(
                "{path}: not an older version"
            )));
        };
        if index == data.versions.len() - 1 {
            return Err(DeclarationError::new(format!(
                "{path}: not an older version"
            )));
        }
        check_mappings(mappings, &needs(contract, index), &path)?;
        accepted.push(AcceptedVersion {
            version: *version,
            fingerprint: data.versions[index].fingerprint.clone(),
        });
    }
    Ok(accepted)
}

/// What an accepted version needs, by edit and never by schema comparison.
struct Needs {
    state: BTreeMap<String, StateNeed>,
    methods: BTreeMap<String, MethodNeed>,
    keyed: BTreeMap<String, KeyedNeed>,
    events: BTreeMap<String, ()>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StateNeed {
    Changed,
    Removed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyedNeed {
    Changed,
    Removed,
    /// Its key kind changed: only a refusal, because a value mapping cannot map keys.
    Rekeyed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MethodNeed {
    Removed,
    Changed { args: bool, result: bool },
}

/// What `index`'s version owes a consumer, gathering every change made after it.
fn needs(contract: &Contract, index: usize) -> Needs {
    let versions = &contract.data().versions;
    let old = &versions[index].members;
    let now = &versions.last().expect("a contract has a version").members;
    let mut changes: Vec<Change> = Vec::new();
    for version in &versions[index + 1..] {
        changes.extend(version.changes.iter().cloned());
    }
    let changed = |member: &str, side: ChangeSide| {
        changes
            .iter()
            .any(|change| change.member == member && change.side == side)
    };
    let mut state = BTreeMap::new();
    let mut methods = BTreeMap::new();
    let mut keyed = BTreeMap::new();
    let mut events = BTreeMap::new();
    // A removed event needs no mapping: an older consumer receives none of it.
    for member in old.events.names() {
        if now.events.has(member) && changed(member, ChangeSide::Event) {
            events.insert(member.to_string(), ());
        }
    }
    for (member, old_keyed) in old.keyed.iter() {
        match now.keyed.get(member) {
            None => {
                keyed.insert(member.to_string(), KeyedNeed::Removed);
            }
            Some(current) => {
                let old_kind = old_keyed.key.as_ref().map(|kind| kind.kind.clone());
                let new_kind = current.key.as_ref().map(|kind| kind.kind.clone());
                if old_kind != new_kind {
                    keyed.insert(member.to_string(), KeyedNeed::Rekeyed);
                } else if changed(member, ChangeSide::Keyed) {
                    keyed.insert(member.to_string(), KeyedNeed::Changed);
                }
            }
        }
    }
    for member in old.state.names() {
        if !now.state.has(member) {
            state.insert(member.to_string(), StateNeed::Removed);
        } else if changed(member, ChangeSide::State) {
            state.insert(member.to_string(), StateNeed::Changed);
        }
    }
    for member in old.methods.names() {
        let args = changed(member, ChangeSide::Args);
        let result = changed(member, ChangeSide::Result);
        if !now.methods.has(member) {
            methods.insert(member.to_string(), MethodNeed::Removed);
        } else if args || result {
            methods.insert(member.to_string(), MethodNeed::Changed { args, result });
        }
    }
    Needs {
        state,
        methods,
        keyed,
        events,
    }
}

fn check_mappings(
    mappings: &VersionMappings,
    needs: &Needs,
    path: &str,
) -> Result<(), DeclarationError> {
    check_section(
        &mappings.state,
        &needs.state,
        &format!("{path}.state"),
        |mapping, need, path| match (mapping, need) {
            (Mapping::Map(_), _) => Ok(()),
            (Mapping::Refuse, StateNeed::Removed) => Ok(()),
            (Mapping::Refuse, StateNeed::Changed) => Err(DeclarationError::new(format!(
                "{path}: expected a function"
            ))),
        },
    )?;
    check_section(
        &mappings.events,
        &needs.events,
        &format!("{path}.events"),
        |_mapping, (), _path| Ok(()),
    )?;
    check_section(
        &mappings.methods,
        &needs.methods,
        &format!("{path}.methods"),
        |mapping, need, path| check_method_mapping(mapping, *need, path),
    )?;
    check_section(
        &mappings.keyed,
        &needs.keyed,
        &format!("{path}.keyed"),
        |mapping, need, path| match (mapping, need) {
            (Mapping::Map(_), KeyedNeed::Changed) => Ok(()),
            (Mapping::Refuse, _) => Ok(()),
            (Mapping::Map(_), KeyedNeed::Removed) => Err(DeclarationError::new(format!(
                "{path}: expected \"refuse\""
            ))),
            (Mapping::Map(_), KeyedNeed::Rekeyed) => Err(DeclarationError::new(format!(
                "{path}: expected \"refuse\" (its key kind changed: a value mapping cannot map keys)"
            ))),
        },
    )
}

/// Exactly the needed keys: no missing and no unnecessary mapping; absent only when nothing is needed.
fn check_section<N, F>(
    mappings: &BTreeMap<String, N>,
    needs: &BTreeMap<String, F>,
    path: &str,
    check: impl Fn(&N, &F, &str) -> Result<(), DeclarationError>,
) -> Result<(), DeclarationError> {
    for key in mappings.keys() {
        if !needs.contains_key(key) {
            return Err(DeclarationError::new(format!(
                "{path}.{key}: unnecessary mapping"
            )));
        }
    }
    for (key, need) in needs {
        let Some(mapping) = mappings.get(key) else {
            return Err(DeclarationError::new(format!(
                "{path}.{key}: missing mapping"
            )));
        };
        check(mapping, need, &format!("{path}.{key}"))?;
    }
    Ok(())
}

/// A method mapping's shape: exactly the sides its edit changed, or a replacement, or a refusal.
fn check_method_mapping(
    mapping: &MethodMapping,
    need: MethodNeed,
    path: &str,
) -> Result<(), DeclarationError> {
    if mapping.refuse {
        return Ok(());
    }
    if mapping.call.is_some() {
        if need != MethodNeed::Removed || mapping.args.is_some() || mapping.result.is_some() {
            return Err(DeclarationError::new(format!(
                "{path}: expected {{ call }} or \"refuse\""
            )));
        }
        return Ok(());
    }
    let (args, result) = match need {
        MethodNeed::Removed => {
            return Err(DeclarationError::new(format!(
                "{path}: expected {{ call }} or \"refuse\""
            )));
        }
        MethodNeed::Changed { args, result } => (args, result),
    };
    check_side(mapping.args.is_some(), args, &format!("{path}.args"))?;
    check_side(mapping.result.is_some(), result, &format!("{path}.result"))
}

fn check_side(present: bool, needed: bool, path: &str) -> Result<(), DeclarationError> {
    if !needed && present {
        return Err(DeclarationError::new(format!(
            "{path}: unnecessary mapping"
        )));
    }
    if needed && !present {
        return Err(DeclarationError::new(format!("{path}: missing mapping")));
    }
    Ok(())
}

/// A method's `args` mapping used as a [`Mapping`], for a caller that reads one table.
pub fn method_mapping_of(function: Box<dyn Fn(&JsonValue) -> JsonValue>) -> Mapping {
    Mapping::Map(function)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::declare::{LocalDeclaration, LocalMember};
    use crate::contracts::evolve::{StateAdded, evolve};
    use crate::contracts::history::Change;
    use crate::contracts::schema::{int, method, str};

    fn local_v1() -> Contract {
        crate::contracts::declare::local(
            "n",
            LocalDeclaration {
                version: 1,
                params: Vec::new(),
                members: vec![
                    ("s".to_string(), LocalMember::State(str())),
                    ("m".to_string(), LocalMember::Method(method())),
                ],
            },
        )
        .unwrap()
    }

    fn v2() -> Contract {
        evolve(&local_v1(), |editor| {
            editor.state("s", &int())?;
            editor.remove_method("m")
        })
        .unwrap()
    }

    #[test]
    fn a_table_with_exactly_the_needed_mappings_is_accepted() {
        let contract = v2();
        let mut mappings = VersionMappings::default();
        mappings
            .state
            .insert("s".to_string(), Mapping::map(|_| JsonValue::number(1.0)));
        let method = MethodMapping {
            call: Some(Box::new(|_| JsonValue::Null)),
            ..MethodMapping::default()
        };
        mappings.methods.insert("m".to_string(), method);
        let accepts = AcceptsTable::new().with(1, mappings);
        let accepted = check_accepts(&contract, &accepts).unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].version, 1);
        assert_eq!(
            accepted[0].fingerprint,
            contract.data().versions[0].fingerprint
        );
    }

    #[test]
    fn a_missing_and_an_unnecessary_mapping_are_refused() {
        let contract = v2();
        let empty = AcceptsTable::new().with(1, VersionMappings::default());
        let error = check_accepts(&contract, &empty).unwrap_err();
        assert!(
            error.message().contains("missing mapping"),
            "{}",
            error.message()
        );
        let mut extra = VersionMappings::default();
        extra
            .state
            .insert("other".to_string(), Mapping::map(|_| JsonValue::Null));
        let error = check_accepts(&contract, &AcceptsTable::new().with(1, extra)).unwrap_err();
        assert!(
            error.message().contains("unnecessary mapping"),
            "{}",
            error.message()
        );
    }

    #[test]
    fn the_current_version_is_no_older_version() {
        let contract = v2();
        let error = check_accepts(
            &contract,
            &AcceptsTable::new().with(2, VersionMappings::default()),
        )
        .unwrap_err();
        assert_eq!(error.message(), "n accepts[2]: not an older version");
    }

    #[test]
    fn an_added_member_needs_no_mapping() {
        let contract = evolve(&local_v1(), |editor| {
            editor.add_state("t", StateAdded::plain(int()))
        })
        .unwrap();
        let accepts = AcceptsTable::new().with(1, VersionMappings::default());
        assert!(check_accepts(&contract, &accepts).is_ok());
        let _ = Change::new("t", ChangeSide::State);
    }
}
