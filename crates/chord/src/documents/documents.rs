// An object's documents: its slots across attempts, its line, the seal fence over the transaction, the
// activation's hydration and the residency of keyed documents.
//
// The original is `src/documents/documents.ts`. What it ports is the object's own state: one slot per
// declared name, kept across attempts; the seal token each attempt hands its handles; a transaction
// that drafts, prepares and adopts in one batch; and the frames a commit delivers. What it does not
// port, because each needs a layer that is not here:
//
// * the store side of persisted documents (`load`, `onLine`'s store jobs, `Persistence`);
// * Chord's own staged changes (job runs) and table writes, which `Transaction` carries in the
//   original and which need `src/jobs` and `src/store`;
// * `fail`/`report` (a live object failing `broken`, a cancelled transaction reported to the host's
//   `onError`): there is no host yet;
// * the line's queue. The original's `Line` serializes asynchronous holders; a transaction here is
//   synchronous, so a second one cannot interleave and a call from inside a commit is refused
//   `invalid/reentrant` by the batch instead of being queued;
// * `settled()`: nothing can be in flight when `tx` returns.
//
// One further divergence: the batch is per `Documents`, where the original's is per host. A host-wide
// batch arrives with the host slice; nothing in this layer can tell the difference, because a batch's
// only observable effect is the frames one commit delivers.

use std::cell::Cell;
use std::rc::Rc;

use crate::context::Context;
use crate::data::{ChordError, ChordErrorKind, ReleasedReason};
use crate::documents::batch::Batch;
use crate::documents::definition::StateDefinition;
use crate::documents::error::DocumentError;
use crate::documents::fence::SealToken;
use crate::documents::handles::{Handle, KeyedHandle, SingletonHandle};
use crate::documents::keyed_slot::KeyedSlot;
use crate::documents::slot::{SingletonSlot, Slot};
use crate::documents::transaction::Transaction;

/// Where an object's documents are in their life: open, ending (`sealed`: readable, no new work) and
/// gone (`ended`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentsState {
    /// Transactions and watches are taken.
    Open,
    /// The object is ending: its documents stay readable, its transactions are refused.
    Sealed,
    /// The object ended: every use is refused `released`.
    Ended,
}

/// What every slot of one object shares: its name in errors, its state and its batch.
///
/// The original's `DocumentsOwner` without the parts a host provides (`store`, `fail`, `report`,
/// `telemetry`), which are listed in the module header as not ported.
pub struct Core {
    label: String,
    state: Cell<DocumentsState>,
    batch: Rc<Batch>,
}

impl Core {
    /// The object's name in errors.
    pub fn label(&self) -> &str {
        &self.label
    }

    /// Where the object's documents are in their life.
    pub fn state(&self) -> DocumentsState {
        self.state.get()
    }

    /// The batch every slot of this object delivers through.
    pub fn batch(&self) -> Rc<Batch> {
        Rc::clone(&self.batch)
    }

    /// Throws `released/ended` once the object ended.
    pub fn assert_live(&self) -> Result<(), DocumentError> {
        if self.state.get() == DocumentsState::Ended {
            return Err(DocumentError::from(self.released()));
        }
        Ok(())
    }

    /// The `released/ended` error of this object's documents.
    pub fn released(&self) -> ChordError {
        ChordError::new(
            ChordErrorKind::Released(Some(ReleasedReason::Ended)),
            format!("{}: ended", self.label),
            None,
        )
    }
}

/// The documents of one object, from its first activation to its end: one slot per declared name, kept
/// across attempts, and the line.
///
/// Each attempt declares its handles under its own seal token; the object's own token ([`Documents::own`])
/// is sealed with the object.
pub struct Documents {
    core: Rc<Core>,
    batch: Rc<Batch>,
    slots: Vec<Slot>,
    /// Slots an attempt stopped declaring, kept so a handle of that attempt still reads `initial()`
    /// (the original's handle keeps its slot object alive when the map entry goes).
    dropped: Vec<Slot>,
    own: SealToken,
    /// The counts of the last commit. The original reads them off the transaction inside
    /// `#recordCommit`; a port with no telemetry span exposes them here instead.
    last_commit: Cell<crate::documents::transaction::CommitCounts>,
}

impl Documents {
    /// An object's documents, named `label` in errors.
    pub fn new(label: impl Into<String>) -> Documents {
        let batch = Rc::new(Batch::new());
        let core = Rc::new(Core {
            label: label.into(),
            state: Cell::new(DocumentsState::Open),
            batch: Rc::clone(&batch),
        });
        Documents {
            core,
            batch,
            slots: Vec::new(),
            dropped: Vec::new(),
            own: SealToken::new(),
            last_commit: Cell::new(crate::documents::transaction::CommitCounts::default()),
        }
    }

    /// The object's name in errors.
    pub fn label(&self) -> &str {
        self.core.label()
    }

    /// The object's shared core: its name, state and batch.
    pub fn core(&self) -> &Rc<Core> {
        &self.core
    }

    /// The batch commits deliver through.
    pub fn batch(&self) -> &Rc<Batch> {
        &self.batch
    }

    /// The token of the object's own transactions: sealed with the object ([`Documents::seal`]).
    pub fn own(&self) -> &SealToken {
        &self.own
    }

    /// The counts of the last commit this object ran: its documents and their ops.
    pub fn last_commit(&self) -> crate::documents::transaction::CommitCounts {
        self.last_commit.get()
    }

    /// The revision of the document at `name`/`key`, `None` while it is absent.
    pub fn revision(&self, name: &str, key: &str) -> Option<u64> {
        self.slot(name).and_then(|slot| slot.revision(key))
    }

    /// The slot of the document named `name`, if any attempt declared it.
    pub fn slot(&self, name: &str) -> Option<&Slot> {
        self.slots.iter().find(|slot| slot.name() == name)
    }

    /// The slot of the document named `name`; refused when nothing declared it.
    pub fn need(&self, name: &str) -> Result<&Slot, DocumentError> {
        self.slot(name)
            .or_else(|| self.dropped.iter().find(|slot| slot.name() == name))
            .ok_or_else(|| self.unknown(name))
    }

    /// The slot of the document named `name`, mutable; refused when nothing declared it.
    pub(crate) fn need_mut(&mut self, name: &str) -> Result<&mut Slot, DocumentError> {
        let label = self.core.label().to_string();
        self.slots
            .iter_mut()
            .find(|slot| slot.name() == name)
            .ok_or_else(|| {
                DocumentError::declaration(format!(
                    "{label}: no document named {} was declared",
                    pi_schema::json::stringify(&pi_schema::Value::string(name))
                ))
            })
    }

    /// A singleton slot after its handle's version fence.
    pub fn singleton(&self, name: &str, version: u32) -> Result<&SingletonSlot, DocumentError> {
        let slot = self.need(name)?;
        slot.definition().assert_version(version)?;
        match slot {
            Slot::Singleton(slot) => Ok(slot),
            Slot::Keyed(_) => Err(self.wrong_shape(name, "singleton")),
        }
    }

    /// A keyed slot after its handle's version fence.
    pub fn keyed(&self, name: &str, version: u32) -> Result<&KeyedSlot, DocumentError> {
        let slot = self.need(name)?;
        slot.definition().assert_version(version)?;
        match slot {
            Slot::Keyed(slot) => Ok(slot),
            Slot::Singleton(_) => Err(self.wrong_shape(name, "keyed")),
        }
    }

    /// A keyed slot, mutable: a read of a document that needs migrating writes the slot.
    pub fn keyed_mut(&mut self, name: &str, version: u32) -> Result<&mut KeyedSlot, DocumentError> {
        {
            let slot = self.need(name)?;
            slot.definition().assert_version(version)?;
        }
        let wrong = self.wrong_shape(name, "keyed");
        match self.need_mut(name)? {
            Slot::Keyed(slot) => Ok(slot),
            Slot::Singleton(_) => Err(wrong),
        }
    }

    /// A handle to `definition`'s slot for an attempt sealed by `token`: the slot made by the first
    /// declaration of its name, checked against the values for later ones.
    ///
    /// A persisted definition is refused: the store layer is not ported.
    pub fn declare(
        &mut self,
        definition: Rc<StateDefinition>,
        token: &SealToken,
    ) -> Result<Handle, DocumentError> {
        if let Some(slot) = self.slot(definition.name()) {
            slot.definition().check(&definition)?;
        } else {
            if definition.persist() {
                return Err(DocumentError::declaration(format!(
                    "{}: a persisted document needs the store layer, which is not ported",
                    definition.name()
                )));
            }
            let slot = if definition.keyed() {
                Slot::Keyed(KeyedSlot::new(
                    Rc::clone(&self.core),
                    Rc::clone(&definition),
                    false,
                ))
            } else {
                Slot::Singleton(SingletonSlot::new(
                    Rc::clone(&self.core),
                    Rc::clone(&definition),
                    Rc::clone(&self.batch),
                ))
            };
            self.slots.push(slot);
        }
        let version = definition.version();
        let handle = if definition.keyed() {
            Handle::Keyed(KeyedHandle::new(
                Rc::clone(&self.core),
                definition.name(),
                token.clone(),
                version,
            ))
        } else {
            Handle::Singleton(SingletonHandle::new(
                Rc::clone(&self.core),
                definition.name(),
                token.clone(),
                version,
            ))
        };
        Ok(handle)
    }

    /// Checks a declaration as [`Documents::declare`] would, changing nothing.
    pub fn check(&self, definition: &StateDefinition) -> Result<(), DocumentError> {
        match self.slot(definition.name()) {
            Some(slot) => slot.definition().check(definition),
            None => Ok(()),
        }
    }

    /// Takes an attempt's declarations once its factory returned: the slots it no longer declares are
    /// dropped (their watches end), every declared one is hydrated (`initial()`, migrations).
    ///
    /// A value a migration changed reaches watches as a root replacement once every slot is hydrated,
    /// as the original's `batch.commit(() => this.replaced())` does.
    pub fn hydrate(
        &mut self,
        declared: &[Rc<StateDefinition>],
        context: &Context,
    ) -> Result<(), DocumentError> {
        let mut index = 0;
        while index < self.slots.len() {
            if declared
                .iter()
                .any(|definition| definition.name() == self.slots[index].name())
            {
                index += 1;
            } else {
                let mut dropped = self.slots.remove(index);
                dropped.drop_documents();
                self.dropped.push(dropped);
            }
        }
        for definition in declared {
            let slot = self.need_mut(definition.name())?;
            slot.hydrate(Rc::clone(definition), context)?;
        }
        // A migration replaced a value: its frame is a root replacement, delivered like a commit's.
        self.deliver_changes(context);
        Ok(())
    }

    /// Runs `run` as one transaction under `token` and commits what it drafted: a throw, an abort of
    /// `context`, the token's seal or the object's end discards everything.
    ///
    /// The original's `tx` is asynchronous because the line and the store's step are; here it is a
    /// synchronous call, which is the same sequence of steps without a queue in between.
    pub fn tx<R>(
        &mut self,
        token: &SealToken,
        context: &Context,
        run: impl FnOnce(&mut Transaction<'_>) -> Result<R, DocumentError>,
    ) -> Result<R, DocumentError> {
        self.batch.assert_outside("tx")?;
        self.assert_admitted(token)?;
        self.last_commit
            .set(crate::documents::transaction::CommitCounts::default());
        let mut transaction = Transaction::new(self, token.clone(), context.clone());
        let value = match run(&mut transaction) {
            Ok(value) => value,
            Err(error) => {
                transaction.discard();
                return Err(error);
            }
        };
        if let Err(error) = transaction.commit() {
            transaction.discard();
            return Err(error);
        }
        transaction.settle();
        let counts = transaction.committed();
        drop(transaction);
        self.last_commit.set(counts);
        Ok(value)
    }

    /// Seals `token`: its transactions are refused from now on.
    ///
    /// The original also cuts the transaction holding the line. A synchronous transaction cannot be
    /// reached from outside its own call, so the seal is observed where it can be: at each entry point
    /// ([`Documents::assert_admitted`]) and inside [`Transaction::commit`].
    pub fn fence(&mut self, token: &SealToken) {
        token.seal();
    }

    /// Throws `released/ended` once the object ended.
    pub fn assert_live(&self) -> Result<(), DocumentError> {
        self.core.assert_live()
    }

    /// Throws `released` once `token` is sealed or the object is ending: no new work takes the line.
    pub fn assert_admitted(&self, token: &SealToken) -> Result<(), DocumentError> {
        if token.sealed() || self.core.state() != DocumentsState::Open {
            return Err(DocumentError::from(self.released()));
        }
        Ok(())
    }

    /// The object is ending: every transaction is refused, its own token sealed; documents stay
    /// readable.
    pub fn seal(&mut self) {
        if self.core.state() != DocumentsState::Open {
            return;
        }
        self.core.state.set(DocumentsState::Sealed);
        self.own.seal();
    }

    /// The persisted keyed slots keyed by addresses of host kind `kind`: the documents of this object
    /// belonging to such hosts.
    pub fn host_slots(&self, kind: &str) -> Vec<&KeyedSlot> {
        self.slots
            .iter()
            .filter_map(|slot| match slot {
                Slot::Keyed(slot)
                    if slot.persisted()
                        && slot
                            .definition()
                            .current()
                            .host()
                            .is_some_and(|host| host.kind == kind) =>
                {
                    Some(slot)
                }
                _ => None,
            })
            .collect()
    }

    /// Drops every document; watches end `ended`, and every later use throws `released`.
    pub fn end(&mut self) {
        self.core.state.set(DocumentsState::Ended);
        // The slots stay reachable: a handle the app still holds reads its document, and the read is
        // refused `released/ended` rather than "no such document" (the original's handle keeps the slot
        // object itself). Their trackers and watches are gone.
        let mut gone: Vec<Slot> = self.slots.drain(..).chain(self.dropped.drain(..)).collect();
        for slot in gone.iter_mut() {
            slot.drop_documents();
        }
        self.dropped = gone;
        self.batch.clear();
    }

    /// The `released/ended` error of this object's documents.
    pub fn released(&self) -> ChordError {
        self.core.released()
    }

    /// Delivers one frame per address the last commit changed, in the order they first changed.
    ///
    /// The original's `Batch.commit` does this right after the adoptions; the transaction calls it
    /// before it returns.
    pub(crate) fn deliver_changes(&mut self, context: &Context) {
        for address in self.batch.take_changed() {
            if let Some(slot) = self
                .slots
                .iter_mut()
                .find(|slot| slot.name() == address.name)
            {
                slot.deliver(&address.key, context);
            }
        }
    }

    fn unknown(&self, name: &str) -> DocumentError {
        DocumentError::declaration(format!(
            "{}: no document named {} was declared",
            self.core.label(),
            pi_schema::json::stringify(&pi_schema::Value::string(name))
        ))
    }

    fn wrong_shape(&self, name: &str, expected: &str) -> DocumentError {
        DocumentError::declaration(format!(
            "{}: {name} is not a {expected} document",
            self.core.label()
        ))
    }
}

impl std::fmt::Debug for Documents {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Documents")
            .field("label", &self.core.label())
            .field("state", &self.core.state())
            .field(
                "slots",
                &self.slots.iter().map(Slot::name).collect::<Vec<_>>(),
            )
            .finish()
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
    use crate::documents::transaction::CommitCounts;
    use crate::watch::WatchCall;
    use pi_schema::Value as JsonValue;
    use std::cell::RefCell;

    fn counter_def(version: u32) -> Rc<StateDefinition> {
        define_state(
            "counter",
            StateOptions::new(obj([("count", num())]), version, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            }),
        )
        .expect("declared")
    }

    fn notes_def() -> Rc<StateDefinition> {
        define_state(
            "notes",
            StateOptions::new(obj([("text", schema_str())]), 1, || {
                JsonValue::object([(Rc::from("text"), JsonValue::string(""))])
            })
            .keyed(),
        )
        .expect("declared")
    }

    fn text(value: &JsonValue) -> String {
        pi_schema::json::stringify(value)
    }

    /// An object with `counter` and `notes` declared and hydrated.
    fn object() -> (Documents, SealToken, SingletonHandle, KeyedHandle) {
        let context = background_context();
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let counter_handle = documents.declare(counter_def(1), &token).expect("declared");
        let notes_handle = documents.declare(notes_def(), &token).expect("declared");
        documents
            .hydrate(&[counter_def(1), notes_def()], &context)
            .expect("hydrated");
        match (counter_handle, notes_handle) {
            (Handle::Singleton(counter), Handle::Keyed(notes)) => {
                (documents, token, counter, notes)
            }
            _ => panic!("a singleton and a keyed handle"),
        }
    }

    #[test]
    fn a_write_through_a_handle_commits_and_a_noop_transaction_commits_nothing() {
        let context = background_context();
        let (mut documents, token, counter, _) = object();
        counter
            .change(&mut documents, &context, |draft| {
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(4.0))
                    .map_err(DocumentError::from)
            })
            .expect("change");
        assert_eq!(
            text(&counter.value(&documents).expect("value")),
            "{\"count\":4}"
        );
        assert_eq!(
            documents.last_commit(),
            CommitCounts {
                documents: 1,
                ops: 1
            }
        );
        // A write back to the base value emits no ops: nothing is adopted and the counts reset.
        documents
            .tx(&token, &context, |tx| {
                let draft = tx.draft(&counter)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(4.0))
                    .map_err(DocumentError::from)
            })
            .expect("noop");
        assert_eq!(documents.last_commit(), CommitCounts::default());
        assert_eq!(
            text(&counter.value(&documents).expect("value")),
            "{\"count\":4}"
        );
    }

    #[test]
    fn a_commit_delivers_one_frame_per_watched_address_and_counts_both_documents() {
        let context = background_context();
        let (mut documents, token, counter, notes) = object();
        let seen = Rc::new(RefCell::new(Vec::new()));
        let recorded = Rc::clone(&seen);
        let watch = counter.watch(&documents, &context).expect("watch");
        watch.start(move |call, _context| {
            if let WatchCall::Value { value, ops, .. } = call {
                recorded.borrow_mut().push(format!(
                    "{}:{}",
                    pi_schema::json::stringify(value),
                    ops.len()
                ));
            }
            Ok(())
        });
        documents
            .tx(&token, &context, |tx| {
                let key = JsonValue::string("k");
                let draft = tx.draft_keyed(&notes, &key)?;
                draft
                    .set(&[Seg::Key("text".to_string())], JsonValue::string("hi"))
                    .map_err(DocumentError::from)?;
                let draft = tx.draft(&counter)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(1.0))
                    .map_err(DocumentError::from)
            })
            .expect("tx");
        assert_eq!(
            documents.last_commit(),
            CommitCounts {
                documents: 2,
                ops: 2
            }
        );
        watch.deliver();
        assert_eq!(*seen.borrow(), vec!["{\"count\":1}:1".to_string()]);
    }

    #[test]
    fn a_newer_declaration_is_accepted_but_an_older_handle_is_released() {
        let context = background_context();
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let old = documents.declare(counter_def(1), &token).expect("declared");
        documents
            .hydrate(&[counter_def(1)], &context)
            .expect("hydrated");
        let newer = define_state(
            "counter",
            StateOptions::new(obj([("count", num())]), 2, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            })
            .migrate(|_old, _from, _context| {
                Ok(JsonValue::object([(
                    Rc::from("count"),
                    JsonValue::number(0.0),
                )]))
            }),
        )
        .expect("declared");
        documents.declare(newer.clone(), &token).expect("declared");
        documents.hydrate(&[newer], &context).expect("hydrated");
        let Handle::Singleton(old) = old else {
            panic!("singleton");
        };
        let error = old.value(&documents).unwrap_err();
        assert_eq!(error.code(), Some("released"));
        assert_eq!(error.reason(), Some("version"));
    }

    #[test]
    fn a_persisted_definition_is_refused_without_the_store_layer() {
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let persisted = define_state(
            "stored",
            StateOptions::new(obj([("n", num())]), 1, || {
                JsonValue::object([(Rc::from("n"), JsonValue::number(0.0))])
            })
            .persist(Box::new(|_value, _ops, _info| false)),
        )
        .expect("declared");
        let error = documents.declare(persisted, &token).unwrap_err();
        assert_eq!(error.code(), None);
        assert!(error.message().contains("store layer"), "{error}");
        assert!(documents.slot("stored").is_none());
    }

    #[test]
    fn an_address_keyed_handle_takes_an_address_and_refuses_a_string() {
        let kind =
            HostKind::declare("session", vec![("id".to_string(), schema_str())]).expect("kind");
        let definition = define_state(
            "sessions",
            StateOptions::new(obj([("n", num())]), 1, || {
                JsonValue::object([(Rc::from("n"), JsonValue::number(0.0))])
            })
            .keyed_by(kind.clone()),
        )
        .expect("declared");
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let Handle::Keyed(handle) = documents.declare(definition, &token).expect("declared") else {
            panic!("keyed");
        };
        let address = kind.address(&JsonValue::object([(
            Rc::from("id"),
            JsonValue::string("S1"),
        )]));
        assert_eq!(
            handle.key_of(&documents, &address.to_json()).expect("key"),
            "session|S1"
        );
        let error = handle
            .key_of(&documents, &JsonValue::string("S1"))
            .unwrap_err();
        assert_eq!(error.code(), Some("invalid"));
        assert_eq!(
            error.message(),
            "sessions: key: expected an address of session"
        );
    }

    #[test]
    fn ending_an_object_refuses_every_use_and_ends_its_watches() {
        let context = background_context();
        let (mut documents, token, counter, _) = object();
        let watch = counter.watch(&documents, &context).expect("watch");
        watch.start(|_call, _context| Ok(()));
        documents.end();
        assert_eq!(documents.core().state(), DocumentsState::Ended);
        // The slot ended the watch.
        assert_eq!(watch.end().map(|end| end.kind()), Some("ended"));
        let error = counter.value(&documents).unwrap_err();
        assert_eq!(error.code(), Some("released"));
        assert_eq!(error.reason(), Some("ended"));
        let error = documents.tx(&token, &context, |_tx| Ok(())).unwrap_err();
        assert_eq!(error.code(), Some("released"));
        // The slot is still reachable by name: a handle the app holds reads "ended", not "no such
        // document".
        assert!(documents.need("counter").is_ok());
        // Nothing is listed for delivery any more.
        assert!(documents.last_commit() == CommitCounts::default());
    }
}
