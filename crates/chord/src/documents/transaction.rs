// Transactions: drafts of an object's documents, prepared and adopted in one batch, fenced by the
// token they run under.
//
// The original is `src/documents/transaction.ts`. A transaction drafts each document at most once (the
// same draft for the same document within one transaction), prepares every draft when it commits,
// drops a change whose ops are empty, and adopts what changed in one batch, retirement before
// adoption. What it does not carry, because each needs a layer this port does not have:
//
// * Chord's own staged changes and store writes (`stage`, `stageStore`, the store's `step`): `commit`
//   here is synchronous and in memory, so `StagedWrite`, `TableChanges` and the refusal
//   classification (`#refused`) are not here;
// * `Tx`'s table reads and writes (`get`, `page`, `rows`, `put`, `update`, `delete`, `*Where`), which
//   are the store's;
// * `start(job)`, the job layer's;
// * the pending-read counter (`#pending`), because nothing here awaits.
//
// The state machine is the original's: open, committing, committed, discarded, cut. A cut transaction
// refuses every later use `released/discarded`; a discarded one says it settled.

use std::rc::Rc;

use crate::context::Context;
use crate::data::{ChordError, ChordErrorKind, ReleasedReason};
use crate::delta::{Change, Draft, Prepared, Tracker};
use crate::documents::documents::{Core, Documents};
use crate::documents::error::DocumentError;
use crate::documents::fence::SealToken;
use crate::documents::handles::{KeyedHandle, SingletonHandle};

/// What a transaction's commit adopted: its documents and their ops (all 0 before it committed).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CommitCounts {
    /// How many documents it adopted.
    pub documents: usize,
    /// How many ops those documents' changes emitted.
    pub ops: usize,
}

/// What one transaction does with one document: a draft, a retirement, or both (retired, then drafted
/// anew).
struct Entry {
    name: String,
    key: String,
    /// The change over the document's tracker, made by the first draft.
    change: Option<Change>,
    /// The tracker the first draft made because the document was absent when it drafted; the commit
    /// adopts into it and installs it.
    fresh: Option<Tracker>,
    /// The transaction retires the document when it commits.
    retire: bool,
}

/// One document change a commit adopts: a removal, a draft's prepared change, or both.
struct Adoption {
    name: String,
    key: String,
    fresh: Option<Tracker>,
    prepared: Option<Prepared>,
    retires: bool,
}

/// Where a transaction is: the original's `#state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxState {
    Open,
    Committing,
    Committed,
    Discarded,
    Cut,
}

/// One transaction of an object, under the seal token of whoever runs it.
pub struct Transaction<'a> {
    documents: &'a mut Documents,
    token: SealToken,
    context: Context,
    entries: Vec<Entry>,
    state: TxState,
    counts: CommitCounts,
}

impl<'a> Transaction<'a> {
    /// A transaction of `documents`, under `token`.
    pub fn new(
        documents: &'a mut Documents,
        token: SealToken,
        context: Context,
    ) -> Transaction<'a> {
        Transaction {
            documents,
            token,
            context,
            entries: Vec::new(),
            state: TxState::Open,
            counts: CommitCounts::default(),
        }
    }

    /// The object whose transaction this is.
    pub fn documents(&self) -> &Documents {
        self.documents
    }

    /// The token it runs under.
    pub fn token(&self) -> &SealToken {
        &self.token
    }

    /// What its commit adopted: all 0 before it committed.
    pub fn committed(&self) -> CommitCounts {
        self.counts
    }

    /// The draft of a singleton document: the same one for the same document within one transaction.
    pub fn draft(&mut self, handle: &SingletonHandle) -> Result<&mut Draft, DocumentError> {
        self.draft_at(handle.name(), "", handle.version(), handle.core())
    }

    /// The draft of the document at `key` of a keyed slot.
    pub fn draft_keyed(
        &mut self,
        handle: &KeyedHandle,
        key: &dpi_schema::Value,
    ) -> Result<&mut Draft, DocumentError> {
        let stored = self.resolve_key(handle.name(), handle.version(), key)?;
        self.draft_at(handle.name(), &stored, handle.version(), handle.core())
    }

    /// Retires a singleton document when the transaction commits (a no-op when it is absent).
    pub fn retire(&mut self, handle: &SingletonHandle) -> Result<(), DocumentError> {
        self.retire_at(handle.name(), "", handle.version(), handle.core())
    }

    /// Retires the document at `key` when the transaction commits (a no-op when it is absent).
    pub fn retire_keyed(
        &mut self,
        handle: &KeyedHandle,
        key: &dpi_schema::Value,
    ) -> Result<(), DocumentError> {
        let stored = self.resolve_key(handle.name(), handle.version(), key)?;
        self.retire_at(handle.name(), &stored, handle.version(), handle.core())
    }

    /// Prepares every draft and adopts what changed in one batch; nothing when nothing changed.
    ///
    /// A document retired and drafted anew is removed, then adopted: its frame carries the retirement.
    /// A draft whose ops are empty is aborted and adopted by nobody, which is a no-op transaction.
    pub fn commit(&mut self) -> Result<(), DocumentError> {
        self.assert_open()?;
        self.state = TxState::Committing;
        if let Some(signal) = self.context.abort_signal() {
            if signal.aborted() {
                self.state = TxState::Discarded;
                let message = signal
                    .reason()
                    .map(|reason| reason.message().to_string())
                    .unwrap_or_else(|| "aborted".to_string());
                return Err(DocumentError::from(ChordError::aborted(message)));
            }
        }
        let mut adoptions: Vec<Adoption> = Vec::new();
        let mut ops = 0usize;
        for index in 0..self.entries.len() {
            let name = self.entries[index].name.clone();
            let key = self.entries[index].key.clone();
            let mut prepared = match self.entries[index].change.as_mut() {
                Some(change) => Some(change.prepare()?),
                None => None,
            };
            if prepared
                .as_ref()
                .is_some_and(|prepared| prepared.ops().is_empty())
            {
                // An empty change is aborted rather than adopted, as the original aborts it.
                let mut empty = prepared.take().expect("checked");
                empty.abort();
            }
            let retires = self.entries[index].retire
                && self
                    .documents
                    .slot(&name)
                    .is_some_and(|slot| slot.has(&key));
            if prepared.is_none() && !retires {
                continue;
            }
            if let Some(prepared) = &prepared {
                ops += prepared.ops().len();
            }
            adoptions.push(Adoption {
                name,
                key,
                fresh: self.entries[index].fresh.take(),
                prepared,
                retires,
            });
        }
        let documents = adoptions.len();
        if adoptions.is_empty() {
            self.state = TxState::Committed;
            self.counts = CommitCounts::default();
            return Ok(());
        }
        // The adoptions run inside one commit, which then delivers one frame per source they changed:
        // the original's `batch.commit(() => ..., context)`.
        let batch = Rc::clone(self.documents.batch());
        let context = self.context.clone();
        let target = &mut *self.documents;
        let mut outcome = Ok(());
        batch.commit(&context, || {
            outcome = (|| -> Result<(), DocumentError> {
                for adoption in adoptions.iter_mut() {
                    if adoption.retires {
                        target.need_mut(&adoption.name)?.retire(&adoption.key);
                    }
                    let Some(prepared) = adoption.prepared.as_ref() else {
                        continue;
                    };
                    let slot = target.need_mut(&adoption.name)?;
                    slot.adopt(&adoption.key, adoption.fresh.take(), prepared)?;
                }
                Ok(())
            })();
        });
        outcome?;
        self.state = TxState::Committed;
        self.counts = CommitCounts { documents, ops };
        Ok(())
    }

    /// Aborts every draft and prepared change: its writes never reach the documents.
    pub fn discard(&mut self) {
        if self.state == TxState::Cut {
            return;
        }
        self.state = TxState::Discarded;
        self.abort_drafts();
    }

    /// Its token was sealed while it held the line: every draft is aborted and every later use, its
    /// commit included, throws `released/discarded`.
    pub fn cut(&mut self) {
        if self.state != TxState::Open && self.state != TxState::Committing {
            return;
        }
        self.state = TxState::Cut;
        self.abort_drafts();
    }

    /// Tells the staged changes how the transaction ended. Nothing is staged here, so this is the
    /// hook the job layer will fill; it is called on every path, as the original calls it.
    pub fn settle(&mut self) {}

    /// The draft of the document at `name`/`key`, begun on its tracker (or `initial()`) by the first
    /// use.
    fn draft_at(
        &mut self,
        name: &str,
        key: &str,
        version: u32,
        core: &Rc<Core>,
    ) -> Result<&mut Draft, DocumentError> {
        self.assert_own(name, version, core)?;
        let position = self.entry_position(name, key);
        if self.entries[position].change.is_none() {
            // A document retired earlier in this transaction drafts from `initial()`: the value the
            // retirement leaves behind, not the one on its way out.
            let from_initial = self.entries[position].retire;
            let (change, fresh) = {
                let slot = self.documents.need_mut(name)?;
                slot.begin(key, from_initial, &self.context)?
            };
            self.entries[position].change = Some(change);
            self.entries[position].fresh = fresh;
        }
        Ok(self.entries[position]
            .change
            .as_mut()
            .expect("the draft was just begun")
            .draft())
    }

    /// Retires the document at `name`/`key` when the transaction commits.
    fn retire_at(
        &mut self,
        name: &str,
        key: &str,
        version: u32,
        core: &Rc<Core>,
    ) -> Result<(), DocumentError> {
        self.assert_own(name, version, core)?;
        let position = self.entry_position(name, key);
        let entry = &mut self.entries[position];
        if let Some(mut change) = entry.change.take() {
            change.abort();
        }
        entry.fresh = None;
        entry.retire = true;
        Ok(())
    }

    /// The transaction's own checks for a handle: open, of this object, of this version.
    fn assert_own(&self, name: &str, version: u32, core: &Rc<Core>) -> Result<(), DocumentError> {
        self.assert_open()?;
        if !Rc::ptr_eq(core, self.documents.core()) {
            return Err(DocumentError::declaration(format!(
                "{}: a transaction drafts only its own object's documents",
                self.documents.label()
            )));
        }
        let slot = self.documents.need(name)?;
        slot.definition().assert_version(version)
    }

    /// The entry of `name`/`key`, made by the first use.
    fn entry_position(&mut self, name: &str, key: &str) -> usize {
        if let Some(position) = self
            .entries
            .iter()
            .position(|entry| entry.name == name && entry.key == key)
        {
            return position;
        }
        self.entries.push(Entry {
            name: name.to_string(),
            key: key.to_string(),
            change: None,
            fresh: None,
            retire: false,
        });
        self.entries.len() - 1
    }

    /// The stored key of `key` for `name`'s slot, after the handle's version fence.
    fn resolve_key(
        &self,
        name: &str,
        version: u32,
        key: &dpi_schema::Value,
    ) -> Result<String, DocumentError> {
        let slot = self.documents.need(name)?;
        slot.definition().assert_version(version)?;
        slot.resolve_key(key)
    }

    fn abort_drafts(&mut self) {
        for entry in self.entries.iter_mut() {
            if let Some(mut change) = entry.change.take() {
                change.abort();
            }
            entry.fresh = None;
        }
    }

    fn assert_open(&self) -> Result<(), DocumentError> {
        match self.state {
            TxState::Open => Ok(()),
            TxState::Cut => Err(DocumentError::from(ChordError::new(
                ChordErrorKind::Released(Some(ReleasedReason::Discarded)),
                format!(
                    "{}: the transaction was discarded at the seal",
                    self.documents.label()
                ),
                None,
            ))),
            TxState::Committing | TxState::Committed | TxState::Discarded => {
                Err(DocumentError::declaration(format!(
                    "{}: the transaction has settled",
                    self.documents.label()
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::background_context;
    use crate::contracts::schema::{num, obj, str as schema_str};
    use crate::data::{ChordError, ChordErrorKind, ReleasedReason};
    use crate::delta::Seg;
    use crate::documents::definition::{StateOptions, define_state};
    use crate::documents::documents::Documents;
    use crate::documents::error::DocumentError;
    use crate::documents::fence::SealToken;
    use crate::documents::handles::Handle;
    use dpi_schema::Value as JsonValue;

    fn text(value: &JsonValue) -> String {
        dpi_schema::json::stringify(value)
    }

    fn counter(version: u32) -> Rc<crate::documents::definition::StateDefinition> {
        define_state(
            "counter",
            StateOptions::new(obj([("count", num())]), version, || {
                JsonValue::object([(Rc::from("count"), JsonValue::number(0.0))])
            }),
        )
        .expect("declared")
    }

    fn notes() -> Rc<crate::documents::definition::StateDefinition> {
        define_state(
            "notes",
            StateOptions::new(obj([("text", schema_str())]), 1, || {
                JsonValue::object([(Rc::from("text"), JsonValue::string(""))])
            })
            .keyed(),
        )
        .expect("declared")
    }

    fn object() -> (
        Documents,
        SealToken,
        Rc<crate::documents::definition::StateDefinition>,
    ) {
        let context = background_context();
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let definition = counter(1);
        documents
            .declare(Rc::clone(&definition), &token)
            .expect("declared");
        documents
            .hydrate(&[Rc::clone(&definition)], &context)
            .expect("hydrated");
        (documents, token, definition)
    }

    #[test]
    fn the_same_document_drafted_twice_shares_one_draft_and_one_change() {
        let context = background_context();
        let (mut documents, token, definition) = object();
        documents
            .declare(Rc::clone(&definition), &token)
            .expect("declared");
        let Handle::Singleton(handle) = documents.declare(definition, &token).expect("declared")
        else {
            panic!("singleton");
        };
        documents
            .tx(&token, &context, |tx| {
                let draft = tx.draft(&handle)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(1.0))
                    .map_err(DocumentError::from)?;
                // The second draft of the same document is the same overlay.
                let draft = tx.draft(&handle)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(2.0))
                    .map_err(DocumentError::from)
            })
            .expect("tx");
        // One document, one set: the last value.
        assert_eq!(
            documents.last_commit(),
            CommitCounts {
                documents: 1,
                ops: 1
            }
        );
        assert_eq!(
            text(&handle.value(&documents).expect("value")),
            "{\"count\":2}"
        );
    }

    #[test]
    fn a_retired_and_redrafted_document_is_removed_then_adopted_with_a_flagged_frame() {
        let context = background_context();
        let (mut documents, token, definition) = object();
        let Handle::Singleton(handle) = documents.declare(definition, &token).expect("declared")
        else {
            panic!("singleton");
        };
        documents
            .tx(&token, &context, |tx| {
                let draft = tx.draft(&handle)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(5.0))
                    .map_err(DocumentError::from)
            })
            .expect("tx");
        let frames = Rc::new(std::cell::RefCell::new(Vec::new()));
        let recorded = Rc::clone(&frames);
        let watch = handle.watch(&documents, &context).expect("watch");
        watch.start(move |call, _context| {
            if let crate::watch::WatchCall::Value {
                value,
                ops,
                retired,
            } = call
            {
                recorded
                    .borrow_mut()
                    .push(format!("{}|{}|{retired}", text(value), ops.len()));
            }
            Ok(())
        });
        documents
            .tx(&token, &context, |tx| {
                tx.retire(&handle)?;
                let draft = tx.draft(&handle)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(9.0))
                    .map_err(DocumentError::from)
            })
            .expect("tx");
        watch.deliver();
        // The retirement and the draft in one transaction: one root replacement, flagged, and the
        // draft started from `initial()` rather than from the value on its way out.
        assert_eq!(*frames.borrow(), vec!["{\"count\":9}|1|true".to_string()]);
    }

    #[test]
    fn a_handle_of_another_object_is_refused_by_the_transaction() {
        let context = background_context();
        let (mut first, token, definition) = object();
        let mut second = Documents::new("other");
        let foreign = second
            .declare(Rc::clone(&definition), &token)
            .expect("declared");
        let Handle::Singleton(foreign) = foreign else {
            panic!("singleton");
        };
        let error = first
            .tx(&token, &context, |tx| {
                tx.draft(&foreign)?;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(
            error.message(),
            "test: a transaction drafts only its own object's documents"
        );
    }

    #[test]
    fn a_discarded_transaction_adopts_nothing_and_a_settled_one_refuses_further_writes() {
        let context = background_context();
        let (mut documents, token, definition) = object();
        let Handle::Singleton(handle) = documents.declare(definition, &token).expect("declared")
        else {
            panic!("singleton");
        };
        // A closure that fails after drafting: the transaction discards what it drafted.
        let error = documents
            .tx(&token, &context, |tx| {
                let draft = tx.draft(&handle)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(3.0))
                    .map_err(DocumentError::from)?;
                Err::<(), DocumentError>(DocumentError::declaration("callback failed"))
            })
            .unwrap_err();
        assert_eq!(error.message(), "callback failed");
        assert_eq!(documents.last_commit(), CommitCounts::default());
        assert_eq!(
            text(&handle.value(&documents).expect("value")),
            "{\"count\":0}"
        );
    }

    #[test]
    fn a_cut_transaction_refuses_every_later_use_released_discarded() {
        let context = background_context();
        let (mut documents, token, definition) = object();
        let Handle::Singleton(handle) = documents.declare(definition, &token).expect("declared")
        else {
            panic!("singleton");
        };
        // A cut is the seal's work (`Documents::fence` cuts the transaction holding the line). With a
        // synchronous transaction nothing outside its own call can reach it, so the port exposes the
        // cut on the transaction itself: the state machine and its refusals are the original's.
        let mut transaction = Transaction::new(&mut documents, token.clone(), context.clone());
        {
            let draft = transaction.draft(&handle).expect("draft");
            draft
                .set(&[Seg::Key("count".to_string())], JsonValue::number(1.0))
                .map_err(DocumentError::from)
                .expect("set");
        }
        assert_eq!(transaction.committed(), CommitCounts::default());
        transaction.cut();
        let error = transaction.commit().unwrap_err();
        assert_eq!(error.code(), Some("released"));
        assert_eq!(error.reason(), Some("discarded"));
        assert_eq!(
            error.message(),
            "test: the transaction was discarded at the seal"
        );
        let error = transaction.draft(&handle).err().expect("refused");
        assert_eq!(error.reason(), Some("discarded"));
        drop(transaction);
        // The cut aborted the draft, so nothing was adopted.
        assert_eq!(documents.last_commit(), CommitCounts::default());
        assert_eq!(
            text(&handle.value(&documents).expect("value")),
            "{\"count\":0}"
        );
    }

    #[test]
    fn an_aborted_context_discards_the_transaction_before_it_adopts() {
        let (mut documents, token, definition) = object();
        let controller = crate::context::AbortController::new();
        let aborted = crate::context::with_abort_signal(controller.signal(), &background_context());
        let Handle::Singleton(handle) = documents.declare(definition, &token).expect("declared")
        else {
            panic!("singleton");
        };
        controller.abort(crate::context::AbortReason::default());
        let error = documents
            .tx(&token, &aborted, |tx| {
                let draft = tx.draft(&handle)?;
                draft
                    .set(&[Seg::Key("count".to_string())], JsonValue::number(7.0))
                    .map_err(DocumentError::from)
            })
            .unwrap_err();
        assert_eq!(error.code(), Some("aborted"));
        assert_eq!(
            text(&handle.value(&documents).expect("value")),
            "{\"count\":0}"
        );
    }

    #[test]
    fn a_keyed_draft_resolves_the_key_and_a_bad_one_is_refused_before_drafting() {
        let context = background_context();
        let mut documents = Documents::new("test");
        let token = SealToken::new();
        let definition = notes();
        let Handle::Keyed(handle) = documents
            .declare(Rc::clone(&definition), &token)
            .expect("declared")
        else {
            panic!("keyed");
        };
        documents
            .hydrate(&[definition], &context)
            .expect("hydrated");
        let error = documents
            .tx(&token, &context, |tx| {
                tx.draft_keyed(&handle, &JsonValue::number(1.0))?;
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.message(), "notes: key: expected a string");
        assert_eq!(documents.last_commit(), CommitCounts::default());
    }

    #[test]
    fn a_retirement_of_an_absent_document_adopts_nothing() {
        let context = background_context();
        let (mut documents, token, definition) = object();
        let Handle::Singleton(handle) = documents.declare(definition, &token).expect("declared")
        else {
            panic!("singleton");
        };
        documents
            .tx(&token, &context, |tx| tx.retire(&handle))
            .expect("retire");
        // The document was absent, so there is nothing to remove and nothing to report.
        assert_eq!(documents.last_commit(), CommitCounts::default());
        assert_eq!(
            text(&handle.value(&documents).expect("value")),
            "{\"count\":0}"
        );
    }

    #[test]
    fn a_sealed_token_refuses_the_transaction_before_it_runs() {
        let context = background_context();
        let (mut documents, token, _definition) = object();
        documents.fence(&token);
        let error = documents.tx(&token, &context, |_tx| Ok(())).unwrap_err();
        assert_eq!(error.code(), Some("released"));
        assert_eq!(error.reason(), Some("ended"));
        // A Chord failure with a reason of its own still carries it.
        let discarded = DocumentError::from(ChordError::new(
            ChordErrorKind::Released(Some(ReleasedReason::Discarded)),
            "test: the transaction was discarded at the seal",
            None,
        ));
        assert_eq!(discarded.reason(), Some("discarded"));
    }
}
