// Evolution: `evolve(previous, |e| ...)` appends the next version of a history with structured edits
// (design §27, Q10).
//
// Every edit is the original's: `state`, `add_state`, `remove_state`, `args`, `result`, `method`,
// `add_method`, `remove_method`, `keyed`, `add_keyed`, `remove_keyed`, `event`, `add_event`,
// `remove_event`, `admission`. Each materials and fingerprints the version it produces, so an old plugin's
// own copy of v1 computes the same fingerprint without a build step.
//
// The one-kind rule holds across a history: a name that was a state member stays one, and whether a member
// is grantable never changes across a history (also not through a removal and a re-add), because an older
// consumer's types say which members are always there.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::contracts::contract::{
    AdmissionData, Contract, ContractData, KeyedSnapshot, MemberKind, MembersData, MethodData,
    QueriesData, VersionData,
};
use crate::contracts::declare::{
    DeclarationError, admission_data, check_members, event_snapshot, keyed_snapshot, member_path,
    read_method,
};
use crate::contracts::fingerprint::{ContractKind, materialize};
use crate::contracts::history::{Change, ChangeSide};
use crate::contracts::host_kind::HostKind;
use crate::contracts::member_map::MemberMap;
use crate::contracts::schema::{Grantable, Method, Schema};
use crate::contracts::snapshot::Snapshot;

/// The next version's edits, applied in order.
///
/// A caller writes them as a closure over a fresh [`Editor`]; the edits record which member sides they
/// changed, and [`Editor::next`] materializes the version.
pub struct Editor {
    data: Rc<ContractData>,
    kind: ContractKind,
    version: u32,
    name: String,
    members: MembersData,
    grantable: Vec<String>,
    kinds: MemberMap<MemberKind>,
    admission: Option<AdmissionData>,
    changes: Vec<Change>,
}

impl Editor {
    /// The editor of the version after `contract`'s current one.
    pub fn of(contract: &Contract) -> Editor {
        let data = contract.shared();
        let current = contract.current();
        let mut kinds = MemberMap::new();
        for (member, kind) in data.kinds.iter() {
            kinds.set(member, *kind);
        }
        Editor {
            kind: data.kind,
            version: current.version + 1,
            name: data.name.clone(),
            members: current.members.clone(),
            grantable: current.grantable.clone(),
            kinds,
            admission: data.admission.clone(),
            changes: Vec::new(),
            data,
        }
    }

    /// The version this editor produces.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// Replaces the admission's schema: the last edit of a version.
    pub fn admission(&mut self, schema: &Schema) -> Result<(), DeclarationError> {
        if self.kind == ContractKind::Local {
            return Err(DeclarationError::new(format!(
                "{} v{}.admission: only a remote contract has an admission",
                self.name, self.version
            )));
        }
        self.admission = Some(admission_data(
            &schema.value(),
            &format!("{} v{}.admission", self.name, self.version),
        )?);
        Ok(())
    }

    /// Replaces a state member's schema.
    pub fn state(&mut self, member: &str, schema: &Schema) -> Result<(), DeclarationError> {
        if !self.members.state.has(member) {
            return Err(self.no_such(member, MemberKind::State));
        }
        self.put_state(member, schema)
    }

    /// Adds a state member: a schema, or `grantable(schema)` in a `remote` contract.
    pub fn add_state(&mut self, member: &str, schema: StateAdded) -> Result<(), DeclarationError> {
        self.refuse_declared(member, MemberKind::State)?;
        let schema = self.unmarked(member, schema.schema, schema.grantable, MemberKind::State)?;
        self.put_state(member, &Schema::from_value(schema))
    }

    /// Removes a state member.
    pub fn remove_state(&mut self, member: &str) -> Result<(), DeclarationError> {
        if self.members.state.remove(member).is_none() {
            return Err(self.no_such(member, MemberKind::State));
        }
        self.grantable.retain(|name| name != member);
        Ok(())
    }

    /// Replaces a method's arguments.
    pub fn args(&mut self, member: &str, args: &Schema) -> Result<(), DeclarationError> {
        self.change_method(member, Some(args), None)
    }

    /// Replaces a method's result.
    pub fn result(&mut self, member: &str, result: &Schema) -> Result<(), DeclarationError> {
        self.change_method(member, None, Some(result))
    }

    /// Replaces a method's arguments and result.
    pub fn method(
        &mut self,
        member: &str,
        args: &Schema,
        result: &Schema,
    ) -> Result<(), DeclarationError> {
        self.change_method(member, Some(args), Some(result))
    }

    /// Adds a method: `(name, method)` or `(name, grantable(method))`.
    pub fn add_method(
        &mut self,
        member: &str,
        declaration: MethodAdded,
    ) -> Result<(), DeclarationError> {
        self.refuse_declared(member, MemberKind::Method)?;
        let path = self.path(member, MemberKind::Method);
        let marked = declaration.grantable;
        let method = declaration.method;
        self.unmarked_method(member, marked, MemberKind::Method)?;
        self.members
            .methods
            .set(member, read_method(&method, &path)?);
        self.changes.push(Change::new(member, ChangeSide::Args));
        self.changes.push(Change::new(member, ChangeSide::Result));
        self.checked()
    }

    /// Removes a method.
    pub fn remove_method(&mut self, member: &str) -> Result<(), DeclarationError> {
        if self.members.methods.remove(member).is_none() {
            return Err(DeclarationError::new(format!(
                "{} v{}: no method \"{member}\"",
                self.name, self.version
            )));
        }
        self.grantable.retain(|name| name != member);
        Ok(())
    }

    /// Replaces a keyed member's schema.
    pub fn keyed(
        &mut self,
        member: &str,
        schema: &Schema,
        key: Option<&HostKind>,
    ) -> Result<(), DeclarationError> {
        if !self.members.keyed.has(member) {
            return Err(self.no_such(member, MemberKind::Keyed));
        }
        self.put_keyed(member, schema, key)
    }

    /// Adds a keyed member.
    pub fn add_keyed(
        &mut self,
        member: &str,
        schema: &Schema,
        key: Option<&HostKind>,
    ) -> Result<(), DeclarationError> {
        self.refuse_declared(member, MemberKind::Keyed)?;
        self.put_keyed(member, schema, key)
    }

    /// Removes a keyed member.
    pub fn remove_keyed(&mut self, member: &str) -> Result<(), DeclarationError> {
        if self.members.keyed.remove(member).is_none() {
            return Err(self.no_such(member, MemberKind::Keyed));
        }
        Ok(())
    }

    /// Replaces an event member's schema.
    pub fn event(&mut self, member: &str, schema: &Schema) -> Result<(), DeclarationError> {
        if !self.members.events.has(member) {
            return Err(self.no_such(member, MemberKind::Event));
        }
        self.put_event(member, schema)
    }

    /// Adds an event member.
    pub fn add_event(&mut self, member: &str, schema: StateAdded) -> Result<(), DeclarationError> {
        self.refuse_declared(member, MemberKind::Event)?;
        let schema = self.unmarked(member, schema.schema, schema.grantable, MemberKind::Event)?;
        self.put_event(member, &Schema::from_value(schema))
    }

    /// Removes an event member.
    pub fn remove_event(&mut self, member: &str) -> Result<(), DeclarationError> {
        if self.members.events.remove(member).is_none() {
            return Err(self.no_such(member, MemberKind::Event));
        }
        self.grantable.retain(|name| name != member);
        Ok(())
    }

    /// The contract with this version appended.
    pub fn next(self) -> Contract {
        let version = materialize(
            self.kind,
            &self.data.params,
            self.version,
            self.members,
            &self.grantable,
            &self
                .data
                .flags
                .names()
                .map(str::to_string)
                .collect::<Vec<_>>(),
            self.changes,
        );
        let mut versions = self.data.versions.clone();
        versions.push(version);
        Contract::new(ContractData {
            kind: self.kind,
            name: self.data.name.clone(),
            params: self.data.params.clone(),
            host_address: self.data.host_address.clone(),
            versions,
            kinds: self.kinds,
            admission: self.admission,
            flags: self.data.flags.clone(),
        })
    }

    fn put_state(&mut self, member: &str, schema: &Schema) -> Result<(), DeclarationError> {
        let path = self.path(member, MemberKind::State);
        self.members.state.set(
            member,
            crate::contracts::snapshot::snapshot_schema(&schema.value(), &path)?,
        );
        self.changes.push(Change::new(member, ChangeSide::State));
        self.checked()
    }

    fn put_event(&mut self, member: &str, schema: &Schema) -> Result<(), DeclarationError> {
        let path = self.path(member, MemberKind::Event);
        self.members
            .events
            .set(member, event_snapshot(&schema.value(), &path)?);
        self.changes.push(Change::new(member, ChangeSide::Event));
        self.checked()
    }

    fn put_keyed(
        &mut self,
        member: &str,
        schema: &Schema,
        key: Option<&HostKind>,
    ) -> Result<(), DeclarationError> {
        if self.kind == ContractKind::Remote {
            return Err(DeclarationError::new(format!(
                "{}: keyed members are only in local contracts",
                self.path(member, MemberKind::Keyed)
            )));
        }
        let path = self.path(member, MemberKind::Keyed);
        self.members
            .keyed
            .set(member, keyed_snapshot(&schema.value(), key, &path)?);
        self.changes.push(Change::new(member, ChangeSide::Keyed));
        self.checked()
    }

    fn change_method(
        &mut self,
        member: &str,
        args: Option<&Schema>,
        result: Option<&Schema>,
    ) -> Result<(), DeclarationError> {
        let Some(old) = self.members.methods.get(member) else {
            return Err(DeclarationError::new(format!(
                "{} v{}: no method \"{member}\"",
                self.name, self.version
            )));
        };
        let path = self.path(member, MemberKind::Method);
        let new_args = match args {
            None => old.args.clone(),
            Some(args) => crate::contracts::snapshot::snapshot_arguments(
                &args.value(),
                &format!("{path}.args"),
            )?,
        };
        let new_result = match result {
            None => old.result.clone(),
            Some(result) => crate::contracts::snapshot::snapshot_schema(
                &result.value(),
                &format!("{path}.result"),
            )?,
        };
        self.members.methods.set(
            member,
            MethodData {
                args: new_args,
                result: new_result,
            },
        );
        if args.is_some() {
            self.changes.push(Change::new(member, ChangeSide::Args));
        }
        if result.is_some() {
            self.changes.push(Change::new(member, ChangeSide::Result));
        }
        self.checked()
    }

    /// A new member's schema without its mark; whether it is grantable never changes across a history.
    fn unmarked(
        &mut self,
        member: &str,
        schema: Schema,
        grantable: bool,
        kind: MemberKind,
    ) -> Result<JsonValue, DeclarationError> {
        self.refuse_mark_change(member, grantable, kind)?;
        if !grantable {
            return Ok(schema.value());
        }
        if self.kind == ContractKind::Local {
            return Err(DeclarationError::new(format!(
                "{}: only a remote contract has grantable members",
                self.path(member, kind)
            )));
        }
        self.grantable.push(member.to_string());
        Ok(schema.value())
    }

    fn unmarked_method(
        &mut self,
        member: &str,
        grantable: bool,
        kind: MemberKind,
    ) -> Result<(), DeclarationError> {
        self.refuse_mark_change(member, grantable, kind)?;
        if !grantable {
            return Ok(());
        }
        if self.kind == ContractKind::Local {
            return Err(DeclarationError::new(format!(
                "{}: only a remote contract has grantable members",
                self.path(member, kind)
            )));
        }
        self.grantable.push(member.to_string());
        Ok(())
    }

    fn refuse_mark_change(
        &self,
        member: &str,
        marked: bool,
        kind: MemberKind,
    ) -> Result<(), DeclarationError> {
        let known = self.data.kinds.get(member) == Some(&kind);
        let was_grantable = self
            .data
            .versions
            .iter()
            .any(|version| version.grantable.iter().any(|name| name == member));
        if known && marked != was_grantable {
            return Err(DeclarationError::new(format!(
                "{}: whether it is grantable never changes across a history",
                self.path(member, kind)
            )));
        }
        Ok(())
    }

    fn refuse_declared(&self, member: &str, kind: MemberKind) -> Result<(), DeclarationError> {
        let declared = self.members.state.has(member)
            || self.members.methods.has(member)
            || self.members.keyed.has(member)
            || self.members.events.has(member)
            || self.members.queries.has(member)
            || self.data.flags.has(member);
        if declared {
            return Err(DeclarationError::new(format!(
                "{}: already declared",
                self.path(member, kind)
            )));
        }
        Ok(())
    }

    fn path(&self, member: &str, kind: MemberKind) -> String {
        member_path(
            &format!("{} v{}", self.name, self.version),
            self.kind,
            member,
            kind,
        )
    }

    fn no_such(&self, member: &str, kind: MemberKind) -> DeclarationError {
        DeclarationError::new(format!(
            "{}: no such {} member",
            self.path(member, kind),
            kind.as_str()
        ))
    }

    /// A member's kind never changes, also not after a removal.
    fn checked(&mut self) -> Result<(), DeclarationError> {
        let name = format!("{} v{}", self.name, self.version);
        let contract_kind = self.kind;
        let members = std::mem::take(&mut self.members);
        let mut kinds = std::mem::take(&mut self.kinds);
        let checked = check_members(&members, &mut kinds, |member, member_kind| {
            member_path(&name, contract_kind, member, member_kind)
        });
        self.members = members;
        self.kinds = kinds;
        checked
    }
}

/// A state or event member an `add…` edit declares: plain, or grantable.
pub struct StateAdded {
    schema: Schema,
    grantable: bool,
}

impl StateAdded {
    /// A plain member.
    pub fn plain(schema: Schema) -> StateAdded {
        StateAdded {
            schema,
            grantable: false,
        }
    }

    /// A grantable member.
    pub fn grantable(schema: Schema) -> StateAdded {
        StateAdded {
            schema,
            grantable: true,
        }
    }
}

impl From<Schema> for StateAdded {
    fn from(schema: Schema) -> StateAdded {
        StateAdded::plain(schema)
    }
}

impl From<Grantable<Schema>> for StateAdded {
    fn from(marked: Grantable<Schema>) -> StateAdded {
        StateAdded::grantable(marked.member)
    }
}

/// A method an `add_method` edit declares: plain, or grantable.
pub struct MethodAdded {
    method: Method,
    grantable: bool,
}

impl MethodAdded {
    /// A plain method.
    pub fn plain(method: Method) -> MethodAdded {
        MethodAdded {
            method,
            grantable: false,
        }
    }

    /// A grantable method.
    pub fn grantable(method: Method) -> MethodAdded {
        MethodAdded {
            method,
            grantable: true,
        }
    }
}

impl From<Method> for MethodAdded {
    fn from(method: Method) -> MethodAdded {
        MethodAdded::plain(method)
    }
}

impl From<Grantable<Method>> for MethodAdded {
    fn from(marked: Grantable<Method>) -> MethodAdded {
        MethodAdded::grantable(marked.member)
    }
}

/// Appends the next version of `contract`'s history with the edits `edit` makes.
///
/// The original's `evolve(prev, (e) => e.state(...))`: one call that runs the edits and materializes the
/// version they produce.
pub fn evolve(
    contract: &Contract,
    edit: impl FnOnce(&mut Editor) -> Result<(), DeclarationError>,
) -> Result<Contract, DeclarationError> {
    let mut editor = Editor::of(contract);
    edit(&mut editor)?;
    Ok(editor.next())
}

/// The members of a version's `queries` member, for a caller that reads them: `Snapshot`s by query name.
pub type QuerySnapshots = MemberMap<Snapshot>;

/// A version's keyed members, for a caller that reads them.
pub type KeyedSnapshots = MemberMap<KeyedSnapshot>;

/// A version's `queries` members, for a caller that reads them.
pub type QueriesSnapshots = MemberMap<QueriesData>;

/// A version, for a caller that reads one: the type `evolve` appends.
pub type AppendedVersion = VersionData;
