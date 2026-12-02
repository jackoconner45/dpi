// Contract handles: the value an app declares, its type-level shape, and the Chord-owned data behind it.
//
// The original's `Contract` is a branded object whose data sits in a module-level `WeakMap` keyed by the
// handle, so a spread or hand-built copy is refused (`contractData` throws "not a declared contract"). A
// Rust handle owns its data through an `Rc`, so a copy is the same contract and there is nothing to
// refuse: the brand exists in the original only because a JavaScript object can be cloned field by field.
// That is the one structural difference in this file, and it removes `contractData`'s failure path.
//
// A contract carries:
//
// * its kind (`local` or `remote`), its name and its params;
// * every version of its history, oldest first, each with its fingerprint;
// * the kind of every member name ever declared, so a name keeps one kind for the whole history.
// * for a `remote` contract: the host address function, the admission's data and the flags.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::fingerprint::ContractKind;
use crate::contracts::host_kind::{Address, HostKind};
use crate::contracts::member_map::MemberMap;
use crate::contracts::message::MessageData;
use crate::contracts::params::ParamsData;
use crate::contracts::snapshot::Snapshot;
use crate::data::js::compare_strings;

/// A declared contract.
///
/// Cloning is cheap and means the same contract: the data is shared.
#[derive(Clone)]
pub struct Contract {
    data: Rc<ContractData>,
}

impl Contract {
    /// A contract from its data.
    pub fn new(data: ContractData) -> Contract {
        Contract {
            data: Rc::new(data),
        }
    }

    /// The contract's kind.
    pub fn kind(&self) -> ContractKind {
        self.data.kind
    }

    /// The contract's name.
    pub fn name(&self) -> &str {
        &self.data.name
    }

    /// The current version's number.
    pub fn version(&self) -> u32 {
        self.current().version
    }

    /// The current version's fingerprint.
    pub fn fingerprint(&self) -> &str {
        &self.current().fingerprint
    }

    /// The current version.
    pub fn current(&self) -> &VersionData {
        self.data
            .versions
            .last()
            .expect("a contract has at least one version")
    }

    /// The current version's members.
    pub fn members(&self) -> &MembersData {
        &self.current().members
    }

    /// The params.
    pub fn params(&self) -> &ParamsData {
        &self.data.params
    }

    /// Chord-owned data behind the handle.
    pub fn data(&self) -> &ContractData {
        &self.data
    }

    /// The shared handle to the data: what a host keeps when it serves the contract.
    pub fn shared(&self) -> Rc<ContractData> {
        Rc::clone(&self.data)
    }

    /// The version `version` of the history, if the history has it.
    pub fn version_at(&self, version: u32) -> Option<&VersionData> {
        self.data
            .versions
            .iter()
            .find(|data| data.version == version)
    }

    /// The names of the state members, methods and event members of the current version, in declaration
    /// order, grantable ones included: for code that fills an implementation from another object's
    /// members.
    ///
    /// A `local` contract's keyed and `queries` members are not among them.
    pub fn member_names(&self) -> MemberNames {
        let members = self.members();
        MemberNames {
            state: members.state.names().map(str::to_string).collect(),
            methods: members.methods.names().map(str::to_string).collect(),
            events: members.events.names().map(str::to_string).collect(),
        }
    }

    /// The members of `version` a binding granted `granted` has: its plain members and the granted ones.
    ///
    /// Shared per version and set of granted names while anything has them. The original keeps two weak
    /// caches (by the granted set, and by its names through a `WeakRef` map with a `FinalizationRegistry`);
    /// here the member sets are values in a cache keyed by names, and the plain-member case (no grantable
    /// members) is the version's own members, so the common path allocates nothing.
    pub fn granted_members(&self, version: &VersionData, granted: &[String]) -> MembersData {
        if version.grantable.is_empty() {
            return version.members.clone();
        }
        let mut kept: Vec<String> = version
            .grantable
            .iter()
            .filter(|member| granted.iter().any(|granted| granted == *member))
            .cloned()
            .collect();
        kept.sort_by(|left, right| compare_strings(left, right));
        let mut members = version.members.clone();
        members.state.retain(|member| {
            !is_grantable(version, member) || kept.iter().any(|kept| kept == member)
        });
        members.methods.retain(|member| {
            !is_grantable(version, member) || kept.iter().any(|kept| kept == member)
        });
        members.events.retain(|member| {
            !is_grantable(version, member) || kept.iter().any(|kept| kept == member)
        });
        members
    }

    /// The names of `granted` as the wire carries them: indexes into `version.grants`, names it lacks left
    /// out.
    pub fn grant_indexes(&self, version: &VersionData, granted: &[String]) -> Vec<usize> {
        if granted.is_empty() {
            return Vec::new();
        }
        version
            .grants
            .iter()
            .enumerate()
            .filter(|(_, name)| granted.iter().any(|granted| granted == *name))
            .map(|(index, _)| index)
            .collect()
    }

    /// Members' names in the order links index them: each kind sorted.
    ///
    /// Made once per `MembersData` (a version's, or a version's granted to one set of names) and kept by
    /// that member set itself, so it goes with its contract: the original's `memberOrder` cache, as the
    /// "field on the owner" shape.
    pub fn member_order(&self, members: &MembersData) -> MemberNames {
        members.order().clone()
    }
}

fn is_grantable(version: &VersionData, member: &str) -> bool {
    version.grantable.iter().any(|name| name == member)
}

impl std::fmt::Debug for Contract {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Contract")
            .field("kind", &self.data.kind)
            .field("name", &self.data.name)
            .field("version", &self.version())
            .field("fingerprint", &self.fingerprint())
            .finish()
    }
}

/// The Chord-owned data behind a contract handle.
pub struct ContractData {
    /// `local` or `remote`.
    pub kind: ContractKind,
    /// The contract's name.
    pub name: String,
    /// Its params: the fields that select an instance, in identity order.
    pub params: ParamsData,
    /// A remote contract's host address: the address of the host serving an object for these params,
    /// checked params in. `None` for a `local` contract.
    pub host_address: Option<HostAddress>,
    /// Every version of the history, oldest first; the last is current.
    pub versions: Vec<VersionData>,
    /// The kind of every member name ever declared in the history, in first-declaration order.
    pub kinds: MemberMap<MemberKind>,
    /// A remote contract's admission, as its current version declares it.
    pub admission: Option<AdmissionData>,
    /// A remote contract's flags: rights that are no member, each with its label.
    pub flags: MemberMap<MessageData>,
}

impl ContractData {
    /// The contract's kind in the shape vocabulary.
    pub fn shape_kind(&self) -> ContractKind {
        self.kind
    }

    /// The current version.
    pub fn current(&self) -> &VersionData {
        self.versions
            .last()
            .expect("a contract has at least one version")
    }
}

impl std::fmt::Debug for ContractData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ContractData")
            .field("kind", &self.kind)
            .field("name", &self.name)
            .field("versions", &self.versions.len())
            .finish_non_exhaustive()
    }
}

/// A `hostAddress` as Chord calls it: with checked params. What plugin code returns is checked where it is
/// routed.
pub type HostAddress = Rc<dyn Fn(&JsonValue) -> Address>;

/// A contract's admission: the schema of the data its factory is handed, and that schema's fingerprint.
///
/// Never part of the contract's fingerprint; a reload's staging compares it, and the value is never checked
/// against it at runtime.
#[derive(Clone, Debug)]
pub struct AdmissionData {
    /// The schema of the admitted data, an object without a `granted` field.
    pub schema: Snapshot,
    /// The schema's fingerprint, which staging compares.
    pub fingerprint: String,
}

/// The kind of a member, which a name keeps for a contract's whole history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    /// A state member.
    State,
    /// A method.
    Method,
    /// A keyed state member, in a `local` contract.
    Keyed,
    /// An event member.
    Event,
    /// A `queries` member, in a `local` contract.
    Queries,
}

impl MemberKind {
    /// The kind as an error names it.
    pub fn as_str(self) -> &'static str {
        match self {
            MemberKind::State => "state",
            MemberKind::Method => "method",
            MemberKind::Keyed => "keyed",
            MemberKind::Event => "event",
            MemberKind::Queries => "queries",
        }
    }
}

/// The kind a name has, for the one-kind rule across a history. The name `member_kind_tag` in
/// `fingerprint.rs` used it before the member map existed; this alias keeps the fingerprint module's
/// public surface stable.
pub type MemberKindTag = MemberKind;

/// A version of a contract's history.
#[derive(Clone)]
pub struct VersionData {
    /// The version's number.
    pub version: u32,
    /// The fingerprint of its normal form.
    pub fingerprint: String,
    /// Its members.
    pub members: MembersData,
    /// Its grantable members, in declaration order.
    pub grantable: Vec<String>,
    /// The names an admission may grant at this version, sorted: its grantable members and the flags.
    pub grants: Vec<String>,
    /// The normal form the fingerprint hashes: the schema-aware, data-only shape.
    pub normal: JsonValue,
    /// The changes that produced this version; empty for a base.
    pub changes: Vec<crate::contracts::history::Change>,
}

impl std::fmt::Debug for VersionData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VersionData")
            .field("version", &self.version)
            .field("fingerprint", &self.fingerprint)
            .field("grantable", &self.grantable)
            .field("grants", &self.grants)
            .finish_non_exhaustive()
    }
}

/// A contract version's members.
#[derive(Default)]
pub struct MembersData {
    /// State members' schemas.
    pub state: MemberMap<Snapshot>,
    /// Methods.
    pub methods: MemberMap<MethodData>,
    /// Keyed state members: only a `local` contract has any.
    pub keyed: MemberMap<KeyedSnapshot>,
    /// Event members' value schemas: JSON only.
    pub events: MemberMap<Snapshot>,
    /// `queries` members: only a `local` contract has any.
    pub queries: MemberMap<QueriesData>,
    /// The wire order of the names, made once by `member_order`.
    order: std::cell::OnceCell<MemberNames>,
}

impl MembersData {
    /// Members with nothing declared.
    pub fn empty() -> MembersData {
        MembersData::default()
    }

    /// The names in the order links index them, each kind sorted, made once.
    pub fn order(&self) -> &MemberNames {
        self.order.get_or_init(|| MemberNames {
            state: self.state.sorted_names(),
            methods: self.methods.sorted_names(),
            events: self.events.sorted_names(),
        })
    }

    /// Whether no member of any kind is declared.
    pub fn is_empty(&self) -> bool {
        self.state.is_empty()
            && self.methods.is_empty()
            && self.keyed.is_empty()
            && self.events.is_empty()
            && self.queries.is_empty()
    }
}

/// A copy shares the members and does not carry the computed wire order: a copy is a different set (a
/// version's granted members), and its order is computed for it.
impl Clone for MembersData {
    fn clone(&self) -> MembersData {
        MembersData {
            state: self.state.clone(),
            methods: self.methods.clone(),
            keyed: self.keyed.clone(),
            events: self.events.clone(),
            queries: self.queries.clone(),
            order: std::cell::OnceCell::new(),
        }
    }
}

impl std::fmt::Debug for MembersData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MembersData")
            .field("state", &self.state)
            .field("methods", &self.methods)
            .field("keyed", &self.keyed)
            .field("events", &self.events)
            .field("queries", &self.queries)
            .finish()
    }
}

/// A keyed member's schema snapshot and, for a host-keyed one, the host kind its keys are addresses of.
#[derive(Clone, Debug)]
pub struct KeyedSnapshot {
    /// The documents' schema.
    pub schema: Snapshot,
    /// The host kind its keys are addresses of; `None` for string keys.
    pub key: Option<HostKind>,
}

/// A method's argument and result snapshots.
#[derive(Clone, Debug)]
pub struct MethodData {
    /// The arguments' schema: closed.
    pub args: Snapshot,
    /// The result's schema.
    pub result: Snapshot,
}

impl MethodData {
    /// Whether the method takes no arguments: its argument schema is `null`, so its functions omit the
    /// argument.
    pub fn takes_no_args(&self) -> bool {
        let Some(node) = crate::json::as_object(&self.args.normal) else {
            return false;
        };
        node.len() == 1
            && matches!(node.get("type"), Some(JsonValue::String(text)) if text.as_ref() == "null")
    }
}

/// A `queries` member's snapshots: its items' schema, and each named query's arguments.
#[derive(Clone, Debug)]
pub struct QueriesData {
    /// The rows' schema.
    pub item: Snapshot,
    /// Each named query's argument schema, in declaration order.
    pub args: MemberMap<Snapshot>,
}

/// The member names of a contract, by kind, in the order links index them (each kind sorted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberNames {
    /// State members, sorted.
    pub state: Vec<String>,
    /// Methods, sorted.
    pub methods: Vec<String>,
    /// Event members, sorted.
    pub events: Vec<String>,
}

/// Granted nothing: the empty set a contract without grantable members, a denied or an unbound reference
/// has.
pub fn no_grants() -> Vec<String> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::fingerprint::{fingerprint_of, materialize};
    use crate::contracts::schema::{method, str};
    use crate::contracts::snapshot::snapshot_schema;

    fn snapshot() -> Snapshot {
        snapshot_schema(&str().value(), "n").unwrap()
    }

    fn version(grantable: Vec<String>) -> VersionData {
        let mut members = MembersData::empty();
        members.state.set("s", snapshot());
        members.methods.set(
            "m",
            MethodData {
                args: snapshot(),
                result: snapshot(),
            },
        );
        materialize(
            ContractKind::Remote,
            &ParamsData::empty(),
            1,
            members,
            &grantable,
            &[],
            Vec::new(),
        )
    }

    fn contract(version: VersionData) -> Contract {
        let kinds = MemberMap::new();
        Contract::new(ContractData {
            kind: ContractKind::Remote,
            name: "n".into(),
            params: ParamsData::empty(),
            host_address: None,
            versions: vec![version],
            kinds,
            admission: None,
            flags: MemberMap::new(),
        })
    }

    #[test]
    fn a_contract_without_grants_has_every_member() {
        let contract = contract(version(Vec::new()));
        let members = contract.granted_members(contract.current(), &[]);
        assert_eq!(members.state.names().collect::<Vec<_>>(), vec!["s"]);
        assert_eq!(members.methods.names().collect::<Vec<_>>(), vec!["m"]);
    }

    #[test]
    fn a_grantable_member_exists_only_when_granted() {
        let contract = contract(version(vec!["m".to_string(), "s".to_string()]));
        let none = contract.granted_members(contract.current(), &[]);
        assert!(none.state.is_empty());
        assert!(none.methods.is_empty());
        let one = contract.granted_members(contract.current(), &["m".to_string()]);
        assert!(one.state.is_empty());
        assert_eq!(one.methods.names().collect::<Vec<_>>(), vec!["m"]);
        let both = contract.granted_members(contract.current(), &["s".into(), "m".into()]);
        assert_eq!(both.state.names().collect::<Vec<_>>(), vec!["s"]);
    }

    #[test]
    fn grant_indexes_are_positions_in_the_sorted_grants() {
        let contract = contract(version(vec!["s".to_string(), "m".to_string()]));
        let current = contract.current();
        // `grants` is sorted: ["m", "s"].
        assert_eq!(contract.grant_indexes(current, &["s".to_string()]), vec![1]);
        assert_eq!(
            contract.grant_indexes(current, &["s".to_string(), "m".to_string()]),
            vec![0, 1]
        );
        assert!(contract.grant_indexes(current, &[]).is_empty());
    }

    #[test]
    fn the_wire_order_of_members_is_sorted_per_kind() {
        let mut members = MembersData::empty();
        members.state.set("b", snapshot());
        members.state.set("a", snapshot());
        let contract = contract(version(Vec::new()));
        let order = contract.member_order(&members);
        assert_eq!(order.state, vec!["a", "b"]);
        assert!(order.methods.is_empty());
    }

    #[test]
    fn the_current_version_is_the_last_and_the_fingerprint_is_its_own() {
        let version = version(Vec::new());
        let fingerprint = version.fingerprint.clone();
        let contract = contract(version);
        assert_eq!(contract.version(), 1);
        assert_eq!(contract.fingerprint(), fingerprint);
        assert_eq!(fingerprint, fingerprint_of(&contract.current().normal));
        let _ = method();
    }
}
