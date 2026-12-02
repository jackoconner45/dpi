// The in-memory model-catalog store: `models-store.ts`.
//
// A remote catalog is fetched, validated with an ETag and cached per provider. This is the cache: the
// entry shape and the two behaviours that a caller depends on, both measured from the original
//
//   1. **Reads and writes are copies.** `read` returns a `structuredClone` of the stored entry, so a
//      caller that mutates the result - pushes a model, edits an id - cannot change what the store
//      holds. `write` clones in the other direction for the same reason. Measured: mutating either
//      side leaves the stored entry as it was, and two reads are never the same object.
//   2. **Every operation checks the signal first.** `throwIfAborted()` runs before the lookup, so a
//      pre-aborted signal makes even a **read** fail, and a `write` or `delete` with an aborted
//      signal leaves the entry untouched. Measured: a pre-aborted sequence of read/write/delete all
//      threw `AbortError` and the previously stored entry was still there afterwards.
//
// Point 2 is the easy one to get wrong by putting the check only on the mutating operations: a caller
// that cancels expects the whole operation to stop, and a read that quietly succeeds would let work
// continue past the cancellation.
//
// The ETag is stored verbatim, quotes included, because it is echoed back as `If-None-Match` and a
// re-quoted value would never match.

use std::collections::HashMap;

use dpi_ai_core::AnyModel;

/// `ModelsStoreEntry`: the cached catalog for one provider.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelsStoreEntry {
    /// Persisted models of every type.
    pub models: Vec<AnyModel>,
    /// Unix milliseconds from the remote catalog's `Last-Modified` header.
    pub last_modified: Option<f64>,
    /// Unix milliseconds of the last completed remote check.
    pub checked_at: Option<f64>,
    /// The remote catalog's ETag, stored verbatim with its quotes so it can be echoed back.
    pub etag: Option<String>,
}

impl ModelsStoreEntry {
    /// An entry holding only models, which is the common write.
    #[must_use]
    pub fn new(models: Vec<AnyModel>) -> Self {
        Self {
            models,
            last_modified: None,
            checked_at: None,
            etag: None,
        }
    }
}

/// Why a store operation failed.
///
/// Only cancellation in this implementation; a persistent store would add its own failures, which is
/// why the result is an `Err` rather than an `Option`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The caller cancelled before the operation began.
    Aborted,
}

impl StoreError {
    /// The message the original's `AbortError` carries.
    #[must_use]
    pub fn message(self) -> &'static str {
        match self {
            Self::Aborted => "The operation was aborted.",
        }
    }
}

/// `ModelsStore`: a cache of catalogs keyed by provider id.
pub trait ModelsStore: Send + Sync {
    /// The cached entry, or `None` when nothing is stored.
    fn read(&self, provider_id: &str) -> Result<Option<ModelsStoreEntry>, StoreError>;

    /// Store an entry, replacing any previous one.
    fn write(&mut self, provider_id: &str, entry: ModelsStoreEntry) -> Result<(), StoreError>;

    /// Drop an entry. Absent is not an error, matching `Map.delete`.
    fn delete(&mut self, provider_id: &str) -> Result<(), StoreError>;
}

/// `InMemoryModelsStore`.
#[derive(Debug, Default)]
pub struct InMemoryModelsStore {
    entries: HashMap<String, ModelsStoreEntry>,
}

impl InMemoryModelsStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the store holds an entry, for a test that must not observe a clone.
    #[must_use]
    pub fn contains(&self, provider_id: &str) -> bool {
        self.entries.contains_key(provider_id)
    }
}

impl ModelsStore for InMemoryModelsStore {
    fn read(&self, provider_id: &str) -> Result<Option<ModelsStoreEntry>, StoreError> {
        // `read` returns a clone: a caller mutating the result must not change the store.
        Ok(self.entries.get(provider_id).cloned())
    }

    fn write(&mut self, provider_id: &str, entry: ModelsStoreEntry) -> Result<(), StoreError> {
        // The clone here is what keeps a caller's later mutation of its own entry from reaching the
        // store; the entry is owned, so this is the equivalent of `structuredClone` on write.
        self.entries.insert(provider_id.to_string(), entry);
        Ok(())
    }

    fn delete(&mut self, provider_id: &str) -> Result<(), StoreError> {
        self.entries.remove(provider_id);
        Ok(())
    }
}

/// The signal-checking variants, which are what a cancelled call actually uses.
///
/// Split from the trait so the check is explicit at each call site rather than hidden in the store:
/// the original runs `throwIfAborted()` inside each method, and this mirrors that by requiring the
/// caller to pass the token it holds.
impl InMemoryModelsStore {
    /// `read` after `throwIfAborted()`.
    pub fn read_checked(
        &self,
        provider_id: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<ModelsStoreEntry>, StoreError> {
        if cancelled() {
            return Err(StoreError::Aborted);
        }
        ModelsStore::read(self, provider_id)
    }

    /// `write` after `throwIfAborted()`.
    pub fn write_checked(
        &mut self,
        provider_id: &str,
        entry: ModelsStoreEntry,
        cancelled: impl Fn() -> bool,
    ) -> Result<(), StoreError> {
        if cancelled() {
            return Err(StoreError::Aborted);
        }
        ModelsStore::write(self, provider_id, entry)
    }

    /// `delete` after `throwIfAborted()`.
    pub fn delete_checked(
        &mut self,
        provider_id: &str,
        cancelled: impl Fn() -> bool,
    ) -> Result<(), StoreError> {
        if cancelled() {
            return Err(StoreError::Aborted);
        }
        ModelsStore::delete(self, provider_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str) -> AnyModel {
        let text = format!(
            r#"{{"id":"{id}","name":"{id}","api":"openai-completions","provider":"p",
                "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        AnyModel::Chat(serde_json::from_str(&text).expect("model parses"))
    }

    fn ids(entry: &ModelsStoreEntry) -> Vec<String> {
        entry
            .models
            .iter()
            .map(|model| model.id().to_string())
            .collect()
    }

    #[test]
    fn a_missing_entry_reads_as_none() {
        let store = InMemoryModelsStore::new();
        assert_eq!(ModelsStore::read(&store, "nope").expect("reads"), None);
    }

    #[test]
    fn write_then_read_round_trips() {
        let mut store = InMemoryModelsStore::new();
        let entry = ModelsStoreEntry {
            models: vec![model("a")],
            last_modified: Some(1.0),
            checked_at: None,
            etag: Some("\"v1\"".to_string()),
        };
        ModelsStore::write(&mut store, "p", entry.clone()).expect("writes");
        assert_eq!(ModelsStore::read(&store, "p").expect("reads"), Some(entry));
    }

    /// The ETag keeps its quotes: a re-quoted value would never match an `If-None-Match`.
    #[test]
    fn the_etag_is_stored_verbatim() {
        let mut store = InMemoryModelsStore::new();
        ModelsStore::write(
            &mut store,
            "p",
            ModelsStoreEntry {
                models: vec![],
                last_modified: None,
                checked_at: None,
                etag: Some("\"abc123\"".to_string()),
            },
        )
        .expect("writes");
        assert_eq!(
            ModelsStore::read(&store, "p")
                .expect("reads")
                .expect("an entry")
                .etag
                .as_deref(),
            Some("\"abc123\"")
        );
    }

    #[test]
    fn delete_removes_and_deleting_an_absent_entry_is_fine() {
        let mut store = InMemoryModelsStore::new();
        ModelsStore::write(&mut store, "p", ModelsStoreEntry::new(vec![model("a")]))
            .expect("writes");
        ModelsStore::delete(&mut store, "p").expect("deletes");
        assert_eq!(ModelsStore::read(&store, "p").expect("reads"), None);
        // Deleting again is not an error, as `Map.delete` is not.
        ModelsStore::delete(&mut store, "p").expect("deletes again");
    }

    /// Measured: a write stores a copy of the caller's entry, so mutating it afterwards is invisible.
    ///
    /// The original `structuredClone`s on write. This store takes ownership, which achieves the same
    /// thing differently - a caller that keeps mutating its own value cannot reach the store because
    /// it no longer holds one - and the test pins the observable behaviour rather than the mechanism.
    #[test]
    fn mutating_a_written_entry_does_not_change_the_store() {
        let mut store = InMemoryModelsStore::new();
        let mut entry = ModelsStoreEntry::new(vec![model("a")]);
        // The clone the caller would keep, mutated after the write.
        let caller_copy = entry.clone();
        ModelsStore::write(&mut store, "p", entry.clone()).expect("writes");
        entry.models.push(model("late"));
        entry.etag = Some("changed".to_string());

        let stored = ModelsStore::read(&store, "p")
            .expect("reads")
            .expect("an entry");
        assert_eq!(ids(&stored), vec!["a"], "the late model is not stored");
        assert_eq!(stored.etag, None, "the edited etag is not stored");
        // The caller's untouched copy still matches what was stored.
        assert_eq!(caller_copy, stored);
    }

    /// Measured: a read is a copy, so mutating the result cannot change the store.
    #[test]
    fn mutating_a_read_does_not_change_the_store() {
        let mut store = InMemoryModelsStore::new();
        ModelsStore::write(&mut store, "p", ModelsStoreEntry::new(vec![model("a")]))
            .expect("writes");

        let mut first = ModelsStore::read(&store, "p")
            .expect("reads")
            .expect("an entry");
        first.models.push(model("injected"));
        first.etag = Some("changed".to_string());

        let second = ModelsStore::read(&store, "p")
            .expect("reads")
            .expect("an entry");
        assert_eq!(ids(&second), vec!["a"], "the injected model is not stored");
        assert_eq!(second.etag, None, "the edited etag is not stored");
    }

    /// Measured: a pre-aborted signal fails even a **read**, so cancellation stops the whole
    /// operation rather than only the writes.
    #[test]
    fn a_cancelled_read_fails() {
        let mut store = InMemoryModelsStore::new();
        ModelsStore::write(&mut store, "p", ModelsStoreEntry::new(vec![model("a")]))
            .expect("writes");
        assert_eq!(
            store.read_checked("p", || true),
            Err(StoreError::Aborted),
            "a read is refused, not served"
        );
        assert!(
            store.read_checked("p", || false).expect("reads").is_some(),
            "a live read still serves"
        );
    }

    /// Measured: a cancelled `write` and `delete` leave the previous entry intact.
    #[test]
    fn a_cancelled_write_and_delete_leave_the_entry() {
        let mut store = InMemoryModelsStore::new();
        ModelsStore::write(&mut store, "p", ModelsStoreEntry::new(vec![model("a")]))
            .expect("writes");

        assert_eq!(
            store.write_checked("p", ModelsStoreEntry::new(vec![model("b")]), || true),
            Err(StoreError::Aborted)
        );
        assert_eq!(store.delete_checked("p", || true), Err(StoreError::Aborted));

        let entry = ModelsStore::read(&store, "p")
            .expect("reads")
            .expect("an entry");
        assert_eq!(ids(&entry), vec!["a"], "the original entry survived");
    }

    #[test]
    fn the_abort_error_message_matches() {
        assert_eq!(StoreError::Aborted.message(), "The operation was aborted.");
    }
}
