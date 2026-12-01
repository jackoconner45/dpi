// Documents for apps and Chord's own layers: definitions, slots, transactions and the address sources
// their values reach watches through.
//
// The original is `src/documents` (14 files, 2,493 lines). This module ports the addressing layer
// (definitions, slots, keyed slots, residency, keys), the batch a commit delivers through, and
// transactions; `docs/STATUS.md` names what is left out and why (the store side of persisted
// documents, jobs' staged changes, table writes, the asynchronous line).
//
// Reading order: [`definition`] (what an app declares), [`slot`]/[`keyed_slot`] (where the trackers
// live), [`documents`]/[`transaction`] (the object's documents and one commit), [`address_source`]
// (the frames a watch sees) and [`handles`] (what the app calls).

pub mod address_source;
pub mod definition;
// The name is the original's (`src/documents/documents.ts`): this module is an object's documents,
// and `documents` keeps that file's name rather than inventing a synonym for it.
#[allow(clippy::module_inception)]
pub mod documents;
pub mod error;
pub mod fence;
pub mod handles;
pub mod key;
pub mod keyed_slot;
pub mod residency;
pub mod slot;
pub mod transaction;

pub use crate::state::batch::Batch;
pub use crate::state::watchable::{Source, Subscriber, WatchHandle, WatchStart};
pub use address_source::AddressSource;
pub use definition::{
    CheckpointInfo, CheckpointWhen, CommitPersistence, KeyedBy, StateDefinition, StateOptions,
    define_state,
};
pub use documents::{Core, Documents, DocumentsState};
pub use error::DocumentError;
pub use fence::SealToken;
pub use handles::{Handle, KeyedHandle, SingletonHandle};
pub use key::{compare_text, stored_text};
pub use keyed_slot::{KeySource, KeyedSlot};
pub use residency::{GRANULE_MS, RETENTION_MS, Residency};
pub use slot::{SingletonSlot, Slot, SlotDefinition};
pub use transaction::{CommitCounts, Transaction};
