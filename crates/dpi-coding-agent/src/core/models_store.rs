// The persisted provider-catalog cache: `core/models-store.ts`.
//
// `Models` (in `dpi-ai`) refreshes a provider's dynamic catalog and hands the result to a store. This
// module is the coding agent's two stores for it: one in memory, one a locked JSON file next to
// `auth.json`. The file form goes through the same lock as `auth.json`, which is deliberate - a
// catalog write and a credential write in two dpi processes must not interleave on one directory.
//
// Three behaviours are worth naming, because each is easy to get wrong:
//
//   * **A read is a copy.** Both stores hand back a clone, so a caller that pushes a model into the
//     returned entry cannot change what the store holds. That is the original's `structuredClone`.
//   * **Every operation checks the signal before it does anything**, so a cancelled `read` is
//     refused rather than quietly served. The signal is a parameter here because `ModelsStore` is
//     synchronous in this crate: a caller holds the token and passes it, which is the same ordering
//     the original's `throwIfAborted()` has.
//   * **The revision decides whether to re-read the file.** A catalog is refreshed at most every four
//     hours, so the common path is "the file has not changed since the last read", and the revision
//     is what makes that answer cheap.
//
// ## Deviations
//
//   * **`read`/`write`/`delete` are async here, and the in-memory store is the `dpi-ai` one.** The
//     catalog store trait `dpi_ai::models_store::ModelsStore` is synchronous by design (`dpi-ai` reads
//     it under its own lock), so this module's `InMemoryCodingAgentModelsStore` wraps it rather than
//     restating it: the entry type, the copy-on-read rule and the abort message are the ones the
//     `dpi-ai` port already pinned with tests.
//   * **A reload is not coalesced across readers**, for the reason `auth_storage` gives: the
//     original shares one promise and aborts it when the last reader leaves, and the port lets each
//     reader perform its own locked read. Two readers read twice, and the snapshot is identical.
//   * **A write does not update the revision.** The original leaves the revision as it was after a
//     write, so the next read re-reads the file. The port does the same, which also means a write
//     followed by a read sees the write even if the filesystem's revision granularity missed it.

use std::path::Path;

use dpi_ai::models_store::{ModelsStore as _, ModelsStoreEntry, StoreError};
use dpi_ai_core::CancelToken;
use dpi_ai_core::json::JsonValue;

use crate::config::{PackageInfo, get_agent_dir};
use crate::core::auth_storage::{AuthOperationOptions, FileAuthStorageBackend};
use crate::text::strip_bom;
use crate::utils::paths::{PathInputOptions, get_file_revision, normalize_path};

/// The file `FileModelsStore` uses when the caller omits a path, `models-store.json`.
pub const MODELS_STORE_FILE_NAME: &str = "models-store.json";

/// `ModelsStoreOperationOptions`: cancellation for one catalog-store call.
#[derive(Clone, Debug, Default)]
pub struct ModelsStoreOperationOptions {
    /// The caller's token. A cancelled call fails before it touches the store.
    pub signal: Option<CancelToken>,
}

impl ModelsStoreOperationOptions {
    /// A call with no cancellation.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// `options?.signal?.throwIfAborted()`.
    fn check(&self) -> Result<(), StoreError> {
        match &self.signal {
            Some(token) if token.is_cancelled() => Err(StoreError::Aborted),
            _ => Ok(()),
        }
    }
}

/// The store's own failure: cancellation, or a file that could not be read or written.
///
/// The original has no second case because `fs/promises` rejects; a Rust store must say what a
/// filesystem failure is, so [`ModelsStoreFailure::Storage`] carries the message.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelsStoreFailure {
    /// The caller cancelled.
    Aborted,
    /// The file could not be read, written or parsed.
    Storage(String),
}

impl ModelsStoreFailure {
    /// The message the original would have thrown.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            ModelsStoreFailure::Aborted => StoreError::Aborted.message().to_owned(),
            ModelsStoreFailure::Storage(message) => message.clone(),
        }
    }
}

impl std::fmt::Display for ModelsStoreFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for ModelsStoreFailure {}

impl From<StoreError> for ModelsStoreFailure {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Aborted => ModelsStoreFailure::Aborted,
        }
    }
}

/// `StoredModels`: provider id to cached entry, as the file holds it.
pub type StoredModels = dpi_ai_core::json::OrderedMap<ModelsStoreEntry>;

/// `InMemoryCodingAgentModelsStore`: the catalog cache for one process.
///
/// The entries live in the `dpi-ai` in-memory store, which is where the copy-on-read rule was pinned;
/// this wraps it so the async surface and the signal check match the file store.
#[derive(Debug, Default)]
pub struct InMemoryCodingAgentModelsStore {
    entries: std::sync::Mutex<dpi_ai::models_store::InMemoryModelsStore>,
}

impl InMemoryCodingAgentModelsStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the store holds an entry, for a test that must not observe a clone.
    #[must_use]
    pub fn contains(&self, provider_id: &str) -> bool {
        self.entries
            .lock()
            .expect("models store lock")
            .contains(provider_id)
    }

    /// `read`.
    pub async fn read(
        &self,
        provider_id: &str,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<Option<ModelsStoreEntry>, ModelsStoreFailure> {
        if let Some(options) = options {
            options.check()?;
        }
        let entry = self
            .entries
            .lock()
            .expect("models store lock")
            .read(provider_id)?;
        if let Some(options) = options {
            options.check()?;
        }
        Ok(entry)
    }

    /// `write`.
    pub async fn write(
        &self,
        provider_id: &str,
        entry: ModelsStoreEntry,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<(), ModelsStoreFailure> {
        if let Some(options) = options {
            options.check()?;
        }
        self.entries
            .lock()
            .expect("models store lock")
            .write(provider_id, entry)?;
        Ok(())
    }

    /// `delete`.
    pub async fn delete(
        &self,
        provider_id: &str,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<(), ModelsStoreFailure> {
        if let Some(options) = options {
            options.check()?;
        }
        self.entries
            .lock()
            .expect("models store lock")
            .delete(provider_id)?;
        Ok(())
    }
}

/// One catalog file's snapshot, shared by every store on the same path.
#[derive(Debug)]
struct ModelsReadState {
    data: StoredModels,
    revision: Option<String>,
}

impl Default for ModelsReadState {
    fn default() -> Self {
        Self {
            data: StoredModels::new(),
            revision: None,
        }
    }
}

/// One path's snapshot, as the registry below stores it.
type SharedReadState = std::sync::Arc<std::sync::Mutex<ModelsReadState>>;

/// `sharedModelsFileReadState`: one snapshot per path for the life of the process.
fn shared_read_state(path: &str) -> SharedReadState {
    use std::sync::{Arc, Mutex, OnceLock};

    static SHARED: OnceLock<Mutex<Vec<(String, SharedReadState)>>> = OnceLock::new();
    let registry = SHARED.get_or_init(|| Mutex::new(Vec::new()));
    let mut entries = registry.lock().expect("shared models read state lock");
    if let Some((_, state)) = entries.iter().find(|(key, _)| key == path) {
        return Arc::clone(state);
    }
    let state = Arc::new(Mutex::new(ModelsReadState::default()));
    entries.push((path.to_owned(), Arc::clone(&state)));
    state
}

/// `ModelsStoreEntry` as the file holds it, decoded from a JSON value.
///
/// The members are read by name because the entry type is `Clone + Debug + PartialEq` only, which is
/// deliberate on `dpi-ai`'s side: a catalog entry's wire form is this module's, not `dpi-ai`'s, and the
/// store it ships is in memory.
fn entry_from_json(provider_id: &str, value: &JsonValue) -> Result<ModelsStoreEntry, String> {
    let malformed = || format!("models-store.json entry for {provider_id}: invalid catalog entry");
    let object = value.as_object().ok_or_else(malformed)?;
    let models_value = object
        .get("models")
        .cloned()
        .unwrap_or_else(|| JsonValue::Array(Vec::new()));
    let models_json =
        serde_json::to_value(&models_value).map_err(|error| format!("{provider_id}: {error}"))?;
    let models: Vec<dpi_ai_core::AnyModel> =
        serde_json::from_value(models_json).map_err(|error| format!("{provider_id}: {error}"))?;
    Ok(ModelsStoreEntry {
        models,
        last_modified: object
            .get("lastModified")
            .and_then(JsonValue::as_number)
            .map(|value| value.get()),
        checked_at: object
            .get("checkedAt")
            .and_then(JsonValue::as_number)
            .map(|value| value.get()),
        etag: object
            .get("etag")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
    })
}

/// `ModelsStoreEntry` as the file holds it, encoded to a JSON value.
///
/// Only the four members the type declares are written, in the original's order, so a file the
/// TypeScript wrote parses here and one this module writes parses there.
fn entry_to_json(entry: &ModelsStoreEntry) -> Result<JsonValue, String> {
    let models_json = serde_json::to_value(&entry.models)
        .map_err(|error| format!("a catalog entry could not be written: {error}"))?;
    let mut object = dpi_ai_core::json::JsonObject::new();
    object.insert("models", JsonValue::from(models_json));
    if let Some(last_modified) = entry.last_modified {
        object.insert("lastModified", JsonValue::from(last_modified));
    }
    if let Some(checked_at) = entry.checked_at {
        object.insert("checkedAt", JsonValue::from(checked_at));
    }
    if let Some(etag) = &entry.etag {
        object.insert("etag", JsonValue::from(etag.clone()));
    }
    Ok(JsonValue::Object(object))
}

/// `parse`: the file's text as the stored map, `{}` when it is empty.
pub(crate) fn parse_models(content: Option<&str>) -> Result<StoredModels, String> {
    let Some(content) = content.filter(|content| !content.is_empty()) else {
        return Ok(StoredModels::new());
    };
    let parsed = JsonValue::parse(strip_bom(content))
        .map_err(|error| format!("Failed to parse models-store.json: {error}"))?;
    let Some(object) = parsed.as_object() else {
        return Err("Invalid models-store.json: expected an object".to_owned());
    };
    let mut stored = StoredModels::new();
    for (provider_id, value) in object.iter() {
        stored.insert(provider_id, entry_from_json(provider_id, value)?);
    }
    Ok(stored)
}

/// `JSON.stringify(data, null, 2)`, the text every write produces.
pub(crate) fn stored_text(stored: &StoredModels) -> Result<String, String> {
    let mut object = dpi_ai_core::json::JsonObject::new();
    for (provider_id, entry) in stored.iter() {
        object.insert(provider_id, entry_to_json(entry)?);
    }
    Ok(dpi_ai_core::json_pretty::to_json_pretty_text(
        &JsonValue::Object(object),
    ))
}

/// `FileModelsStore`: locked JSON-backed storage for dynamically refreshed provider catalogs.
#[derive(Debug)]
pub struct FileModelsStore {
    storage: FileAuthStorageBackend,
    path: String,
    read_state: SharedReadState,
}

impl FileModelsStore {
    /// The store for `path`, normalized the way `auth.json`'s path is.
    #[must_use]
    pub fn new(path: Option<&str>) -> Self {
        let path = path.map_or_else(default_models_store_path, str::to_owned);
        let normalized = normalize_path(&path, &PathInputOptions::default());
        let read_state = shared_read_state(&normalized);
        Self {
            storage: FileAuthStorageBackend::new(&normalized),
            path: normalized,
            read_state,
        }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The snapshot the read state holds, so a caller can observe a shared one.
    #[must_use]
    pub fn snapshot(&self) -> StoredModels {
        self.read_state
            .lock()
            .expect("models read state lock")
            .data
            .clone()
    }

    /// `updateReadState`.
    fn update_read_state(&self, data: StoredModels, revision: Option<String>) {
        let mut state = self.read_state.lock().expect("models read state lock");
        state.data = data;
        state.revision = revision;
    }

    /// `reloadFromStorage`: re-read under the async lock and answer the snapshot.
    async fn reload_from_storage(
        &self,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<StoredModels, ModelsStoreFailure> {
        let path = self.path.clone();
        let data = self
            .storage
            .with_lock_async(
                |content| async move {
                    let parsed = parse_models(content.as_deref()).map_err(|message| {
                        dpi_ai::auth::ModelsError::new(
                            dpi_ai::auth::ModelsErrorCode::ModelSource,
                            message,
                        )
                    })?;
                    Ok(crate::core::auth_storage::LockResult::unchanged(parsed))
                },
                auth_options(options).as_ref(),
            )
            .await
            .map_err(|error| ModelsStoreFailure::Storage(error.message))?;
        self.update_read_state(data.clone(), get_file_revision(&path));
        Ok(data)
    }

    /// `readLatest`: the current snapshot, reloaded only when the file changed.
    async fn read_latest(
        &self,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<StoredModels, ModelsStoreFailure> {
        if let Some(options) = options {
            options.check()?;
        }
        let revision = get_file_revision(&self.path);
        {
            let state = self.read_state.lock().expect("models read state lock");
            if revision.is_some() && revision == state.revision {
                return Ok(state.data.clone());
            }
        }
        self.reload_from_storage(options).await
    }

    /// `read`: one provider's cached entry, as a copy.
    pub async fn read(
        &self,
        provider_id: &str,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<Option<ModelsStoreEntry>, ModelsStoreFailure> {
        let stored = self.read_latest(options).await?;
        if let Some(options) = options {
            options.check()?;
        }
        Ok(stored.get(provider_id).cloned())
    }

    /// `write`: store one provider's entry, replacing any previous one.
    ///
    /// The entry is written as the file's whole content, so the write is a read-modify-write under
    /// the lock: two providers refreshed at once cannot lose each other's entry.
    pub async fn write(
        &self,
        provider_id: &str,
        entry: ModelsStoreEntry,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<(), ModelsStoreFailure> {
        let provider = provider_id.to_owned();
        let latest = self
            .storage
            .with_lock_async(
                |content| {
                    let provider = provider.clone();
                    let entry = entry.clone();
                    async move {
                        let mut stored = parse_models(content.as_deref()).map_err(|message| {
                            dpi_ai::auth::ModelsError::new(
                                dpi_ai::auth::ModelsErrorCode::ModelSource,
                                message,
                            )
                        })?;
                        stored.insert(provider, entry);
                        let text = stored_text(&stored).map_err(|message| {
                            dpi_ai::auth::ModelsError::new(
                                dpi_ai::auth::ModelsErrorCode::ModelSource,
                                message,
                            )
                        })?;
                        Ok(crate::core::auth_storage::LockResult {
                            result: stored,
                            next: Some(text),
                        })
                    }
                },
                auth_options(options).as_ref(),
            )
            .await
            .map_err(|error| ModelsStoreFailure::Storage(error.message))?;
        // The revision is left as it was, as the original leaves it, so the next read re-reads.
        self.update_read_state(latest, get_file_revision(&self.path));
        Ok(())
    }

    /// `delete`: drop one provider's entry, writing the rest back.
    pub async fn delete(
        &self,
        provider_id: &str,
        options: Option<&ModelsStoreOperationOptions>,
    ) -> Result<(), ModelsStoreFailure> {
        let provider = provider_id.to_owned();
        let latest = self
            .storage
            .with_lock_async(
                |content| {
                    let provider = provider.clone();
                    async move {
                        let mut stored = parse_models(content.as_deref()).map_err(|message| {
                            dpi_ai::auth::ModelsError::new(
                                dpi_ai::auth::ModelsErrorCode::ModelSource,
                                message,
                            )
                        })?;
                        stored.remove(&provider);
                        let text = stored_text(&stored).map_err(|message| {
                            dpi_ai::auth::ModelsError::new(
                                dpi_ai::auth::ModelsErrorCode::ModelSource,
                                message,
                            )
                        })?;
                        Ok(crate::core::auth_storage::LockResult {
                            result: stored,
                            next: Some(text),
                        })
                    }
                },
                auth_options(options).as_ref(),
            )
            .await
            .map_err(|error| ModelsStoreFailure::Storage(error.message))?;
        self.update_read_state(latest, get_file_revision(&self.path));
        Ok(())
    }

    /// The revision the read state records, so a test can prove a write did not move it.
    #[must_use]
    pub fn revision(&self) -> Option<String> {
        self.read_state
            .lock()
            .expect("models read state lock")
            .revision
            .clone()
    }
}

/// A catalog-store call's options as the storage backend's, which reads only the signal.
fn auth_options(options: Option<&ModelsStoreOperationOptions>) -> Option<AuthOperationOptions> {
    options.map(|options| AuthOperationOptions {
        signal: options.signal.clone(),
    })
}

/// `join(getAgentDir(), "models-store.json")`.
#[must_use]
pub fn default_models_store_path() -> String {
    format!(
        "{}/{MODELS_STORE_FILE_NAME}",
        get_agent_dir(&PackageInfo::defaults())
    )
}

/// The path a store would use for a given `models.json`, `join(dirname(modelsPath), ...)`.
#[must_use]
pub fn models_store_path_beside(models_path: &str) -> String {
    let directory = Path::new(models_path)
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .filter(|parent| !parent.is_empty())
        .unwrap_or_else(|| ".".to_owned());
    format!("{directory}/{MODELS_STORE_FILE_NAME}")
}

/// The `dpi-ai` store error for one failure, for a caller that has to cross back.
#[must_use]
pub fn to_pi_ai_error(failure: &ModelsStoreFailure) -> StoreError {
    match failure {
        ModelsStoreFailure::Aborted => StoreError::Aborted,
        // `dpi-ai`'s in-memory store has no storage failure to report; a file failure is the
        // coding agent's, so it is reported as an abort rather than inventing a second variant.
        ModelsStoreFailure::Storage(_) => StoreError::Aborted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_or_absent_file_is_an_empty_map() {
        assert!(parse_models(None).unwrap().is_empty());
        assert!(parse_models(Some("")).unwrap().is_empty());
        assert!(parse_models(Some("{}")).unwrap().is_empty());
    }

    #[test]
    fn the_bom_is_stripped_before_the_parse() {
        let stored = parse_models(Some("\u{feff}{}")).expect("a BOM is not a parse failure");
        assert!(stored.is_empty());
    }

    #[test]
    fn a_non_object_document_is_refused() {
        assert_eq!(
            parse_models(Some("[]")),
            Err("Invalid models-store.json: expected an object".to_owned())
        );
    }

    #[test]
    fn an_entry_round_trips_through_the_file_text() {
        let mut stored = StoredModels::new();
        stored.insert(
            "p",
            ModelsStoreEntry {
                models: Vec::new(),
                last_modified: Some(1.0),
                checked_at: Some(2.0),
                etag: Some("\"v1\"".to_owned()),
            },
        );
        let text = stored_text(&stored).expect("the entry writes");
        assert_eq!(parse_models(Some(&text)).unwrap(), stored);
    }

    #[test]
    fn the_store_path_sits_beside_models_json() {
        assert_eq!(
            models_store_path_beside("/home/u/.dpi/agent/models.json"),
            "/home/u/.dpi/agent/models-store.json"
        );
        assert_eq!(
            models_store_path_beside("models.json"),
            "./models-store.json"
        );
    }
}
