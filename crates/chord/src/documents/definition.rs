// Document definitions: `define_state`, the fingerprint of a definition's schema, the one check of its
// `initial()` (R8), the checked `migrate` of an older value and, for a persisted document, its
// checkpoint rule.
//
// The original is `src/documents/definition.ts`. A definition is a value an app declares once: the
// document's name, its schema and version, the value it starts at, how an older value migrates and,
// for a keyed document, what its keys are. Its schema is snapshotted by the contract layer and
// fingerprinted, so the same version with another schema is caught by `SlotDefinition::check`.
//
// Two checks are counted (design §30): the *first* `initial()` of a definition is validated against
// the schema and later calls are not (R8), and every `migrate()` result is validated once as it is
// produced. A Rust `initial` cannot throw, so the only failure is a mismatch.

use std::rc::Rc;

use dpi_schema::Value as JsonValue;

use crate::context::Context;
use crate::contracts::DeclarationError;
use crate::contracts::host_kind::HostKind;
use crate::contracts::names::check_name;
use crate::contracts::schema::Schema;
use crate::contracts::snapshot::{Snapshot, snapshot_schema};
use crate::delta::Op;
use crate::documents::error::DocumentError;
use crate::metrics::count_validation;

/// When a commit of a persisted document reaches the store (Durable's `CommitPersistence`).
///
/// `Immediate`, the default, stores before the commit resolves; `Deferred` (a persisted run's state
/// change, D8) is adopted and published at once and stored with the next immediate change, the run's
/// outcome, the object's close, or about `within_ms` later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitPersistence {
    /// Store the change before the commit resolves.
    Immediate,
    /// Adopt at once, store soon: `within_ms` is the original's default of 1,000 ms when `None`.
    Deferred {
        /// The delay the original's own timer would use.
        within_ms: Option<u64>,
    },
}

impl CommitPersistence {
    /// The default, `immediate`.
    pub const fn immediate() -> CommitPersistence {
        CommitPersistence::Immediate
    }
}

/// How an older value migrates to this definition's version: the value of version `from`, mapped to
/// the current shape and checked once as it is produced (R8).
pub type Migrate = dyn Fn(&JsonValue, u32, &Context) -> Result<JsonValue, DocumentError>;

/// What a persisted document's `checkpoint_when` learns of its stored revisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckpointInfo {
    /// The deltas stored after the document's newest base, without the change being decided.
    pub deltas_since_base: u64,
}

/// Whether a commit's change of a persisted document is stored as a whole new base (`true`) or as a
/// delta. Called once per commit per changed document; creations and version changes always store a
/// base.
pub type CheckpointWhen = dyn Fn(&JsonValue, &[Op], CheckpointInfo) -> bool;

/// What a definition is keyed by: nothing (`No`, a singleton), string keys (`Keys`) or addresses of a
/// host kind (`Addresses`).
///
/// The original's `keyed` is `false | true | KindShape`; the HostKind case is why this is a tagged
/// union rather than a `bool`.
#[derive(Clone)]
pub enum KeyedBy {
    /// One document per object.
    No,
    /// Many per object, each by a string key.
    Keys,
    /// Many per object, each by an address of this kind (the key is the address's key).
    Addresses(HostKind),
}

impl KeyedBy {
    /// Whether this definition is keyed at all.
    pub fn is_keyed(&self) -> bool {
        !matches!(self, KeyedBy::No)
    }

    /// The host kind whose addresses key it, `None` for string keys and singletons.
    pub fn host(&self) -> Option<&HostKind> {
        match self {
            KeyedBy::Addresses(kind) => Some(kind),
            KeyedBy::No | KeyedBy::Keys => None,
        }
    }

    /// How the original names the key kind in a refusal: `string keys` or `addresses of <kind>`.
    pub fn describe(&self) -> String {
        match self {
            KeyedBy::No | KeyedBy::Keys => "string keys".to_string(),
            KeyedBy::Addresses(kind) => format!("addresses of {}", kind.kind),
        }
    }
}

impl std::fmt::Debug for KeyedBy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.describe())
    }
}

/// What `define_state` takes for any document.
pub struct StateOptions {
    /// The document's value schema: the contract layer snapshots it.
    pub schema: Schema,
    /// The definition's version: a stored value carries it, and a reader refuses a newer one.
    pub version: u32,
    /// A fresh value the document starts at. Called on the first declaration of each activation and by
    /// every draft of an absent document.
    pub initial: Box<dyn Fn() -> JsonValue>,
    /// Maps a value of an older version `from` to this version's shape; pure.
    pub migrate: Option<Box<Migrate>>,
    /// What the document is keyed by.
    pub keyed: KeyedBy,
    /// Stored in the host's store. Not ported yet: `Documents::declare` refuses it (see
    /// `docs/STATUS.md`).
    pub persist: bool,
    /// A persisted document's checkpoint rule; `false` (never) when absent.
    pub checkpoint_when: Option<Box<CheckpointWhen>>,
}

impl StateOptions {
    /// Options for a singleton document in memory.
    pub fn new(
        schema: Schema,
        version: u32,
        initial: impl Fn() -> JsonValue + 'static,
    ) -> StateOptions {
        StateOptions {
            schema,
            version,
            initial: Box::new(initial),
            migrate: None,
            keyed: KeyedBy::No,
            persist: false,
            checkpoint_when: None,
        }
    }

    /// Keys the document by string keys.
    pub fn keyed(mut self) -> StateOptions {
        self.keyed = KeyedBy::Keys;
        self
    }

    /// Keys the document by addresses of `kind`.
    pub fn keyed_by(mut self, kind: HostKind) -> StateOptions {
        self.keyed = KeyedBy::Addresses(kind);
        self
    }

    /// Marks it persisted with `rule`. The store layer is not ported, so `Documents::declare` refuses
    /// the declaration; the definition itself keeps the field.
    pub fn persist(mut self, rule: Box<CheckpointWhen>) -> StateOptions {
        self.persist = true;
        self.checkpoint_when = Some(rule);
        self
    }

    /// Adds `migrate`.
    pub fn migrate(
        mut self,
        migrate: impl Fn(&JsonValue, u32, &Context) -> Result<JsonValue, DocumentError> + 'static,
    ) -> StateOptions {
        self.migrate = Some(Box::new(migrate));
        self
    }
}

/// A declared document: its name, schema, version, what it is keyed by, its `initial()` and its
/// `migrate`.
///
/// The original's `StateDefinition<T, K, P>`; Rust has no static type for the document's shape, so a
/// document is a JSON value the schema checks. Held by `Rc`, so a declaration and the slot's record of
/// it are the same definition.
pub struct StateDefinition {
    name: String,
    schema: Snapshot,
    version: u32,
    keyed: KeyedBy,
    persist: bool,
    /// `hash64` of the schema's normal form: the same version with another fingerprint is a schema
    /// changed without a version bump.
    fingerprint: String,
    initial: Box<dyn Fn() -> JsonValue>,
    migrate: Option<Box<Migrate>>,
    checkpoint_when: Option<Box<CheckpointWhen>>,
    /// Set by the first `initial()` check (R8).
    checked: std::cell::Cell<bool>,
}

impl StateDefinition {
    /// Declares a document. The name must be a restricted name, and the schema must fit Chord's
    /// vocabulary (both are declaration inputs, so a failure is a [`DocumentError::Declaration`]).
    pub fn declare(name: &str, options: StateOptions) -> Result<StateDefinition, DocumentError> {
        check_name(name, "A state name")
            .map_err(|error: DeclarationError| DocumentError::declaration(error.message))?;
        let snapshot = snapshot_schema(&options.schema.value(), name)
            .map_err(|error| DocumentError::declaration(error.message))?;
        let fingerprint = crate::contracts::fingerprint_of(&snapshot.normal);
        Ok(StateDefinition {
            name: name.to_string(),
            schema: snapshot,
            version: options.version,
            keyed: options.keyed,
            persist: options.persist,
            fingerprint,
            initial: options.initial,
            migrate: options.migrate,
            checkpoint_when: options.checkpoint_when,
            checked: std::cell::Cell::new(false),
        })
    }

    /// The document's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The definition's version.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// `hash64` of the schema's normal form.
    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    /// Whether the definition is keyed, by string keys or by addresses.
    pub fn keyed(&self) -> bool {
        self.keyed.is_keyed()
    }

    /// What the definition is keyed by.
    pub fn keyed_by(&self) -> &KeyedBy {
        &self.keyed
    }

    /// The host kind whose addresses key it.
    pub fn host(&self) -> Option<&HostKind> {
        self.keyed.host()
    }

    /// Whether its documents are stored in the host's store.
    pub fn persist(&self) -> bool {
        self.persist
    }

    /// The schema snapshot the definition was declared with.
    pub fn schema(&self) -> &Snapshot {
        &self.schema
    }

    /// A fresh `initial()` value. The first is checked against the schema and counted; later ones are
    /// not (R8).
    pub fn initial(&self, context: &Context) -> Result<JsonValue, DocumentError> {
        let value = (self.initial)();
        if !self.checked.get() {
            self.check(&value, "initial()", context)?;
            self.checked.set(true);
        }
        Ok(value)
    }

    /// `old`, a value of version `from`, migrated to this version and checked against the schema once
    /// as it is produced (R8, counted). Fails without a `migrate` and when the result does not match.
    pub fn migrate_value(
        &self,
        old: &JsonValue,
        from: u32,
        context: &Context,
    ) -> Result<JsonValue, DocumentError> {
        let Some(migrate) = &self.migrate else {
            return Err(DocumentError::declaration(format!(
                "{}: no migrate from version {from} to {}",
                self.name, self.version
            )));
        };
        let value = migrate(old, from, context)?;
        self.check(&value, &format!("migrate() from version {from}"), context)?;
        Ok(value)
    }

    /// Whether a persisted document's change is stored as a new base; never asked in memory.
    pub fn checkpoint_when(&self, value: &JsonValue, ops: &[Op], info: CheckpointInfo) -> bool {
        match &self.checkpoint_when {
            Some(rule) => rule(value, ops, info),
            None => false,
        }
    }

    fn check(&self, value: &JsonValue, what: &str, context: &Context) -> Result<(), DocumentError> {
        count_validation(context);
        if self.schema.validator(context).check(value) {
            return Ok(());
        }
        Err(DocumentError::declaration(format!(
            "{}: {what} does not match the schema",
            self.name
        )))
    }
}

impl std::fmt::Debug for StateDefinition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StateDefinition")
            .field("name", &self.name)
            .field("version", &self.version)
            .field("keyed", &self.keyed)
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

/// Declares a document: a singleton per object, a keyed one, or a persisted one (which the documents
/// layer refuses until the store is ported).
pub fn define_state(
    name: &str,
    options: StateOptions,
) -> Result<Rc<StateDefinition>, DocumentError> {
    Ok(Rc::new(StateDefinition::declare(name, options)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::contracts::schema::{num, obj, str};

    fn counter() -> Rc<StateDefinition> {
        define_state(
            "counter",
            StateOptions::new(obj([("count", num())]), 1, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            }),
        )
        .expect("declared")
    }

    #[test]
    fn a_definition_carries_its_name_version_and_a_stable_fingerprint() {
        let definition = counter();
        assert_eq!(definition.name(), "counter");
        assert_eq!(definition.version(), 1);
        assert!(!definition.keyed());
        assert!(!definition.persist());
        assert_eq!(definition.fingerprint().len(), 16);
        // The fingerprint is the schema's normal form's hash, so a second declaration agrees.
        assert_eq!(counter().fingerprint(), definition.fingerprint());
    }

    #[test]
    fn a_bad_name_is_a_declaration_mistake() {
        let error = define_state(
            "Counter",
            StateOptions::new(obj([("count", num())]), 1, || JsonValue::Null),
        )
        .unwrap_err();
        assert_eq!(error.code(), None);
        assert!(error.message().contains("A state name"), "{error}");
    }

    #[test]
    fn the_first_initial_is_checked_and_later_ones_are_not() {
        // `initial()` yields `{count: 0}` at first and a wrong shape afterwards: only the first is
        // checked (R8).
        let calls = std::cell::Cell::new(0u32);
        let definition = define_state(
            "changing",
            StateOptions::new(obj([("count", num())]), 1, move || {
                let call = calls.get();
                calls.set(call + 1);
                if call == 0 {
                    JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
                } else {
                    JsonValue::string("wrong")
                }
            }),
        )
        .expect("declared");
        let context = background_context();
        assert!(definition.initial(&context).is_ok());
        // The second is not checked, so it comes back as it is.
        assert_eq!(
            dpi_schema::json::stringify(&definition.initial(&context).expect("unchecked")),
            "\"wrong\""
        );
    }

    #[test]
    fn an_initial_that_does_not_match_the_schema_is_refused() {
        let definition = define_state(
            "bad",
            StateOptions::new(obj([("count", num())]), 1, || {
                JsonValue::object([(Rc::from("count"), JsonValue::string("no"))])
            }),
        )
        .expect("declared");
        let error = definition.initial(&background_context()).unwrap_err();
        assert_eq!(error.message(), "bad: initial() does not match the schema");
    }

    #[test]
    fn migrate_is_checked_and_a_missing_one_is_refused() {
        let context = background_context();
        let migrated = define_state(
            "migrated",
            StateOptions::new(obj([("count", num())]), 2, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            })
            .migrate(|old, from, _context| {
                assert_eq!(from, 1);
                let count = match old.get("n") {
                    Some(JsonValue::Number(count)) => *count,
                    _ => 0.0,
                };
                Ok(JsonValue::object([(
                    Rc::from("count"),
                    JsonValue::number(count),
                )]))
            }),
        )
        .expect("declared");
        let old = JsonValue::object([(Rc::from("n"), JsonValue::number(3.0))]);
        assert_eq!(
            dpi_schema::json::stringify(
                &migrated.migrate_value(&old, 1, &context).expect("migrated")
            ),
            r#"{"count":3}"#
        );
        let error = counter().migrate_value(&old, 1, &context).unwrap_err();
        assert_eq!(error.message(), "counter: no migrate from version 1 to 1");
    }

    #[test]
    fn a_migration_that_does_not_match_the_schema_is_refused_though_it_ran() {
        let context = background_context();
        let definition = define_state(
            "broken",
            StateOptions::new(obj([("count", num())]), 2, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            })
            .migrate(|_old, _from, _context| Ok(JsonValue::string("no"))),
        )
        .expect("declared");
        let error = definition
            .migrate_value(&JsonValue::Null, 1, &context)
            .unwrap_err();
        assert_eq!(
            error.message(),
            "broken: migrate() from version 1 does not match the schema"
        );
    }

    #[test]
    fn keyed_definitions_describe_their_keys() {
        let keys = define_state(
            "by_key",
            StateOptions::new(obj([("v", str())]), 1, || {
                JsonValue::object(Vec::<(Rc<str>, JsonValue)>::new())
            })
            .keyed(),
        )
        .expect("declared");
        assert!(keys.keyed());
        assert_eq!(keys.keyed_by().describe(), "string keys");
        assert!(keys.host().is_none());
        let kind = HostKind::declare("session", vec![("id".to_string(), str())]).expect("kind");
        let addresses = define_state(
            "by_address",
            StateOptions::new(obj([("v", str())]), 1, || {
                JsonValue::object(Vec::<(Rc<str>, JsonValue)>::new())
            })
            .keyed_by(kind),
        )
        .expect("declared");
        assert_eq!(addresses.keyed_by().describe(), "addresses of session");
        assert_eq!(
            addresses.host().map(|kind| kind.kind.as_str()),
            Some("session")
        );
    }

    #[test]
    fn the_checkpoint_rule_defaults_to_never_and_persist_keeps_the_rule() {
        let context = background_context();
        let definition = counter();
        assert!(!definition.checkpoint_when(
            &definition.initial(&context).expect("initial"),
            &[],
            CheckpointInfo {
                deltas_since_base: 0
            }
        ));
        let saw = Rc::new(std::cell::Cell::new(0u64));
        let seen = Rc::clone(&saw);
        let persisted = define_state(
            "persisted",
            StateOptions::new(obj([("count", num())]), 1, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            })
            .persist(Box::new(move |_value, _ops, info| {
                seen.set(info.deltas_since_base);
                info.deltas_since_base >= 99
            })),
        )
        .expect("declared");
        assert!(persisted.persist());
        assert!(persisted.checkpoint_when(
            &JsonValue::Null,
            &[],
            CheckpointInfo {
                deltas_since_base: 100
            }
        ));
        assert_eq!(saw.get(), 100);
    }
}
