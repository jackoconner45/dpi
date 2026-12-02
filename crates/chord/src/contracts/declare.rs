// Declarations: `remote(...)` and `local(...)`, the checks every declared version passes, and the reading of
// untyped declaration input (design §5, §27).
//
// A declaration is a programming error when it is wrong: a name outside the allowed characters, a member
// declared twice, a method where a state member belongs, a `keyed` member in a `remote` contract, a
// reserved name. The original throws an `Error` whose message names the path (`notes.methods.add`), and
// so does this: [`DeclarationError`].
//
// What a declaration produces is [`Contract`]: every version of its history with its fingerprint, the kind
// of every name, and, for a `remote` contract, the host address, the admission and the flags.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::contract::{
    AdmissionData, Contract, ContractData, HostAddress, KeyedSnapshot, MemberKind, MembersData,
    MethodData, QueriesData,
};
use crate::contracts::fingerprint::{ContractKind, fingerprint_of, materialize};
use crate::contracts::host_kind::HostKind;
use crate::contracts::member_map::MemberMap;
use crate::contracts::message::{MessageData, is_message_data};
use crate::contracts::names::check_name;
use crate::contracts::params::ParamsData;
use crate::contracts::schema::{
    EventDeclaration, Grantable, KeyedMember, Method, QueriesMember, Schema,
};
use crate::contracts::snapshot::{Snapshot, snapshot_arguments, snapshot_schema};

/// A wrong declaration: a name, a member, a version. A programming error, not a `ChordError`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclarationError {
    /// The message, as the original's `Error` carries it.
    pub message: String,
}

impl DeclarationError {
    /// An error with `message`.
    pub fn new(message: impl Into<String>) -> DeclarationError {
        DeclarationError {
            message: message.into(),
        }
    }

    /// The message.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for DeclarationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DeclarationError {}

/// A member declaration inside a `local` contract's flat map: a schema is state, and the four wrappers are
/// the other kinds.
pub enum LocalMember {
    /// A state member.
    State(Schema),
    /// A method.
    Method(Method),
    /// A keyed state member.
    Keyed(KeyedMember),
    /// An event member.
    Event(EventDeclaration),
    /// A `queries` member.
    Queries(QueriesMember),
}

/// A `remote` contract's declaration: one shape for every caller.
///
/// A member marked [`Grantable`] exists only for a caller its admission granted it; `flags` are rights that
/// are no member.
pub struct RemoteDeclaration {
    /// The current version's number; every change bumps it.
    pub version: u32,
    /// The params, in identity order (`str()`, `int()`, `bool()` or `oneOf(...)`).
    pub params: Vec<(String, Schema)>,
    /// The address of the host serving an object for these params; never part of the fingerprint.
    pub host_address: HostAddress,
    /// The schema of the data the type's admission hands its factory, besides `granted`.
    pub admission: Option<Schema>,
    /// State members, each a schema or `grantable(schema)`.
    pub state: Vec<(String, StateDeclaration)>,
    /// Methods, each a `method(...)` or `grantable(method(...))`.
    pub methods: Vec<(String, MethodDeclaration)>,
    /// Event members, each a schema or `grantable(schema)`.
    pub events: Vec<(String, StateDeclaration)>,
    /// Flags that are no member, each with its label.
    pub flags: Vec<(String, MessageData)>,
}

/// A state or event member's declaration: plain, or grantable.
pub enum StateDeclaration {
    /// A member every admitted caller has.
    Plain(Schema),
    /// A member a caller has only if its admission granted it.
    Grantable(Schema),
}

impl StateDeclaration {
    /// The schema without its mark.
    pub fn schema(&self) -> &Schema {
        match self {
            StateDeclaration::Plain(schema) | StateDeclaration::Grantable(schema) => schema,
        }
    }

    /// Whether the member is grantable.
    pub fn is_grantable(&self) -> bool {
        matches!(self, StateDeclaration::Grantable(_))
    }
}

impl From<Schema> for StateDeclaration {
    fn from(schema: Schema) -> StateDeclaration {
        StateDeclaration::Plain(schema)
    }
}

impl From<Grantable<Schema>> for StateDeclaration {
    fn from(marked: Grantable<Schema>) -> StateDeclaration {
        StateDeclaration::Grantable(marked.member)
    }
}

/// A method's declaration: plain, or grantable.
pub enum MethodDeclaration {
    /// A method every admitted caller has.
    Plain(Method),
    /// A method a caller has only if its admission granted it.
    Grantable(Method),
}

impl MethodDeclaration {
    /// The method without its mark.
    pub fn method(&self) -> &Method {
        match self {
            MethodDeclaration::Plain(method) | MethodDeclaration::Grantable(method) => method,
        }
    }

    /// Whether the method is grantable.
    pub fn is_grantable(&self) -> bool {
        matches!(self, MethodDeclaration::Grantable(_))
    }
}

impl From<Method> for MethodDeclaration {
    fn from(method: Method) -> MethodDeclaration {
        MethodDeclaration::Plain(method)
    }
}

impl From<Grantable<Method>> for MethodDeclaration {
    fn from(marked: Grantable<Method>) -> MethodDeclaration {
        MethodDeclaration::Grantable(marked.member)
    }
}

/// A `local` contract's declaration: one flat map of members.
pub struct LocalDeclaration {
    /// The current version's number.
    pub version: u32,
    /// The params, in identity order.
    pub params: Vec<(String, Schema)>,
    /// Every member, in declaration order.
    pub members: Vec<(String, LocalMember)>,
}

/// Declares a `remote` contract.
///
/// The checks are the original's, in the same order: the name, the version, the members (each name one kind,
/// no reserved name, a name is a member or a flag, never both), the params, then the version materializes
/// with its fingerprint.
pub fn remote(name: &str, declaration: RemoteDeclaration) -> Result<Contract, DeclarationError> {
    check_name(name, "A contract name")?;
    let RemoteDeclaration {
        version,
        params,
        host_address,
        admission,
        state,
        methods,
        events,
        flags,
    } = declaration;
    let grantable = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let mut members = MembersData::empty();
    for (member, declared) in state {
        let path = format!("{name}.state.{member}");
        if declared.is_grantable() {
            grantable.borrow_mut().push(member.clone());
        }
        members
            .state
            .set(member, snapshot_schema(&declared.schema().value(), &path)?);
    }
    for (member, declared) in methods {
        let path = format!("{name}.methods.{member}");
        if declared.is_grantable() {
            grantable.borrow_mut().push(member.clone());
        }
        members
            .methods
            .set(member, read_method(declared.method(), &path)?);
    }
    for (member, declared) in events {
        let path = format!("{name}.events.{member}");
        if declared.is_grantable() {
            grantable.borrow_mut().push(member.clone());
        }
        members
            .events
            .set(member, event_snapshot(&declared.schema().value(), &path)?);
    }
    let mut flag_map: MemberMap<MessageData> = MemberMap::new();
    for (flag, label) in flags {
        if !is_message_data(&label.to_json()) {
            return Err(DeclarationError::new(format!(
                "{name}.flags.{flag}: expected its label as a message ({{ namespace, key, params }})"
            )));
        }
        flag_map.set(flag, label);
    }
    let admitted = match &admission {
        None => None,
        Some(schema) => Some(admission_data(
            &schema.value(),
            &format!("{name}.admission"),
        )?),
    };
    let flags_names: Vec<String> = flag_map.names().map(str::to_string).collect();
    let grantable = grantable.borrow().clone();
    declare(
        ContractKind::Remote,
        name,
        version,
        params,
        members,
        &grantable,
        &flags_names,
        Some(host_address),
        admitted,
        flag_map,
    )
}

/// Declares a `local` contract: one flat map of members, where a schema is state, `method(...)` a method,
/// `keyed(schema)` a keyed member and `event(schema)` an event member.
pub fn local(name: &str, declaration: LocalDeclaration) -> Result<Contract, DeclarationError> {
    check_name(name, "A contract name")?;
    let LocalDeclaration {
        version,
        params,
        members: declared,
    } = declaration;
    let mut members = MembersData::empty();
    for (member, value) in declared {
        let path = format!("{name}.members.{member}");
        match value {
            LocalMember::State(schema) => {
                members
                    .state
                    .set(member, snapshot_schema(&schema.value(), &path)?);
            }
            LocalMember::Method(method) => {
                members.methods.set(member, read_method(&method, &path)?);
            }
            LocalMember::Queries(queries) => {
                members.queries.set(member, read_queries(&queries, &path)?);
            }
            LocalMember::Keyed(keyed) => {
                members.keyed.set(
                    member,
                    keyed_snapshot(&keyed.schema.value(), keyed.key.as_ref(), &path)?,
                );
            }
            LocalMember::Event(event) => {
                members
                    .events
                    .set(member, event_snapshot(&event.schema.value(), &path)?);
            }
        }
    }
    declare(
        ContractKind::Local,
        name,
        version,
        params,
        members,
        &[],
        &[],
        None,
        None,
        MemberMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
fn declare(
    kind: ContractKind,
    name: &str,
    version: u32,
    params: Vec<(String, Schema)>,
    members: MembersData,
    grantable: &[String],
    flags: &[String],
    host_address: Option<HostAddress>,
    admission: Option<AdmissionData>,
    flag_map: MemberMap<MessageData>,
) -> Result<Contract, DeclarationError> {
    if version == 0 {
        return Err(DeclarationError::new(format!(
            "{name}.version: expected a positive integer"
        )));
    }
    let mut kinds: MemberMap<MemberKind> = MemberMap::new();
    check_members(&members, &mut kinds, |member, member_kind| {
        member_path(name, kind, member, member_kind)
    })?;
    for flag in flags {
        if RESERVED_MEMBERS.contains(&flag.as_str()) {
            return Err(DeclarationError::new(format!(
                "{name}.flags.{flag}: \"{flag}\" is reserved: a reference has it"
            )));
        }
        if kinds.has(flag) {
            return Err(DeclarationError::new(format!(
                "{name}.flags.{flag}: \"{flag}\" is a member: a name is a member or a flag"
            )));
        }
    }
    let params = ParamsData::read(params, &format!("{name}.params"))?;
    let versions = vec![materialize(
        kind,
        &params,
        version,
        members,
        grantable,
        flags,
        Vec::new(),
    )];
    Ok(Contract::new(ContractData {
        kind,
        name: name.to_string(),
        params,
        host_address,
        versions,
        kinds,
        admission,
        flags: flag_map,
    }))
}

/// Checks a version's members: a name keeps one kind across the kinds of members and the whole history.
pub fn check_members(
    members: &MembersData,
    kinds: &mut MemberMap<MemberKind>,
    path: impl Fn(&str, MemberKind) -> String,
) -> Result<(), DeclarationError> {
    // Each kind's names in one pass; a duplicate inside one version is one kind's, which `MemberMap::set`
    // would have replaced, so the duplicate check is across kinds and across a history.
    // Each kind's names in one pass; a name declared twice in one version is one kind's duplicate, which
    // `MemberMap::set` would have replaced, so the duplicate check is across kinds only.
    for kind in [
        MemberKind::Queries,
        MemberKind::State,
        MemberKind::Keyed,
        MemberKind::Event,
        MemberKind::Method,
    ] {
        for member in names_of(members, kind) {
            record_kind(kinds, member, kind, &path(member, kind))?;
        }
    }
    Ok(())
}

fn record_kind(
    kinds: &mut MemberMap<MemberKind>,
    member: &str,
    kind: MemberKind,
    path: &str,
) -> Result<(), DeclarationError> {
    if RESERVED_MEMBERS.contains(&member) {
        return Err(DeclarationError::new(format!(
            "{path}: \"{member}\" is reserved: a reference has it"
        )));
    }
    if let Some(known) = kinds.get(member) {
        if *known != kind {
            return Err(DeclarationError::new(format!(
                "{path}: \"{member}\" is {} {} member; its kind never changes",
                article(*known),
                known.as_str()
            )));
        }
    }
    kinds.set(member, kind);
    Ok(())
}

fn article(kind: MemberKind) -> &'static str {
    match kind {
        MemberKind::Event => "an",
        _ => "a",
    }
}

/// Names a reference has itself (`release`, `granted`, `state`, `retry`), and `then`, which would make an
/// awaited reference thenable.
const RESERVED_MEMBERS: [&str; 5] = ["then", "release", "granted", "state", "retry"];

/// The path of a member in errors: `notes.methods.add`, `game.events.paddle`, `info.members.clear`.
///
/// A `local` contract declares every member in one flat map, so its path says `members`; a `remote` one says
/// the section the member belongs to.
pub fn member_path(
    base: &str,
    contract: ContractKind,
    member: &str,
    member_kind: MemberKind,
) -> String {
    match contract {
        ContractKind::Local => format!("{base}.members.{member}"),
        ContractKind::Remote => {
            let section = match member_kind {
                MemberKind::State | MemberKind::Keyed | MemberKind::Queries => "state",
                MemberKind::Method => "methods",
                MemberKind::Event => "events",
            };
            format!("{base}.{section}.{member}")
        }
    }
}

/// The member names of one kind, in declaration order.
fn names_of(members: &MembersData, kind: MemberKind) -> Vec<&str> {
    match kind {
        MemberKind::State => members.state.names().collect(),
        MemberKind::Method => members.methods.names().collect(),
        MemberKind::Keyed => members.keyed.names().collect(),
        MemberKind::Event => members.events.names().collect(),
        MemberKind::Queries => members.queries.names().collect(),
    }
}

/// An admission schema as Chord-owned data, with its fingerprint: JSON only (no `bytes()` leaf), an object
/// whose fields are the admitted data (`granted` is Chord's).
pub fn admission_data(schema: &JsonValue, path: &str) -> Result<AdmissionData, DeclarationError> {
    let snapshot = snapshot_schema(schema, path)?;
    if snapshot.bytes {
        return Err(DeclarationError::new(format!(
            "{path}: an admission's value is JSON only (no bytes())"
        )));
    }
    let Some(normal) = crate::json::as_object(&snapshot.normal) else {
        return Err(DeclarationError::new(format!(
            "{path}: an admission's data is an obj(...)"
        )));
    };
    if !matches!(normal.get("type"), Some(JsonValue::String(text)) if text.as_ref() == "object") {
        return Err(DeclarationError::new(format!(
            "{path}: an admission's data is an obj(...)"
        )));
    }
    if let Some(JsonValue::Object(properties)) = normal.get("properties") {
        if properties.has("granted") {
            return Err(DeclarationError::new(format!(
                "{path}: \"granted\" is Chord's: the admitted data has no field of that name"
            )));
        }
    }
    Ok(AdmissionData {
        fingerprint: fingerprint_of(&snapshot.normal),
        schema: snapshot,
    })
}

/// An event member's snapshot: JSON only (no `bytes()` leaf; events travel as JSON parts).
pub fn event_snapshot(schema: &JsonValue, path: &str) -> Result<Snapshot, DeclarationError> {
    let snapshot = snapshot_schema(schema, path)?;
    if snapshot.bytes {
        return Err(DeclarationError::new(format!(
            "{path}: an event's values are JSON only (no bytes())"
        )));
    }
    Ok(snapshot)
}

/// A keyed member's snapshot: its schema's and, keyed by a host kind, the kind.
pub fn keyed_snapshot(
    schema: &JsonValue,
    key: Option<&HostKind>,
    path: &str,
) -> Result<KeyedSnapshot, DeclarationError> {
    let snapshot = snapshot_schema(schema, path)?;
    Ok(KeyedSnapshot {
        schema: snapshot,
        key: key.cloned(),
    })
}

/// A named query's argument schema: closed, and JSON only (no `bytes()` leaf).
pub fn query_arguments(schema: &JsonValue, path: &str) -> Result<Snapshot, DeclarationError> {
    let snapshot = snapshot_arguments(schema, path)?;
    if snapshot.bytes {
        return Err(DeclarationError::new(format!(
            "{path}: a query's arguments are JSON only (no bytes())"
        )));
    }
    Ok(snapshot)
}

/// A `queries` member as Chord-owned snapshots: its items' schema, and each named query's arguments, closed.
fn read_queries(member: &QueriesMember, path: &str) -> Result<QueriesData, DeclarationError> {
    let mut args = MemberMap::new();
    for (query, schema) in member.args.iter() {
        args.set(
            query.clone(),
            query_arguments(&schema.value(), &format!("{path}.args.{query}"))?,
        );
    }
    Ok(QueriesData {
        item: snapshot_schema(&member.item.value(), &format!("{path}.item"))?,
        args,
    })
}

/// One method declaration as Chord-owned snapshots; its arguments must be closed.
pub fn read_method(method: &Method, path: &str) -> Result<MethodData, DeclarationError> {
    Ok(MethodData {
        args: snapshot_arguments(&method.args.value(), &format!("{path}.args"))?,
        result: snapshot_schema(&method.result.value(), &format!("{path}.result"))?,
    })
}
