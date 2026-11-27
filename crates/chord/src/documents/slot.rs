// Document slots: one per declared document name on its object, across the object's attempts. A slot
// holds the documents' trackers, the definition its values are of, and the address source its
// handles and members watch. This file: what every slot is, the definition a slot's values are of, and
// the singleton's slot; the keyed one is `keyed_slot.rs`.
//
// The original is `src/documents/slot.ts`. Not ported: the persisted slot's store side (`Stored`,
// `stage`, `load`), which needs the store layer, and the pins an attempt's factory declares between
// activations. A slot here is in memory only, and `Documents::declare` refuses a persisted
// definition rather than pretending to store it.

use std::rc::Rc;

use pi_schema::Value as JsonValue;

use crate::context::Context;
use crate::data::{ChordError, ChordErrorKind, ReleasedReason};
use crate::delta::{Prepared, Tracker};
use crate::documents::address_source::{AddressSource, WatchHandle};
use crate::documents::batch::{AddressId, Batch};
use crate::documents::definition::StateDefinition;
use crate::documents::documents::Core;
use crate::documents::error::DocumentError;

/// The definition a slot's values are of: the one that hydrated it last, and the first declaration
/// until then.
///
/// The checks of a new attempt's declaration and the old handles' version fence (R15) read it.
pub struct SlotDefinition {
    current: Rc<StateDefinition>,
    hydrated: bool,
}

impl SlotDefinition {
    /// A slot definition whose first declaration is `definition`.
    pub fn new(definition: Rc<StateDefinition>) -> SlotDefinition {
        SlotDefinition {
            current: definition,
            hydrated: false,
        }
    }

    /// The definition the values are of.
    pub fn current(&self) -> &Rc<StateDefinition> {
        &self.current
    }

    /// The definition the values were hydrated with, `None` before the first hydration.
    pub fn hydrated(&self) -> Option<&Rc<StateDefinition>> {
        if self.hydrated {
            Some(&self.current)
        } else {
            None
        }
    }

    /// Checks a declaration of this name by a new attempt: a flipped `keyed` or `persist`, another key
    /// kind, a version older than the values, or the same version with another fingerprint throws.
    pub fn check(&self, definition: &StateDefinition) -> Result<(), DocumentError> {
        let current = &self.current;
        let name = current.name();
        if definition.keyed() != current.keyed() {
            return Err(DocumentError::declaration(format!(
                "{name}: declared {}, its documents are not",
                if definition.keyed() {
                    "keyed"
                } else {
                    "singleton"
                }
            )));
        }
        let declared_host = definition.host().map(|kind| kind.kind.as_str());
        let current_host = current.host().map(|kind| kind.kind.as_str());
        if declared_host != current_host {
            let keys = |kind: Option<&str>| match kind {
                Some(kind) => format!("addresses of {kind}"),
                None => "string keys".to_string(),
            };
            return Err(DocumentError::declaration(format!(
                "{name}: declared with {}, its documents have {}",
                keys(declared_host),
                keys(current_host)
            )));
        }
        if definition.persist() != current.persist() {
            return Err(DocumentError::declaration(format!(
                "{name}: declared {}, its documents are not",
                if definition.persist() {
                    "persisted"
                } else {
                    "in memory"
                }
            )));
        }
        if definition.version() < current.version() {
            return Err(DocumentError::declaration(format!(
                "{name}: version {} is older than its documents' ({})",
                definition.version(),
                current.version()
            )));
        }
        if definition.version() == current.version()
            && definition.fingerprint() != current.fingerprint()
        {
            return Err(DocumentError::declaration(format!(
                "{name}: the schema changed without a version bump (version {})",
                current.version()
            )));
        }
        Ok(())
    }

    /// Records the hydration with `definition`.
    pub fn hydrate(&mut self, definition: Rc<StateDefinition>) {
        self.current = definition;
        self.hydrated = true;
    }

    /// Refuses a handle of `version` once the values migrated past it (`released/version`), and one of a
    /// newer version until its activation migrated them (`not_ready`).
    pub fn assert_version(&self, version: u32) -> Result<(), DocumentError> {
        let current = &self.current;
        if version == current.version() {
            return Ok(());
        }
        let message = format!(
            "{}: a handle of version {version}; the documents are at version {}",
            current.name(),
            current.version()
        );
        if version < current.version() {
            return Err(DocumentError::from(ChordError::new(
                ChordErrorKind::Released(Some(ReleasedReason::Version)),
                message,
                None,
            )));
        }
        Err(DocumentError::from(ChordError::new(
            ChordErrorKind::NotReady,
            format!("{message} until the activation migrates them"),
            None,
        )))
    }
}

/// A singleton's slot: one tracker while written, `initial()` while absent; the source its handles and
/// members watch.
///
/// A persisted singleton would load once per object; with no store, a slot here is always loaded and
/// never stored (`Documents::declare` refuses `persist`).
pub struct SingletonSlot {
    core: Rc<Core>,
    definition: SlotDefinition,
    /// The `initial()` taken at hydration; `None` before the first.
    initial: Option<JsonValue>,
    tracker: Option<Tracker>,
    /// Whether the document is in memory: always, for an in-memory slot.
    loaded: bool,
    address: AddressSource,
}

impl SingletonSlot {
    /// A slot of `definition` on `batch`, owned by the object `core` describes.
    pub fn new(core: Rc<Core>, definition: Rc<StateDefinition>, batch: Rc<Batch>) -> SingletonSlot {
        let name = definition.name().to_string();
        SingletonSlot {
            core,
            definition: SlotDefinition::new(definition),
            initial: None,
            tracker: None,
            loaded: true,
            address: AddressSource::new(batch, AddressId::new(name, "")),
        }
    }

    /// The definition the values are of.
    pub fn definition(&self) -> &SlotDefinition {
        &self.definition
    }

    /// The document's value: the tracker's, or `initial()` while it is absent.
    ///
    /// `not_ready` before the first hydration; `released` once the object ended, as the original's
    /// `assertLive` refuses it.
    pub fn value(&self) -> Result<JsonValue, DocumentError> {
        self.core.assert_live()?;
        if self.initial.is_none() || !self.loaded {
            return Err(self.not_ready());
        }
        Ok(self.read())
    }

    /// A watch of the document, starting at its current value.
    pub fn watch(&self, context: &Context) -> Result<WatchHandle, DocumentError> {
        let value = self.value()?;
        self.address.open_watch(value, context)
    }

    /// Whether the document has a tracker: a write reached it since the slot was made.
    pub fn has_current(&self) -> bool {
        self.tracker.is_some()
    }

    /// The tracker's revision, `None` while the document is absent.
    pub fn revision(&self) -> Option<u64> {
        self.tracker.as_ref().map(|tracker| tracker.revision())
    }

    /// The tracker a commit adopts into, `None` while the document is absent.
    pub fn current(&mut self) -> Option<&mut Tracker> {
        self.tracker.as_mut()
    }

    /// The value a draft of the absent document starts from: the `initial()` taken at hydration.
    pub fn initial_value(&self) -> Result<JsonValue, DocumentError> {
        match &self.initial {
            Some(initial) => Ok(initial.clone()),
            None => Err(self.not_ready()),
        }
    }

    /// Takes the attempt's declaration (`check` accepted it): the first takes `initial()`; a newer
    /// version migrates the value in memory and takes `initial()` again; the same version keeps
    /// everything.
    ///
    /// Returns whether the value changed outside a commit (a migration), which a caller delivers as a
    /// root replacement.
    pub fn hydrate(
        &mut self,
        definition: Rc<StateDefinition>,
        context: &Context,
    ) -> Result<bool, DocumentError> {
        let from = self.definition.hydrated().cloned();
        if let Some(from) = &from {
            if from.version() == definition.version() {
                self.definition.hydrate(definition);
                return Ok(false);
            }
        }
        let before = match &from {
            None => None,
            Some(_) if !self.loaded => None,
            Some(_) => Some(self.read()),
        };
        if let (Some(tracker), Some(from)) = (&self.tracker, &from) {
            let migrated = definition.migrate_value(tracker.value(), from.version(), context)?;
            self.tracker = Some(Tracker::track(migrated));
        }
        self.initial = Some(definition.initial(context)?);
        self.definition.hydrate(definition);
        if before.is_some() {
            // A value changed outside a commit (a migration): its frame is a root replacement.
            let value = self.read();
            self.address.replaced(value);
            return Ok(true);
        }
        Ok(false)
    }

    /// Adopts a commit of the document: the draft's tracker becomes the slot's, and the frame records
    /// what changed. `fresh` is the tracker the transaction made for an absent document.
    pub fn adopt(
        &mut self,
        fresh: Option<Tracker>,
        prepared: &Prepared,
    ) -> Result<(), DocumentError> {
        let before = self.read();
        match fresh {
            Some(mut tracker) => {
                tracker.adopt(prepared)?;
                self.tracker = Some(tracker);
            }
            None => {
                let tracker = self.tracker.as_mut().ok_or_else(|| {
                    DocumentError::declaration(
                        "a transaction adopted a document it never drafted".to_string(),
                    )
                })?;
                tracker.adopt(prepared)?;
            }
        }
        self.address.written(&before, prepared);
        Ok(())
    }

    /// Retires the document: it reads `initial()` again, and the frame says it was retired.
    pub fn retire(&mut self) {
        self.tracker = None;
        let initial = self.read();
        self.address.retired(initial);
    }

    /// Delivers this commit's frame to the slot's watches.
    pub fn deliver(&mut self, context: &Context) {
        let value = self.read();
        self.address.deliver(value, context);
    }

    /// Its object ended or no attempt declares it any more: the document goes and its watches end.
    pub fn drop_documents(&mut self) {
        self.tracker = None;
        self.address.end_watches();
    }

    /// The value without the live and hydration checks, for the frame a commit makes.
    fn read(&self) -> JsonValue {
        match &self.tracker {
            Some(tracker) => tracker.value().clone(),
            None => self.initial.clone().unwrap_or(JsonValue::Null),
        }
    }

    fn not_ready(&self) -> DocumentError {
        DocumentError::from(ChordError::new(
            ChordErrorKind::NotReady,
            format!(
                "{}: read before activation",
                self.definition.current().name()
            ),
            None,
        ))
    }
}

/// One slot of an object's documents: its singleton or its keyed one.
///
/// The original's `DocumentSlot` interface; a tagged union here so the two shapes' methods cannot be
/// called on the wrong one.
pub enum Slot {
    /// One document per object.
    Singleton(SingletonSlot),
    /// Many documents per object, by key.
    Keyed(crate::documents::keyed_slot::KeyedSlot),
}

impl Slot {
    /// The definition's name.
    pub fn name(&self) -> &str {
        match self {
            Slot::Singleton(slot) => slot.definition().current().name(),
            Slot::Keyed(slot) => slot.definition().current().name(),
        }
    }

    /// The definition the values are of.
    pub fn definition(&self) -> &SlotDefinition {
        match self {
            Slot::Singleton(slot) => slot.definition(),
            Slot::Keyed(slot) => slot.definition(),
        }
    }

    /// Whether the document at `key` has a tracker in memory.
    pub fn has(&self, key: &str) -> bool {
        match self {
            Slot::Singleton(slot) => slot.has_current(),
            Slot::Keyed(slot) => slot.has(key),
        }
    }

    /// Takes the attempt's declaration; returns whether a value changed outside a commit.
    pub fn hydrate(
        &mut self,
        definition: Rc<StateDefinition>,
        context: &Context,
    ) -> Result<bool, DocumentError> {
        match self {
            Slot::Singleton(slot) => slot.hydrate(definition, context),
            Slot::Keyed(slot) => slot.hydrate(definition, context),
        }
    }

    /// Adopts a commit of the document at `key`.
    pub fn adopt(
        &mut self,
        key: &str,
        fresh: Option<Tracker>,
        prepared: &Prepared,
    ) -> Result<(), DocumentError> {
        match self {
            Slot::Singleton(slot) => slot.adopt(fresh, prepared),
            Slot::Keyed(slot) => slot.adopt(key, fresh, prepared),
        }
    }

    /// Retires the document at `key`.
    pub fn retire(&mut self, key: &str) {
        match self {
            Slot::Singleton(slot) => slot.retire(),
            Slot::Keyed(slot) => slot.retire(key),
        }
    }

    /// Delivers this commit's frame for the document at `key`.
    pub fn deliver(&mut self, key: &str, context: &Context) {
        match self {
            Slot::Singleton(slot) => slot.deliver(context),
            Slot::Keyed(slot) => slot.deliver(key, context),
        }
    }

    /// Drops the slot's documents and ends its watches.
    pub fn drop_documents(&mut self) {
        match self {
            Slot::Singleton(slot) => slot.drop_documents(),
            Slot::Keyed(slot) => slot.drop_documents(),
        }
    }

    /// A change over the document at `key`, begun on its tracker or, when it is absent (or
    /// `from_initial`, a retirement earlier in the same transaction), on a fresh `initial()`.
    ///
    /// Returns the change and, for an absent document, the tracker the commit adopts into and installs.
    pub fn begin(
        &mut self,
        key: &str,
        from_initial: bool,
        context: &Context,
    ) -> Result<(crate::delta::Change, Option<Tracker>), DocumentError> {
        match self {
            Slot::Singleton(slot) => {
                if !from_initial {
                    if let Some(tracker) = slot.current() {
                        return Ok((tracker.begin_change(), None));
                    }
                }
                let mut tracker = Tracker::track(slot.initial_value()?);
                Ok((tracker.begin_change(), Some(tracker)))
            }
            Slot::Keyed(slot) => {
                if !from_initial {
                    if let Some(tracker) = slot.current(key, context)? {
                        return Ok((tracker.begin_change(), None));
                    }
                }
                let mut tracker = Tracker::track(slot.initial_value(context)?);
                Ok((tracker.begin_change(), Some(tracker)))
            }
        }
    }

    /// The revision of the document at `key`, `None` while it is absent.
    pub fn revision(&self, key: &str) -> Option<u64> {
        match self {
            Slot::Singleton(slot) => slot.revision(),
            Slot::Keyed(slot) => slot.revision(key),
        }
    }

    /// The stored key of `value`: a singleton ignores it, a keyed slot applies `key.rs`'s rules.
    pub fn resolve_key(&self, value: &JsonValue) -> Result<String, DocumentError> {
        match self {
            Slot::Singleton(_) => Ok(String::new()),
            Slot::Keyed(slot) => slot.resolve_key(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::contracts::schema::{num, obj};
    use crate::documents::definition::{StateOptions, define_state};
    use crate::documents::documents::Documents;

    fn counter(version: u32) -> Rc<StateDefinition> {
        define_state(
            "counter",
            StateOptions::new(obj([("count", num())]), version, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            }),
        )
        .expect("declared")
    }

    #[test]
    fn a_declaration_that_flips_a_slot_is_refused_in_the_originals_words() {
        let slot = SlotDefinition::new(counter(1));
        let keyed = define_state(
            "counter",
            StateOptions::new(obj([("count", num())]), 1, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            })
            .keyed(),
        )
        .expect("declared");
        assert_eq!(
            slot.check(&keyed).unwrap_err().message(),
            "counter: declared keyed, its documents are not"
        );
        let older = counter(0);
        assert_eq!(
            slot.check(&older).unwrap_err().message(),
            "counter: version 0 is older than its documents' (1)"
        );
        let newer = counter(2);
        assert!(slot.check(&newer).is_ok());
        let changed_schema = define_state(
            "counter",
            StateOptions::new(obj([("other", num())]), 1, || {
                JsonValue::object([(Rc::from("other"), JsonValue::number(0.0))])
            }),
        )
        .expect("declared");
        assert!(
            slot.check(&changed_schema)
                .unwrap_err()
                .message()
                .contains("without a version bump")
        );
    }

    #[test]
    fn a_handle_of_another_version_is_refused_released_or_not_ready() {
        let slot = SlotDefinition::new(counter(2));
        assert!(slot.assert_version(2).is_ok());
        let old = slot.assert_version(1).unwrap_err();
        assert_eq!(old.code(), Some("released"));
        assert_eq!(old.reason(), Some("version"));
        let new = slot.assert_version(3).unwrap_err();
        assert_eq!(new.code(), Some("not_ready"));
        assert!(
            new.message()
                .ends_with("until the activation migrates them")
        );
    }

    #[test]
    fn a_slot_reads_initial_before_hydration_and_its_tracker_after_a_write() {
        let mut documents = Documents::new("test");
        let definition = counter(1);
        let token = crate::documents::fence::SealToken::new();
        documents
            .declare(Rc::clone(&definition), &token)
            .expect("declared");
        let error = match documents.slot("counter").expect("slot") {
            Slot::Singleton(slot) => slot.value().unwrap_err(),
            Slot::Keyed(_) => panic!("a singleton"),
        };
        assert_eq!(error.code(), Some("not_ready"));
        assert_eq!(error.message(), "counter: read before activation");
        documents
            .hydrate(&[definition], &background_context())
            .expect("hydrated");
        let slot = documents.slot("counter").expect("slot");
        let Slot::Singleton(slot) = slot else {
            panic!("a singleton");
        };
        assert_eq!(
            pi_schema::json::stringify(&slot.value().expect("value")),
            "{\"count\":0}"
        );
        assert!(!slot.has_current());
    }
}
