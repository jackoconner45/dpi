// Keyed slots: the documents of one keyed name on one object, by key. Every present document stays in
// memory; each key a watch follows has its own source, made by the first watch and kept until the slot
// drops.
//
// The original is `src/documents/keyed-slot.ts`. Not ported, because they need the store layer: a cold
// document's load (a line job shared by its waiters), the store's key pages behind `keys()`, the
// residency clock that evicts an unpinned persisted document, and `readChanged`/`adoptChanged` for a
// host's own data change. A slot here is in memory only, so `get` and `keys` answer from the residents
// and a document that is absent is absent, not cold.
//
// The key is a trust boundary: plugin code hands in a string or an address of the definition's host
// kind, and the slot turns it into the key memory and the store agree on (`key.rs`).

use std::rc::Rc;

use pi_schema::Value as JsonValue;

use crate::context::Context;
use crate::data::{ChordError, InvalidReason};
use crate::delta::{Prepared, Tracker};
use crate::documents::address_source::{AddressSource, WatchHandle};
use crate::documents::batch::AddressId;
use crate::documents::definition::StateDefinition;
use crate::documents::documents::Core;
use crate::documents::error::DocumentError;
use crate::documents::key::{compare_text, stored_text};
use crate::documents::slot::SlotDefinition;

/// One keyed document in memory: its key, its tracker and the definition version its value is at.
struct Resident {
    key: String,
    tracker: Tracker,
    /// Below the slot's definition version, the value migrates on its next access.
    version: u32,
}

/// One pinned key of a keyed slot as a source: the document's value, `initial()` while it is absent;
/// a retirement arrives with the `retired` flag.
pub struct KeySource {
    key: String,
    initial: JsonValue,
    address: AddressSource,
}

impl KeySource {
    /// The key this source follows.
    pub fn key(&self) -> &str {
        &self.key
    }
}

/// A keyed slot: one resident per document in memory, one source per watched key.
pub struct KeyedSlot {
    core: Rc<Core>,
    definition: SlotDefinition,
    residents: Vec<Resident>,
    sources: Vec<KeySource>,
    /// Whether its documents are stored; always false until the store layer is ported.
    persisted: bool,
    /// The name the slot's key refusals use, made once: `${name}: key`.
    key_what: String,
}

impl KeyedSlot {
    /// A slot of `definition` on `batch`. `persisted` is accepted so the declaration path is the
    /// original's, but the documents layer refuses a persisted definition before it gets here.
    pub fn new(core: Rc<Core>, definition: Rc<StateDefinition>, persisted: bool) -> KeyedSlot {
        let name = definition.name().to_string();
        KeyedSlot {
            core,
            key_what: format!("{name}: key"),
            definition: SlotDefinition::new(definition),
            residents: Vec::new(),
            sources: Vec::new(),
            persisted,
        }
    }

    /// The definition the values are of.
    pub fn definition(&self) -> &SlotDefinition {
        &self.definition
    }

    /// Whether its documents are stored.
    pub fn persisted(&self) -> bool {
        self.persisted
    }

    /// The revision of the document at `key`, `None` while it is absent.
    pub fn revision(&self, key: &str) -> Option<u64> {
        self.residents
            .iter()
            .find(|resident| resident.key == key)
            .map(|resident| resident.tracker.revision())
    }

    /// Whether `key` has a resident document.
    pub fn has(&self, key: &str) -> bool {
        self.residents.iter().any(|resident| resident.key == key)
    }

    /// The value at `key`, `None` when absent.
    pub fn value(&self, key: &str, context: &Context) -> Result<Option<JsonValue>, DocumentError> {
        self.core.assert_live()?;
        let _ = context;
        Ok(self
            .residents
            .iter()
            .find(|resident| resident.key == key)
            .map(|resident| resident.tracker.value().clone()))
    }

    /// The present keys in code point order.
    pub fn keys(&self, context: &Context) -> Result<Vec<String>, DocumentError> {
        self.core.assert_live()?;
        let _ = context;
        let mut keys: Vec<String> = self
            .residents
            .iter()
            .map(|resident| resident.key.clone())
            .collect();
        keys.sort_by(|left, right| compare_text(left, right));
        Ok(keys)
    }

    /// The tracker a commit adopts into, `None` while the document is absent.
    ///
    /// A resident whose version is below the slot's migrates on this access.
    pub fn current(
        &mut self,
        key: &str,
        context: &Context,
    ) -> Result<Option<&mut Tracker>, DocumentError> {
        let version = self.definition.current().version();
        let Some(resident) = self
            .residents
            .iter_mut()
            .find(|resident| resident.key == key)
        else {
            return Ok(None);
        };
        if resident.version != version {
            let migrated = self.definition.current().migrate_value(
                resident.tracker.value(),
                resident.version,
                context,
            )?;
            resident.tracker = Tracker::track(migrated);
            resident.version = version;
        }
        Ok(Some(&mut resident.tracker))
    }

    /// The value a draft of an absent document starts from: a fresh `initial()`.
    pub fn initial_value(&self, context: &Context) -> Result<JsonValue, DocumentError> {
        self.definition.current().initial(context)
    }

    /// Takes the attempt's declaration: a newer version migrates every watched document now (all or
    /// none) and takes `initial()` again for its source.
    pub fn hydrate(
        &mut self,
        definition: Rc<StateDefinition>,
        context: &Context,
    ) -> Result<bool, DocumentError> {
        let from = self.definition.hydrated().cloned();
        self.definition.hydrate(Rc::clone(&definition));
        let Some(from) = from else {
            return Ok(false);
        };
        if from.version() == definition.version() {
            return Ok(false);
        }
        // The watched keys migrate now, because their sources are watched; the others migrate on their
        // next access.
        let watched: Vec<String> = self
            .sources
            .iter()
            .map(|source| source.key.clone())
            .collect();
        for key in &watched {
            if let Some(resident) = self.residents.iter_mut().find(|entry| &entry.key == key) {
                let migrated = definition.migrate_value(
                    resident.tracker.value(),
                    resident.version,
                    context,
                )?;
                resident.tracker = Tracker::track(migrated);
                resident.version = definition.version();
            }
        }
        let initial = definition.initial(context)?;
        // Every watched key takes `initial()` again and reads the migrated value as a root replacement
        // (the original's `KeySource.retake`).
        let values: Vec<(String, JsonValue)> = self
            .sources
            .iter()
            .map(|source| (source.key.clone(), self.peek(&source.key)))
            .collect();
        let watched_changed = !values.is_empty();
        for (key, value) in values {
            if let Some(source) = self.sources.iter_mut().find(|source| source.key == key) {
                source.initial = initial.clone();
                source.address.replaced(value);
            }
        }
        Ok(watched_changed)
    }

    /// Adopts a commit of the document at `key`: the tracker becomes (or replaces) the resident, and
    /// the frame records what changed. `fresh` is the tracker the transaction made for an absent
    /// document.
    pub fn adopt(
        &mut self,
        key: &str,
        fresh: Option<Tracker>,
        prepared: &Prepared,
    ) -> Result<(), DocumentError> {
        let before = self.peek(key);
        let version = self.definition.current().version();
        match fresh {
            Some(mut tracker) => {
                tracker.adopt(prepared)?;
                match self
                    .residents
                    .iter_mut()
                    .find(|resident| resident.key == key)
                {
                    Some(resident) => {
                        resident.tracker = tracker;
                        resident.version = version;
                    }
                    None => self.residents.push(Resident {
                        key: key.to_string(),
                        tracker,
                        version,
                    }),
                }
            }
            None => {
                let resident = self
                    .residents
                    .iter_mut()
                    .find(|resident| resident.key == key)
                    .ok_or_else(|| {
                        DocumentError::declaration(
                            "a transaction adopted a document it never drafted".to_string(),
                        )
                    })?;
                resident.tracker.adopt(prepared)?;
                resident.version = version;
            }
        }
        if let Some(source) = self.sources.iter_mut().find(|source| source.key == key) {
            source.address.written(&before, prepared);
        }
        Ok(())
    }

    /// Retires the document at `key`: out of memory, its source reads `initial()` with the flag.
    pub fn retire(&mut self, key: &str) {
        self.residents.retain(|resident| resident.key != key);
        if let Some(source) = self.sources.iter_mut().find(|source| source.key == key) {
            let initial = source.initial.clone();
            source.address.retired(initial);
        }
    }

    /// Delivers this commit's frame for the document at `key`.
    pub fn deliver(&mut self, key: &str, context: &Context) {
        let value = self.peek(key);
        if let Some(source) = self.sources.iter_mut().find(|source| source.key == key) {
            source.address.deliver(value, context);
        }
    }

    /// A watch of the document at `key`, `None` when it is absent.
    pub fn watch(
        &mut self,
        key: &str,
        context: &Context,
    ) -> Result<Option<WatchHandle>, DocumentError> {
        self.core.assert_live()?;
        if !self.has(key) {
            return Ok(None);
        }
        if !self.sources.iter().any(|source| source.key == key) {
            let initial = self.definition.current().initial(context)?;
            self.sources.push(KeySource {
                key: key.to_string(),
                initial,
                address: AddressSource::new(
                    self.core.batch(),
                    AddressId::new(self.definition.current().name().to_string(), key),
                ),
            });
        }
        let value = self.peek(key);
        let source = self
            .sources
            .iter()
            .find(|source| source.key == key)
            .expect("made above");
        source.address.open_watch(value, context).map(Some)
    }

    /// Its object ended or no attempt declares it any more: the documents go and the keys' watches end.
    pub fn drop_documents(&mut self) {
        self.residents.clear();
        for source in self.sources.drain(..) {
            source.address.end_watches();
        }
    }

    /// The key a handle was given: an address of the definition's host kind by its computed key, or a
    /// string as it is. The store's text rules are [`KeyedSlot::key`]'s, applied by
    /// [`KeyedSlot::resolve_key`] and every entry point that keeps a key.
    ///
    /// A trust boundary: plugin code hands in any JSON value.
    pub fn key_of(&self, value: &JsonValue) -> Result<String, DocumentError> {
        let Some(kind) = self.definition.current().host() else {
            let Some(text) = value.as_str() else {
                return Err(self.bad_key("expected a string"));
            };
            return Ok(text.to_string());
        };
        let Some(stored) = kind.key_of(value) else {
            return Err(self.bad_key(&format!("expected an address of {}", kind.kind)));
        };
        Ok(stored)
    }

    /// `value` as the slot and the store keep it: its key, then the text rules.
    pub fn resolve_key(&self, value: &JsonValue) -> Result<String, DocumentError> {
        self.key(&self.key_of(value)?)
    }

    /// `key` as the store keeps it: the `str()` text rules, NUL refused.
    pub fn key(&self, key: &str) -> Result<String, DocumentError> {
        stored_text(key, &self.key_what)
    }

    /// The value the slot shows for `key` without the live and hydration checks.
    fn peek(&self, key: &str) -> JsonValue {
        match self.residents.iter().find(|resident| resident.key == key) {
            Some(resident) => resident.tracker.value().clone(),
            None => self
                .sources
                .iter()
                .find(|source| source.key == key)
                .map(|source| source.initial.clone())
                .unwrap_or(JsonValue::Null),
        }
    }

    fn bad_key(&self, expected: &str) -> DocumentError {
        DocumentError::from(ChordError::invalid(
            InvalidReason::Args,
            format!("{}: {expected}", self.key_what),
            None,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::contracts::host_kind::HostKind;
    use crate::contracts::schema::{num, obj, str as schema_str};
    use crate::delta::Seg;
    use crate::documents::definition::{StateOptions, define_state};
    use crate::documents::documents::Documents;
    use crate::documents::fence::SealToken;
    use crate::documents::handles::Handle;
    use crate::documents::slot::Slot;

    fn notes() -> Rc<StateDefinition> {
        define_state(
            "notes",
            StateOptions::new(obj([("text", schema_str())]), 1, || {
                JsonValue::object([(Rc::from("text"), JsonValue::string(""))])
            })
            .keyed(),
        )
        .expect("declared")
    }

    #[test]
    fn a_string_key_and_an_address_key_round_trip_and_a_bad_key_is_invalid_args() {
        let kind =
            HostKind::declare("session", vec![("id".to_string(), schema_str())]).expect("kind");
        let by_address = define_state(
            "sessions",
            StateOptions::new(obj([("n", num())]), 1, || {
                JsonValue::object([(Rc::from("n"), JsonValue::number(0.0))])
            })
            .keyed_by(kind.clone()),
        )
        .expect("declared");
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let handle = documents
            .declare(Rc::clone(&by_address), &token)
            .expect("declared");
        assert_eq!(handle.name(), "sessions");
        let address = kind.address(&JsonValue::object([(
            Rc::from("id"),
            JsonValue::string("S1"),
        )]));
        {
            let slot = match documents.slot("sessions").expect("slot") {
                Slot::Keyed(slot) => slot,
                Slot::Singleton(_) => panic!("keyed"),
            };
            // The address's key, and back: `key_of` is the trust boundary, `address_of_key` the
            // reverse the contracts layer already proves.
            assert_eq!(slot.key_of(&address.to_json()).expect("key"), "session|S1");
            assert_eq!(slot.key("session|S1").expect("key"), "session|S1");
            assert_eq!(
                kind.address_of_key("session|S1")
                    .expect("address")
                    .to_json(),
                address.to_json()
            );
            // A string where an address is expected is refused, not coerced.
            let error = slot.key_of(&JsonValue::string("session|S1")).unwrap_err();
            assert_eq!(
                error.message(),
                "sessions: key: expected an address of session"
            );
        }
        // A string-keyed slot refuses a number.
        documents
            .declare(Rc::clone(&notes()), &token)
            .expect("declared");
        let slot = match documents.slot("notes").expect("slot") {
            Slot::Keyed(slot) => slot,
            Slot::Singleton(_) => panic!("keyed"),
        };
        let error = slot.key_of(&JsonValue::number(1.0)).unwrap_err();
        assert_eq!(error.message(), "notes: key: expected a string");
        // A key takes the store's text rules where it is resolved: NUL is refused `invalid/args`.
        assert_eq!(
            slot.key_of(&JsonValue::string("a\0b")).expect("raw"),
            "a\0b"
        );
        let error = slot.resolve_key(&JsonValue::string("a\0b")).unwrap_err();
        assert_eq!(error.code(), Some("invalid"));
        assert_eq!(error.reason(), Some("args"));
        assert_eq!(error.message(), "notes: key: text may not contain NUL");
    }

    #[test]
    fn keys_are_sorted_by_code_point_and_a_watched_key_gets_its_frames() {
        let context = background_context();
        let definition = notes();
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let handle = documents
            .declare(Rc::clone(&definition), &token)
            .expect("declared");
        documents
            .hydrate(&[Rc::clone(&definition)], &context)
            .expect("hydrated");
        let Handle::Keyed(handle) = handle else {
            panic!("keyed");
        };
        documents
            .tx(&token, &context, |tx| {
                for (key, text) in [("b", "B"), ("\u{E000}", "E"), ("\u{1F600}", "A")] {
                    let draft = tx.draft_keyed(&handle, &JsonValue::string(key))?;
                    draft.set(&[Seg::Key("text".to_string())], JsonValue::string(text))?;
                }
                Ok(())
            })
            .expect("tx");
        {
            let slot = match documents.slot("notes").expect("slot") {
                Slot::Keyed(slot) => slot,
                Slot::Singleton(_) => panic!("keyed"),
            };
            assert_eq!(
                slot.keys(&context).expect("keys"),
                vec![
                    "b".to_string(),
                    "\u{E000}".to_string(),
                    "\u{1F600}".to_string()
                ]
            );
        }
        // A watch of a present key follows its document; an absent key has none.
        let watch = handle
            .watch(&mut documents, &JsonValue::string("b"), &context)
            .expect("watch")
            .expect("present");
        assert!(
            handle
                .watch(&mut documents, &JsonValue::string("missing"), &context)
                .expect("watch")
                .is_none()
        );
        let frames = Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = Rc::clone(&frames);
        watch.start(move |call, _context| {
            if let crate::watch::WatchCall::Value {
                value,
                ops,
                retired,
            } = call
            {
                recorded.borrow_mut().push(format!(
                    "{}|{}|{retired}",
                    pi_schema::json::stringify(value),
                    ops.len()
                ));
            }
            Ok(())
        });
        handle
            .change(&mut documents, &JsonValue::string("b"), &context, |draft| {
                draft
                    .set(&[Seg::Key("text".to_string())], JsonValue::string("BB"))
                    .map_err(crate::documents::DocumentError::from)
            })
            .expect("change");
        watch.deliver();
        assert_eq!(
            *frames.borrow(),
            vec!["{\"text\":\"BB\"}|1|false".to_string()]
        );
        // Retiring it is one flagged frame that reads `initial()`.
        handle
            .retire(&mut documents, &JsonValue::string("b"), &context)
            .expect("retire");
        watch.deliver();
        assert_eq!(
            *frames.borrow(),
            vec![
                "{\"text\":\"BB\"}|1|false".to_string(),
                "{\"text\":\"\"}|1|true".to_string()
            ]
        );
        assert!(
            handle
                .get(&mut documents, &JsonValue::string("b"), &context)
                .expect("get")
                .is_none()
        );
    }
}
