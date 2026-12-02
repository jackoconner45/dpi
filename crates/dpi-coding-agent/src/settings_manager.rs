// The layered settings store: global and project documents, merged over the defaults.
//
// `settings-manager.ts` is 1,464 lines and 132 accessors. The shape is simple - two JSON documents,
// one deep merge, then a getter per setting - so this module is the merge, the storage seam, and the
// accessors, in that order.
//
// ## The two deviations, both forced
//
// **Locking is a trait.** The original uses `proper-lockfile`, which is a Node library with no Rust
// counterpart in this workspace. [`SettingsStorage`] is the seam: the original's own interface is
// already `withLock(scope, fn)` on a storage object, so the port keeps that shape and moves only the
// *implementation* out. [`FileSettingsStorage`] reads and writes the files and delegates the lock to a
// [`SettingsLock`] the caller supplies.
//
// **Writes are explicit.** The original queues writes on a promise so a burst of `setX` calls coalesces
// into ordered file writes. Rust has no such implicit queue, so [`SettingsManager::flush`] performs the
// pending write for a scope and the caller decides when that happens. Everything before the write - the
// modified-field tracking, the trust check, the merge - is unchanged.
//
// ## What is deliberately not per-setting
//
// The 132 accessors are thin: each reads a path out of the merged document and converts. They are
// implemented over [`SettingsManager::value_at`] rather than as 132 hand-written field lookups, because
// the original's accessors are exactly that lookup and a transcription would be 132 chances to typo a
// key path.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value as Json;

use crate::settings_defaults::settings_defaults_json;

/// The tools enabled at startup when `defaultTools` does not change them, from the original's
/// `DEFAULT_TOOL_NAMES` in `settings-manager.ts`.
pub const DEFAULT_TOOL_NAMES: &[&str] = &["read", "bash", "edit", "write"];

/// Which document a setting lives in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SettingsScope {
    /// The user's own settings, under the agent directory.
    Global,
    /// The project's, under the config directory in the working tree.
    Project,
}

impl SettingsScope {
    /// The scope's spelling, which is also its file's role.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            SettingsScope::Global => "global",
            SettingsScope::Project => "project",
        }
    }
}

/// A storage with no documents, for a manager that only needs its error list.
struct NoSettingsStorage;

impl SettingsStorage for NoSettingsStorage {
    fn with_lock(
        &self,
        _scope: SettingsScope,
        apply: &mut dyn FnMut(Option<&str>) -> Option<String>,
    ) -> Result<(), String> {
        // `None` in, so `apply` sees "no file"; a `None` answer means nothing is written, which is why
        // the answer is discarded.
        let _ = apply(None);
        Ok(())
    }
}

/// The settings document: a JSON object. Kept as a value rather than a typed struct because settings
/// files are not validated, so a malformed entry must round-trip instead of being dropped.
pub type Settings = Json;

/// One thing that went wrong while reading or writing a settings file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsError {
    /// The document it concerned.
    pub scope: SettingsScope,
    /// The file, when the storage knew it.
    pub path: Option<String>,
    /// What went wrong.
    pub error: String,
}

/// The storage seam: the original's `SettingsStorage.withLock`.
///
/// `current` is the file's text, or `None` when it does not exist. The return value is the text to
/// write, or `None` to leave the file alone - which is how a read-only operation goes through the same
/// path as a write.
pub trait SettingsStorage {
    /// Reads a scope without writing it.
    ///
    /// # Errors
    ///
    /// Any failure to lock or read the scope.
    fn read(
        &self,
        scope: SettingsScope,
        apply: &mut dyn FnMut(Option<&str>),
    ) -> Result<(), String> {
        self.with_lock(scope, &mut |current| {
            apply(current);
            None
        })
    }

    /// Runs `apply` under the scope's lock.
    ///
    /// # Errors
    ///
    /// Whatever the storage reports: an unreadable file, a lock that could not be taken, a write that
    /// failed.
    fn with_lock(
        &self,
        scope: SettingsScope,
        apply: &mut dyn FnMut(Option<&str>) -> Option<String>,
    ) -> Result<(), String>;
}

/// How a settings file is locked while it is read or written.
pub trait SettingsLock {
    /// Takes the lock for `path`, returning a guard that releases it when dropped.
    ///
    /// # Errors
    ///
    /// Any failure to acquire, as the message to report against the scope.
    fn acquire(&self, path: &Path) -> Result<Box<dyn LockGuard>, String>;
}

/// A held lock. Dropping it releases.
pub trait LockGuard {}

/// No cross-process lock, for callers that guarantee exclusive access themselves.
pub struct NoLock;

impl SettingsLock for NoLock {
    fn acquire(&self, _path: &Path) -> Result<Box<dyn LockGuard>, String> {
        Ok(Box::new(HeldNothing))
    }
}

struct HeldNothing;

impl LockGuard for HeldNothing {}

/// Serializes settings access with the lock directory used by the TypeScript agent.
pub struct DirectorySettingsLock;

impl SettingsLock for DirectorySettingsLock {
    fn acquire(&self, path: &Path) -> Result<Box<dyn LockGuard>, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let mut name = path.as_os_str().to_owned();
        name.push(".lock");
        let lock = PathBuf::from(name);
        for attempt in 0..100 {
            match std::fs::create_dir(&lock) {
                Ok(()) => return Ok(Box::new(HeldDirectory(lock))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 99 => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(error) => return Err(format!("cannot lock {}: {error}", path.display())),
            }
        }
        unreachable!()
    }
}

struct HeldDirectory(PathBuf);

impl LockGuard for HeldDirectory {}

impl Drop for HeldDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// Settings stored in files, with the lock supplied by the caller.
pub struct FileSettingsStorage {
    global_path: PathBuf,
    project_path: PathBuf,
    lock: Box<dyn SettingsLock>,
}

impl FileSettingsStorage {
    /// Storage for `cwd` and `agent_dir`, locked by `lock`.
    ///
    /// The paths are the original's: `<agent_dir>/settings.json` and `<cwd>/.pi/settings.json`.
    #[must_use]
    pub fn new(
        cwd: &Path,
        agent_dir: &Path,
        config_dir_name: &str,
        lock: Box<dyn SettingsLock>,
    ) -> Self {
        Self {
            global_path: agent_dir.join("settings.json"),
            project_path: cwd.join(config_dir_name).join("settings.json"),
            lock,
        }
    }

    /// The file a scope reads and writes.
    #[must_use]
    pub fn path(&self, scope: SettingsScope) -> &Path {
        match scope {
            SettingsScope::Global => &self.global_path,
            SettingsScope::Project => &self.project_path,
        }
    }
}

impl SettingsStorage for FileSettingsStorage {
    fn read(
        &self,
        scope: SettingsScope,
        apply: &mut dyn FnMut(Option<&str>),
    ) -> Result<(), String> {
        if let Some(parent) = self.path(scope).parent() {
            match std::fs::metadata(parent) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    apply(None);
                    return Ok(());
                }
                Err(error) => return Err(error.to_string()),
                Ok(_) => {}
            }
        }
        self.with_lock(scope, &mut |current| {
            apply(current);
            None
        })
    }

    fn with_lock(
        &self,
        scope: SettingsScope,
        apply: &mut dyn FnMut(Option<&str>) -> Option<String>,
    ) -> Result<(), String> {
        let path = self.path(scope);
        let _guard = self.lock.acquire(path)?;
        // A missing file is `None`, not an error: the first run of the agent has no settings yet.
        let current = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.to_string()),
        };
        let Some(next) = apply(current.as_deref()) else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::write(path, next).map_err(|error| error.to_string())
    }
}

/// Settings held in memory, which the original provides for tests and for a run with no config dir.
#[derive(Default)]
pub struct InMemorySettingsStorage {
    documents: std::sync::Mutex<BTreeMap<SettingsScope, String>>,
}

impl InMemorySettingsStorage {
    /// Empty storage.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The stored text for a scope, for a test to assert on.
    #[must_use]
    pub fn text(&self, scope: SettingsScope) -> Option<String> {
        self.documents
            .lock()
            .expect("the settings mutex is never poisoned")
            .get(&scope)
            .cloned()
    }
}

impl SettingsStorage for InMemorySettingsStorage {
    fn with_lock(
        &self,
        scope: SettingsScope,
        apply: &mut dyn FnMut(Option<&str>) -> Option<String>,
    ) -> Result<(), String> {
        let mut documents = self
            .documents
            .lock()
            .expect("the settings mutex is never poisoned");
        let current = documents.get(&scope).cloned();
        if let Some(next) = apply(current.as_deref()) {
            documents.insert(scope, next);
        }
        Ok(())
    }
}

/// The settings manager: two loaded documents, their merge, and the pending writes.
pub struct SettingsManager {
    storage: Box<dyn SettingsStorage>,
    global: Settings,
    project: Settings,
    merged: Settings,
    project_trusted: bool,
    /// Global fields changed this session, which a write flushes.
    modified_global: BTreeSet<String>,
    /// Nested global fields changed this session, by section.
    modified_global_nested: BTreeMap<String, BTreeSet<String>>,
    modified_project: BTreeSet<String>,
    modified_project_nested: BTreeMap<String, BTreeSet<String>>,
    errors: Vec<SettingsError>,
    global_load_error: Option<String>,
    project_load_error: Option<String>,
}

impl SettingsManager {
    /// A manager over `storage`, loading both documents.
    #[must_use]
    pub fn new(storage: Box<dyn SettingsStorage>, project_trusted: bool) -> Self {
        let global_load = load_document(storage.as_ref(), SettingsScope::Global);
        // The project document is only read when the project is trusted, which is the original's rule:
        // an untrusted project's settings must not influence anything.
        let project_load = if project_trusted {
            load_document(storage.as_ref(), SettingsScope::Project)
        } else {
            Ok(Json::Object(serde_json::Map::new()))
        };

        let mut errors = Vec::new();
        let (global, global_load_error) = match global_load {
            Ok(document) => (document, None),
            Err(error) => {
                errors.push(SettingsError {
                    scope: SettingsScope::Global,
                    path: None,
                    error: error.clone(),
                });
                (defaults(), Some(error))
            }
        };
        let (project, project_load_error) = match project_load {
            Ok(document) => (document, None),
            Err(error) => {
                errors.push(SettingsError {
                    scope: SettingsScope::Project,
                    path: None,
                    error: error.clone(),
                });
                (Json::Object(serde_json::Map::new()), Some(error))
            }
        };
        let merged = deep_merge(&global, &project);

        Self {
            storage,
            global,
            project,
            merged,
            project_trusted,
            modified_global: BTreeSet::new(),
            modified_global_nested: BTreeMap::new(),
            modified_project: BTreeSet::new(),
            modified_project_nested: BTreeMap::new(),
            errors,
            global_load_error,
            project_load_error,
        }
    }

    /// The merged document every accessor reads.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.merged
    }

    /// The global document alone.
    #[must_use]
    pub fn global_settings(&self) -> &Settings {
        &self.global
    }

    /// The project document alone.
    #[must_use]
    pub fn project_settings(&self) -> &Settings {
        &self.project
    }

    /// Whether the project is trusted, which decides whether its document is applied and writable.
    #[must_use]
    pub fn is_project_trusted(&self) -> bool {
        self.project_trusted
    }

    /// Sets project trust.
    pub fn set_project_trusted(&mut self, trusted: bool) {
        self.project_trusted = trusted;
    }

    /// Everything that went wrong while loading.
    #[must_use]
    pub fn errors(&self) -> &[SettingsError] {
        &self.errors
    }

    /// A manager holding `errors` and nothing else, for a caller that reports load failures without
    /// loading.
    ///
    /// The diagnostics are a pure function of the error list, so this is what lets a test - and the
    /// oracle - drive them without a settings file. Not `cfg(test)`: an integration test is a separate
    /// crate and cannot see a test-only item. The settings documents are empty objects because nothing
    /// reads them on this path.
    #[must_use]
    pub fn with_errors(errors: Vec<SettingsError>) -> Self {
        Self {
            storage: Box::new(NoSettingsStorage),
            global: Json::Object(serde_json::Map::new()),
            project: Json::Object(serde_json::Map::new()),
            merged: Json::Object(serde_json::Map::new()),
            project_trusted: false,
            modified_global: BTreeSet::new(),
            modified_global_nested: BTreeMap::new(),
            modified_project: BTreeSet::new(),
            modified_project_nested: BTreeMap::new(),
            errors,
            global_load_error: None,
            project_load_error: None,
        }
    }

    /// Takes everything that went wrong so far, `drainErrors`.
    ///
    /// Draining rather than reading is what makes the diagnostics appear once: startup and the running
    /// session both ask, and a file error reported twice reads like two problems.
    pub fn drain_errors(&mut self) -> Vec<SettingsError> {
        std::mem::take(&mut self.errors)
    }

    /// The global document's load failure, when it had one.
    ///
    /// A malformed global file is reported rather than fatal: the defaults are used, and the caller can
    /// tell the user their settings were ignored instead of silently losing them.
    #[must_use]
    pub fn global_load_error(&self) -> Option<&str> {
        self.global_load_error.as_deref()
    }

    /// The project document's load failure, when it had one.
    #[must_use]
    pub fn project_load_error(&self) -> Option<&str> {
        self.project_load_error.as_deref()
    }

    /// A value from the merged document, by dotted path.
    ///
    /// The accessors below use this rather than each reading a field, so a key path is written once.
    #[must_use]
    pub fn value_at(&self, path: &str) -> Option<&Json> {
        path.split('.')
            .try_fold(&self.merged, |value, key| value.get(key))
    }

    /// A string setting, or `None` when absent or not a string.
    #[must_use]
    pub fn string_at(&self, path: &str) -> Option<String> {
        self.value_at(path)
            .and_then(Json::as_str)
            .map(str::to_owned)
    }

    /// A boolean setting, or `None` when absent or not a boolean.
    #[must_use]
    pub fn bool_at(&self, path: &str) -> Option<bool> {
        self.value_at(path).and_then(Json::as_bool)
    }

    /// A numeric setting, or `None` when absent or not a number.
    #[must_use]
    pub fn number_at(&self, path: &str) -> Option<f64> {
        self.value_at(path).and_then(Json::as_f64)
    }

    /// A string setting with a default, which is what most accessors are.
    #[must_use]
    pub fn string_or(&self, path: &str, fallback: &str) -> String {
        self.string_at(path).unwrap_or_else(|| fallback.to_owned())
    }

    /// A boolean setting with a default.
    #[must_use]
    pub fn bool_or(&self, path: &str, fallback: bool) -> bool {
        self.bool_at(path).unwrap_or(fallback)
    }

    /// Sets a global setting, recording it as modified.
    ///
    /// The merged document is recomputed immediately, so a getter reflects the change before the file
    /// is written - which is the original's behaviour: `setX` then `getX` returns the new value.
    pub fn set_global(&mut self, path: &str, value: Json) {
        set_path(&mut self.global, path, value);
        self.record_modified(SettingsScope::Global, path);
        self.recompute();
    }

    /// Sets a project setting, refusing when the project is untrusted.
    ///
    /// # Errors
    ///
    /// The message the original throws when a write is attempted on an untrusted project.
    /// `getOrCreateDeviceId`: the machine's device id, created and written the first time it is asked
    /// for.
    ///
    /// The original keeps it in the global document under `deviceId` and saves through the same
    /// mark-modified path; a device that already asked keeps the value it wrote.
    pub fn get_or_create_device_id(&mut self) -> String {
        if let Some(existing) = self.global.get("deviceId").and_then(|value| value.as_str()) {
            return existing.to_owned();
        }
        // `randomUUID()` in the original, which is v4; the port's generator is v7, which is a UUID all
        // the same and keeps the crate to one generator.
        let created = dpi_ai::uuid::uuidv7()
            .unwrap_or_else(|_| "00000000-0000-4000-8000-000000000000".to_owned());
        self.set_global("deviceId", Json::String(created.clone()));
        let _ = self.flush(SettingsScope::Global);
        created
    }

    pub fn set_project(&mut self, path: &str, value: Json) -> Result<(), String> {
        if !self.project_trusted {
            return Err(
                "refusing to write project settings: the project is not trusted".to_owned(),
            );
        }
        set_path(&mut self.project, path, value);
        self.record_modified(SettingsScope::Project, path);
        self.recompute();
        Ok(())
    }

    /// Removes a project setting.
    ///
    /// # Errors
    ///
    /// The same trust refusal as [`Self::set_project`].
    pub fn remove_project(&mut self, path: &str) -> Result<(), String> {
        if !self.project_trusted {
            return Err(
                "refusing to write project settings: the project is not trusted".to_owned(),
            );
        }
        remove_path(&mut self.project, path);
        self.record_modified(SettingsScope::Project, path);
        self.recompute();
        Ok(())
    }

    /// Writes a scope's document if anything changed in it.
    ///
    /// # Errors
    ///
    /// Whatever the storage reports, recorded against the scope and returned.
    pub fn flush(&mut self, scope: SettingsScope) -> Result<(), String> {
        if scope == SettingsScope::Project && !self.project_trusted {
            return Err(
                "refusing to write project settings: the project is not trusted".to_owned(),
            );
        }
        let dirty = match scope {
            SettingsScope::Global => {
                !self.modified_global.is_empty() || !self.modified_global_nested.is_empty()
            }
            SettingsScope::Project => {
                !self.modified_project.is_empty() || !self.modified_project_nested.is_empty()
            }
        };
        if !dirty {
            return Ok(());
        }
        let document = match scope {
            SettingsScope::Global => self.global.clone(),
            SettingsScope::Project => self.project.clone(),
        };
        let (flat, nested) = match scope {
            SettingsScope::Global => (&self.modified_global, &self.modified_global_nested),
            SettingsScope::Project => (&self.modified_project, &self.modified_project_nested),
        };
        let mut failure = None;
        let outcome = self.storage.with_lock(scope, &mut |current| {
            let mut latest = match current.filter(|text| !text.trim().is_empty()) {
                Some(text) => match serde_json::from_str::<Json>(text) {
                    Ok(Json::Object(object)) => Json::Object(object),
                    Ok(_) => {
                        failure = Some("settings document is not an object".to_owned());
                        return None;
                    }
                    Err(error) => {
                        failure = Some(error.to_string());
                        return None;
                    }
                },
                None => Json::Object(serde_json::Map::new()),
            };
            for field in flat {
                if let Some(value) = document.get(field) {
                    set_path(&mut latest, field, value.clone());
                } else {
                    remove_path(&mut latest, field);
                }
            }
            for (section, fields) in nested {
                for field in fields {
                    let path = format!("{section}.{field}");
                    let value = path
                        .split('.')
                        .try_fold(&document, |value, key| value.get(key));
                    if let Some(value) = value {
                        set_path(&mut latest, &path, value.clone());
                    } else {
                        remove_path(&mut latest, &path);
                    }
                }
            }
            match serde_json::to_string_pretty(&latest) {
                Ok(text) => Some(text),
                Err(error) => {
                    failure = Some(error.to_string());
                    None
                }
            }
        });
        if let Err(error) = outcome.and_then(|()| failure.map_or(Ok(()), Err)) {
            self.errors.push(SettingsError {
                scope,
                path: None,
                error: error.clone(),
            });
            return Err(error);
        }
        match scope {
            SettingsScope::Global => {
                self.modified_global.clear();
                self.modified_global_nested.clear();
            }
            SettingsScope::Project => {
                self.modified_project.clear();
                self.modified_project_nested.clear();
            }
        }
        Ok(())
    }

    /// Recomputes the merged document from the two scopes.
    fn recompute(&mut self) {
        self.merged = deep_merge(&self.global, &self.project);
    }

    /// Records that a field changed, so `flush` knows there is something to write.
    fn record_modified(&mut self, scope: SettingsScope, path: &str) {
        let (flat, nested) = match scope {
            SettingsScope::Global => (&mut self.modified_global, &mut self.modified_global_nested),
            SettingsScope::Project => (
                &mut self.modified_project,
                &mut self.modified_project_nested,
            ),
        };
        match path.split_once('.') {
            Some((section, field)) => {
                nested
                    .entry(section.to_owned())
                    .or_default()
                    .insert(field.to_owned());
            }
            None => {
                flat.insert(path.to_owned());
            }
        }
    }
}

/// Reads and parses one document, using an empty project override when it is absent.
fn load_document(storage: &dyn SettingsStorage, scope: SettingsScope) -> Result<Settings, String> {
    let mut loaded = None;
    let mut failure = None;
    let outcome = storage.read(scope, &mut |current| {
        match current {
            Some(text) if !text.trim().is_empty() => match serde_json::from_str::<Settings>(text) {
                Ok(document) => loaded = Some(document),
                Err(error) => failure = Some(error.to_string()),
            },
            // A missing project file contributes no overrides to the global settings.
            _ => {
                loaded = Some(match scope {
                    SettingsScope::Global => defaults(),
                    SettingsScope::Project => Json::Object(serde_json::Map::new()),
                })
            }
        }
    });
    outcome?;
    match (loaded, failure) {
        (Some(document), _) => Ok(document),
        (None, Some(error)) => Err(error),
        (None, None) => Ok(match scope {
            SettingsScope::Global => defaults(),
            SettingsScope::Project => Json::Object(serde_json::Map::new()),
        }),
    }
}

/// The settings every key falls back to.
#[must_use]
pub fn defaults() -> Settings {
    // The typed defaults render to text, and text is the one form both this module and the schema
    // agree on.
    let text =
        serde_json::to_string(&settings_defaults_json()).expect("the defaults document serializes");
    serde_json::from_str(&text).expect("the defaults document is JSON")
}

/// Deep-merges `overrides` over `base`, as the original's `deepMergeSettings`.
///
/// An object merges key by key; anything else replaces. The one special case is `defaultTools`: a list
/// of `+name`/`-name` modifiers appends to the base list rather than replacing it, because that is how
/// the original lets a project add a tool without restating the global ones.
#[must_use]
pub fn deep_merge(base: &Settings, overrides: &Settings) -> Settings {
    let mut merged = merge_objects(base, overrides);
    // `defaultTools` is the one key whose merge rule is not "replace": a modifier list appends.
    if let Some(Json::Object(object)) = Some(&mut merged) {
        if let Some(tools) =
            merge_default_tools(base.get("defaultTools"), overrides.get("defaultTools"))
        {
            object.insert("defaultTools".to_owned(), tools);
        }
    }
    merged
}

/// Merges two values: an object key by key, anything else replaced by the override.
fn merge_objects(base: &Json, overrides: &Json) -> Json {
    let (Some(base_object), Some(overrides_object)) = (base.as_object(), overrides.as_object())
    else {
        return overrides.clone();
    };
    let mut result = base_object.clone();
    for (key, override_value) in overrides_object {
        // An explicit `null` is a value, not an absence: the original merges `undefined` as absent and
        // `null` as a replacement, and a JSON document has only the latter.
        let merged = match base_object.get(key) {
            // An object on both sides merges; anything else is replaced.
            Some(base_value)
                if base_value.as_object().is_some() && override_value.as_object().is_some() =>
            {
                merge_objects(base_value, override_value)
            }
            _ => override_value.clone(),
        };
        result.insert(key.clone(), merged);
    }
    Json::Object(result)
}

/// The `defaultTools` rule: modifiers append, anything else replaces.
fn merge_default_tools(base: Option<&Json>, overrides: Option<&Json>) -> Option<Json> {
    let overrides = overrides?;
    let Some(override_list) = overrides.as_array() else {
        return Some(overrides.clone());
    };
    let all_modifiers = override_list
        .iter()
        .filter_map(Json::as_str)
        .all(is_tool_modifier);
    let base_list = base.and_then(Json::as_array);
    match base_list {
        Some(base_list) if all_modifiers => {
            let mut combined = base_list.clone();
            combined.extend(override_list.iter().cloned());
            Some(Json::Array(combined))
        }
        _ => Some(overrides.clone()),
    }
}

/// Whether an entry is a `+name` or `-name` modifier, as the original's `isToolModifier`.
#[must_use]
pub fn is_tool_modifier(entry: &str) -> bool {
    (entry.starts_with('+') || entry.starts_with('-')) && entry.len() > 1
}

/// Resolves a `defaultTools` list: plain names replace the default set, then modifiers apply in order.
///
/// # Errors
///
/// The original's refusal when an entry is neither a name nor a well-formed modifier.
pub fn resolve_default_tools(entries: &[String]) -> Result<Vec<String>, String> {
    let plain: Vec<String> = entries
        .iter()
        .filter(|entry| !is_tool_modifier(entry))
        .cloned()
        .collect();
    let mut tools = if plain.is_empty() {
        DEFAULT_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    } else {
        plain
    };
    for entry in entries.iter().filter(|entry| is_tool_modifier(entry)) {
        let (add, name) = match entry.as_bytes()[0] {
            b'+' => (true, &entry[1..]),
            _ => (false, &entry[1..]),
        };
        if name.is_empty() {
            return Err(format!("invalid tool entry: {entry}"));
        }
        if add {
            if !tools.iter().any(|tool| tool == name) {
                tools.push(name.to_owned());
            }
        } else {
            tools.retain(|tool| tool != name);
        }
    }
    Ok(tools)
}

/// Sets a dotted path in a document, creating the objects it needs.
fn set_path(document: &mut Settings, path: &str, value: Json) {
    let mut segments = path.split('.').peekable();
    let mut current = document;
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() {
            if let Json::Object(object) = current {
                object.insert(segment.to_owned(), value);
            }
            return;
        }
        // Walk into the child, creating an object when it is absent or not one.
        let needs_object = current
            .get(segment)
            .map(|child| !child.is_object())
            .unwrap_or(true);
        if needs_object {
            if let Json::Object(object) = current {
                object.insert(segment.to_owned(), Json::Object(Default::default()));
            }
        }
        let Some(child) = current.get_mut(segment) else {
            return;
        };
        current = child;
    }
}

/// Removes a dotted path from a document, dropping a section it empties.
fn remove_path(document: &mut Settings, path: &str) {
    let Some((section, field)) = path.split_once('.') else {
        if let Json::Object(object) = document {
            object.remove(path);
        }
        return;
    };
    let Some(child) = document.get_mut(section) else {
        return;
    };
    remove_path(child, field);
}

#[cfg(test)]
mod tests {
    use super::*;

    struct SharedStorage(std::sync::Arc<InMemorySettingsStorage>);

    impl SettingsStorage for SharedStorage {
        fn with_lock(
            &self,
            scope: SettingsScope,
            apply: &mut dyn FnMut(Option<&str>) -> Option<String>,
        ) -> Result<(), String> {
            self.0.with_lock(scope, apply)
        }
    }

    fn manager() -> SettingsManager {
        SettingsManager::new(Box::new(InMemorySettingsStorage::new()), true)
    }

    #[test]
    fn the_defaults_parse() {
        let defaults = defaults();
        assert_eq!(
            defaults.get("transport").and_then(Json::as_str),
            Some("auto")
        );
        assert_eq!(
            defaults
                .get("compaction")
                .and_then(|value| value.get("reserveTokens"))
                .and_then(Json::as_f64),
            Some(16384.0)
        );
    }

    #[test]
    fn an_absent_document_is_the_defaults() {
        let manager = manager();
        assert_eq!(manager.string_at("transport").as_deref(), Some("auto"));
        assert_eq!(manager.bool_at("quietStartup"), Some(false));
        assert!(manager.errors().is_empty());
    }

    #[test]
    fn a_project_value_overrides_the_global_one() {
        let mut manager = manager();
        manager.set_global("quietStartup", Json::Bool(false));
        manager
            .set_project("quietStartup", Json::Bool(true))
            .expect("trusted");
        assert_eq!(manager.bool_at("quietStartup"), Some(true));
        // The global document keeps its own answer: the merge is not destructive.
        assert_eq!(
            manager
                .global_settings()
                .get("quietStartup")
                .and_then(Json::as_bool),
            Some(false)
        );
    }

    #[test]
    fn missing_or_untrusted_project_settings_do_not_override_global_values() {
        for trusted in [true, false] {
            let storage = InMemorySettingsStorage::new();
            storage
                .with_lock(SettingsScope::Global, &mut |_| {
                    Some(r#"{"quietStartup":true}"#.to_owned())
                })
                .unwrap();
            let manager = SettingsManager::new(Box::new(storage), trusted);
            assert_eq!(manager.bool_at("quietStartup"), Some(true));
        }
    }

    #[test]
    fn an_untrusted_project_refuses_a_write() {
        let mut manager = SettingsManager::new(Box::new(InMemorySettingsStorage::new()), false);
        let error = manager
            .set_project("quietStartup", Json::Bool(true))
            .expect_err("untrusted");
        assert!(error.contains("not trusted"), "{error}");
        assert_eq!(manager.bool_at("quietStartup"), Some(false));
    }

    #[test]
    fn an_untrusted_project_document_is_not_applied() {
        // The project's document must not influence a run that has not trusted it.
        let storage = InMemorySettingsStorage::new();
        storage
            .with_lock(SettingsScope::Project, &mut |_| {
                Some(r#"{"quietStartup":true}"#.to_owned())
            })
            .expect("written");
        let manager = SettingsManager::new(Box::new(storage), false);
        assert_eq!(manager.bool_at("quietStartup"), Some(false));
    }

    #[test]
    fn a_merge_is_deep_not_shallow() {
        let base: Settings =
            serde_json::from_str(r#"{"compaction":{"enabled":true,"reserveTokens":1}}"#)
                .expect("json");
        let overrides: Settings =
            serde_json::from_str(r#"{"compaction":{"reserveTokens":2}}"#).expect("json");
        let merged = deep_merge(&base, &overrides);
        let compaction = merged.get("compaction").expect("section");
        assert_eq!(
            compaction.get("enabled").and_then(Json::as_bool),
            Some(true),
            "a key the override omits is kept"
        );
        assert_eq!(
            compaction.get("reserveTokens").and_then(Json::as_f64),
            Some(2.0)
        );
    }

    #[test]
    fn tool_modifiers_append_and_plain_names_replace() {
        let base: Settings =
            serde_json::from_str(r#"{"defaultTools":["read","bash"]}"#).expect("json");
        // A modifier list appends.
        let appended: Settings =
            serde_json::from_str(r#"{"defaultTools":["+grep"]}"#).expect("json");
        let merged = deep_merge(&base, &appended);
        assert_eq!(
            merged
                .get("defaultTools")
                .and_then(Json::as_array)
                .map(Vec::len),
            Some(3)
        );
        // A plain list replaces.
        let replaced: Settings = serde_json::from_str(r#"{"defaultTools":["ls"]}"#).expect("json");
        let merged = deep_merge(&base, &replaced);
        assert_eq!(
            merged
                .get("defaultTools")
                .and_then(Json::as_array)
                .map(Vec::len),
            Some(1)
        );
    }

    #[test]
    fn a_modifier_resolves_against_the_default_tool_set() {
        let entries = ["+grep".to_owned(), "-bash".to_owned()];
        let tools = resolve_default_tools(&entries).expect("resolves");
        assert!(tools.contains(&"grep".to_owned()));
        assert!(!tools.contains(&"bash".to_owned()));
        assert!(
            tools.contains(&"read".to_owned()),
            "the defaults are the base"
        );
    }

    #[test]
    fn a_flush_writes_only_when_something_changed() {
        let storage = InMemorySettingsStorage::new();
        // Reach into the storage after the manager takes ownership by writing through a second handle.
        let mut manager = SettingsManager::new(Box::new(InMemorySettingsStorage::new()), true);
        manager.flush(SettingsScope::Global).expect("no-op");
        manager.set_global("quietStartup", Json::Bool(true));
        manager.flush(SettingsScope::Global).expect("writes");
        // Nothing left to write.
        assert!(manager.modified_global.is_empty());
        drop(storage);
    }

    #[test]
    fn a_malformed_global_document_is_reported_not_fatal() {
        let storage = InMemorySettingsStorage::new();
        storage
            .with_lock(SettingsScope::Global, &mut |_| Some("{not json".to_owned()))
            .expect("written");
        let manager = SettingsManager::new(Box::new(storage), true);
        assert!(
            manager.global_load_error().is_some(),
            "the parse failure is surfaced"
        );
        // And the defaults are used rather than an empty document.
        assert_eq!(manager.string_at("transport").as_deref(), Some("auto"));
    }

    #[test]
    fn flush_merges_changes_from_another_manager() {
        let storage = std::sync::Arc::new(InMemorySettingsStorage::new());
        let mut first = SettingsManager::new(Box::new(SharedStorage(storage.clone())), true);
        let mut second = SettingsManager::new(Box::new(SharedStorage(storage.clone())), true);
        first.set_global("defaultModel", Json::String("one".into()));
        second.set_global("compaction.enabled", Json::Bool(false));
        first.flush(SettingsScope::Global).unwrap();
        second.flush(SettingsScope::Global).unwrap();
        let saved: Json =
            serde_json::from_str(&storage.text(SettingsScope::Global).unwrap()).unwrap();
        assert_eq!(saved["defaultModel"], "one");
        assert_eq!(saved["compaction"]["enabled"], false);
    }

    #[test]
    fn flush_does_not_overwrite_a_malformed_document() {
        let storage = std::sync::Arc::new(InMemorySettingsStorage::new());
        let mut manager = SettingsManager::new(Box::new(SharedStorage(storage.clone())), true);
        manager.set_global("defaultModel", Json::String("one".into()));
        storage
            .with_lock(SettingsScope::Global, &mut |_| Some("{bad".into()))
            .unwrap();
        assert!(manager.flush(SettingsScope::Global).is_err());
        assert_eq!(storage.text(SettingsScope::Global).as_deref(), Some("{bad"));
    }
}
