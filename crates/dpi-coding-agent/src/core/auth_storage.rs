// The locked `auth.json` credential store: `core/auth-storage.ts`.
//
// `AuthStorage` is what `ModelRuntime` reads a provider's stored credential from. Three things in it
// are the reason it is not a plain JSON read:
//
//   * **Every write happens under an exclusive lock, taken on the file.** The original calls
//     `proper-lockfile.lock`, which is `mkdir` of `<path>.lock` plus a staleness rule, so two dpi
//     processes writing one `auth.json` serialize instead of losing one credential. A lock older
//     than 30 s is treated as abandoned. The port keeps the mechanism and the retry policy, because
//     a lock taken by the other dpi is only useful if both sides agree on what one is.
//   * **A reload is not repeated for every read.** A stored revision (`dev:ino:size:mtime:ctime`)
//     decides whether the file changed; when it did not, the last snapshot answers. That keeps a
//     turn's credential reads off the filesystem after the first one.
//   * **A `!command` key is resolved on read, not on write.** `auth.json` may hold
//     `"key": "!op read op://x"`; `list` returns the stored text and only a `read` runs the command.
//
// ## Deviations
//
//   * **The backend is an enum, not an interface.** The original's `AuthStorageBackend` exists so a
//     test can substitute one, but its `withLockAsync<T>` is generic over the callback's result,
//     which makes a Rust trait unusable behind a pointer. The three implementations are the variants
//     of [`AuthStorageBackend`], and the behaviours - file, in-memory, read-only - are the original's.
//   * **Lock jitter is absent.** `acquireLockAsync` waits `round(base * (1 + Math.random()))` capped
//     by the remaining budget. The crate owns no randomness source, so the port waits the base delay,
//     the lower bound of the original's range; the retry budget, the cap and the 30 s deadline match.
//   * **A reload is not coalesced across readers.** The original shares one promise and aborts it
//     once the last reader leaves. Here a reader that sees a changed revision performs its own locked
//     reload, so two readers read twice instead of sharing one read; the snapshot they end with is
//     the same, which is the only observable part.
//   * **A compromised lock is detected, not watched.** `proper-lockfile` polls the lock directory and
//     calls `onCompromised` when it disappears; the port checks that the directory is still there at
//     the four points the original re-checks its flag, which is where a caller can observe it.
//   * **`default_auth_path` takes no `PackageInfo`.** `AuthStorage.create` defaults to
//     `join(getAgentDir(), "auth.json")`; the crate's `get_agent_dir` needs the package info, so
//     [`default_auth_path`] reads the built-in defaults and a caller that has loaded its own
//     `package.json` passes the path to [`AuthStorage::create`].

use std::future::Future;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use dpi_ai::auth::{
    Credential, CredentialInfo, CredentialMutation, CredentialStore, ModelsError, ModelsErrorCode,
};
use dpi_ai_core::CancelToken;
use dpi_ai_core::json::{JsonObject, JsonValue};

use crate::config::{PackageInfo, get_auth_path};
use crate::resolve_config_value::ConfigValueCache;
use crate::text::strip_bom;
use crate::utils::paths::{PathInputOptions, get_file_revision, normalize_path};

/// `AUTH_FILE_WRITE_OPTIONS.mode`: the mode a created `auth.json` gets.
///
/// The mode applies only on creation, so an administrator-managed mode or ACL stays intact, which is
/// why it is not re-applied on every write.
pub const AUTH_FILE_MODE: u32 = 0o600;

/// The mode a created agent directory gets, `mkdirSync(dir, { recursive: true, mode: 0o700 })`.
pub const AUTH_DIR_MODE: u32 = 0o700;

/// `MAX_EPERM_RETRIES`: how many `EPERM` retries the async lock allows on Windows.
pub const MAX_EPERM_RETRIES: u32 = 5;

/// `staleMs`: how long a lock may sit untouched before it counts as abandoned.
pub const LOCK_STALE_MS: u64 = 30_000;

/// `maxDelayMs / 2`: the cap on one retry delay's base.
pub const LOCK_MAX_BASE_DELAY_MS: u64 = 1_000;

/// `maxAttempts` in `acquireLockSyncWithRetry`.
pub const SYNC_LOCK_MAX_ATTEMPTS: u32 = 10;

/// `delayMs` in `acquireLockSyncWithRetry`.
pub const SYNC_LOCK_DELAY_MS: u64 = 20;

/// The message `ReadOnlyAuthStorage` reports for a write.
pub const READ_ONLY_WRITE_MESSAGE: &str = "Read-only credential storage cannot modify auth.json";

/// The message a lock that vanished under a write reports.
pub const LOCK_COMPROMISED_MESSAGE: &str = "Auth storage lock was compromised";

/// The message for a file whose top-level value is not an object.
pub const INVALID_AUTH_FILE_MESSAGE: &str = "Invalid auth.json: expected an object";

/// `AuthOperationOptions`: cancellation for one store call.
#[derive(Clone, Debug, Default)]
pub struct AuthOperationOptions {
    /// The caller's token; a cancelled call fails before it touches the file.
    pub signal: Option<CancelToken>,
}

impl AuthOperationOptions {
    /// An operation with no cancellation.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// `options?.signal?.throwIfAborted()`.
    fn check(&self) -> Result<(), ModelsError> {
        match &self.signal {
            Some(token) if token.is_cancelled() => Err(ModelsError::aborted()),
            _ => Ok(()),
        }
    }
}

/// What one locked operation answers: the caller's value, and the file text to write when it changed.
#[derive(Clone, Debug, PartialEq)]
pub struct LockResult<T> {
    /// The value the callback produced.
    pub result: T,
    /// The new file text, or `None` to leave the file alone.
    pub next: Option<String>,
}

impl<T> LockResult<T> {
    /// A read that writes nothing, `{ result }`.
    #[must_use]
    pub fn unchanged(result: T) -> Self {
        Self { result, next: None }
    }
}

/// `AuthStorageData`: the file's contents, provider id to credential object.
///
/// Held as the crate's ordered JSON object rather than a typed map because the file is a trust
/// boundary and because the original writes back the parsed object with one entry changed: an
/// unknown member of a credential and the order the providers appear in both survive a write.
pub type AuthStorageData = JsonObject;

/// A storage failure, as the message the original's `Error` carries.
fn storage_error(message: impl Into<String>) -> ModelsError {
    ModelsError::new(ModelsErrorCode::Auth, message)
}

/// Why a lock attempt failed, which decides whether the caller retries.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LockError {
    /// Another holder has it, `ELOCKED`.
    Locked,
    /// A Windows `EPERM`: the directory is "delete pending" under another process.
    Retryable,
    /// The filesystem refused it for another reason.
    Failed(String),
}

impl LockError {
    /// `getRetryableLockErrorCode`: whether the original would retry this code.
    fn is_retryable(&self) -> bool {
        match self {
            LockError::Locked => true,
            LockError::Retryable => cfg!(windows),
            LockError::Failed(_) => false,
        }
    }

    fn message(&self) -> String {
        match self {
            LockError::Locked => "the auth storage lock is held by another process".to_owned(),
            LockError::Retryable => {
                "the auth storage lock directory could not be created".to_owned()
            }
            LockError::Failed(message) => message.clone(),
        }
    }
}

/// The lock path for one file, `<path>.lock`, which is where `proper-lockfile` puts it.
fn lock_path_for(path: &str) -> PathBuf {
    PathBuf::from(format!("{path}.lock"))
}

/// Whether the lock directory's modification time is past the staleness window.
fn lock_is_stale(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    modified
        .elapsed()
        .is_ok_and(|age| age.as_millis() as u64 > LOCK_STALE_MS)
}

/// The exclusive lock over one `auth.json`, `proper-lockfile`'s `.lock` directory.
///
/// Released by [`LockGuard::release`] and, if a caller forgets, by `Drop`: a lock that outlived its
/// writer would block every later write until the staleness rule expired it.
#[derive(Debug)]
pub struct LockGuard {
    path: PathBuf,
    released: bool,
}

impl LockGuard {
    /// Takes the lock directory, or reports why it could not.
    fn acquire(path: &Path) -> Result<Self, LockError> {
        match std::fs::create_dir(path) {
            Ok(()) => Ok(Self {
                path: path.to_path_buf(),
                released: false,
            }),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if !lock_is_stale(path) {
                    return Err(LockError::Locked);
                }
                // An abandoned lock is removed the way `proper-lockfile` does it, by age.
                let _ = std::fs::remove_dir(path);
                Self::acquire(path)
            }
            Err(error) if cfg!(windows) && error.kind() == ErrorKind::PermissionDenied => {
                Err(LockError::Retryable)
            }
            Err(error) => Err(LockError::Failed(error.to_string())),
        }
    }

    /// Whether the lock directory this guard took is still the one on disk.
    #[must_use]
    pub fn is_held(&self) -> bool {
        self.path.is_dir()
    }

    /// The directory this guard took, which a test asserts on.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// `release()`: remove the lock directory.
    pub fn release(mut self) {
        self.release_in_place();
    }

    fn release_in_place(&mut self) {
        if self.released {
            return;
        }
        let _ = std::fs::remove_dir(&self.path);
        self.released = true;
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        self.release_in_place();
    }
}

/// Creates the parent directory when it is missing, with the original's mode.
fn ensure_parent_dir(path: &str) -> Result<(), ModelsError> {
    let parent = Path::new(path)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if parent.as_os_str().is_empty() || parent.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(AUTH_DIR_MODE);
    }
    builder
        .create(&parent)
        .map_err(|error| storage_error(format!("Failed to create {}: {error}", parent.display())))
}

/// Writes `text` to `path` with `AUTH_FILE_WRITE_OPTIONS`: utf-8, and `0600` on creation.
fn write_auth_file(path: &str, text: &str) -> Result<(), ModelsError> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(AUTH_FILE_MODE);
    }
    let mut file = options
        .open(path)
        .map_err(|error| storage_error(format!("Failed to write {path}: {error}")))?;
    file.write_all(text.as_bytes())
        .map_err(|error| storage_error(format!("Failed to write {path}: {error}")))
}

/// Creates the file with `{}` when it does not exist, so the lock has something to guard.
fn ensure_file_exists(path: &str) -> Result<(), ModelsError> {
    if Path::new(path).exists() {
        return Ok(());
    }
    write_auth_file(path, "{}")
}

/// Reads the file, treating a missing one as `None` rather than failing.
fn read_auth_file(path: &str) -> Result<Option<String>, ModelsError> {
    match std::fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(storage_error(format!("Failed to read {path}: {error}"))),
    }
}

/// A credential's provider env as the config-value resolver reads it.
fn env_values(env: &dpi_ai_core::ProviderEnv) -> crate::resolve_config_value::EnvValues {
    env.iter()
        .map(|(name, value)| (name.to_owned(), value.clone()))
        .collect()
}

/// `resolveConfigValue(key, env)` for a stored api-key credential.
///
/// A command is run once per cache; a template interpolates. An unresolvable value becomes `None`,
/// which is the original's `{...credential, key: undefined}`.
fn resolve_stored_key(
    cache: &ConfigValueCache,
    key: &str,
    env: Option<&dpi_ai_core::ProviderEnv>,
) -> Option<String> {
    let env = env.map(env_values);
    cache.resolve_config_value(key, env.as_ref())
}

/// `AuthStorage.read`'s credential rule: an api-key credential with a key has that key resolved.
///
/// `resolveConfigValue` answers `undefined` for a command that produces nothing and for a template
/// whose variable is unset, and the original then spreads `key: undefined` - a key that is absent
/// from the JSON. `None` is that.
fn resolve_read_credential(cache: &ConfigValueCache, credential: Credential) -> Credential {
    match credential {
        Credential::ApiKey { key, env, extra } => {
            let key = key.and_then(|key| resolve_stored_key(cache, &key, env.as_ref()));
            Credential::ApiKey { key, env, extra }
        }
        credential @ Credential::OAuth { .. } => credential,
    }
}

/// `ReadOnlyAuthStorage.read`'s rule, which deliberately does **not** run a command.
///
/// The read-only view is what the CLI uses to print a credential for a script, so a `!command` key
/// is returned as written: running a secrets-manager command from a status listing would be a
/// surprise, and the original states that refusal in the condition itself.
fn resolve_read_only_credential(cache: &ConfigValueCache, credential: Credential) -> Credential {
    match credential {
        Credential::ApiKey {
            key: Some(key),
            env,
            extra,
        } if !crate::resolve_config_value::is_command_config_value(&key) => {
            let key = resolve_stored_key(cache, &key, env.as_ref());
            Credential::ApiKey { key, env, extra }
        }
        credential => credential,
    }
}

/// Converts one stored value into a [`Credential`], reporting a shape the type cannot hold.
fn credential_from_json(provider_id: &str, value: &JsonValue) -> Result<Credential, ModelsError> {
    let json = serde_json::to_value(value)
        .map_err(|error| storage_error(format!("auth.json entry for {provider_id}: {error}")))?;
    serde_json::from_value(json).map_err(|_| {
        storage_error(format!(
            "Invalid auth.json credential for provider \"{provider_id}\""
        ))
    })
}

/// A credential as the JSON the file holds, which is how the original writes it back.
fn credential_to_json(credential: &Credential) -> Result<JsonValue, ModelsError> {
    let json = serde_json::to_value(credential)
        .map_err(|error| storage_error(format!("credential could not be written: {error}")))?;
    Ok(JsonValue::from(json))
}

/// `AuthStorage.parseStorageData`, as a [`JsonObject`].
fn parse_storage_data(content: Option<&str>) -> Result<AuthStorageData, ModelsError> {
    let Some(content) = content.filter(|content| !content.is_empty()) else {
        return Ok(AuthStorageData::new());
    };
    let parsed = JsonValue::parse(strip_bom(content))
        .map_err(|error| storage_error(format!("Failed to parse auth.json: {error}")))?;
    match parsed {
        JsonValue::Object(object) => Ok(object),
        _ => Err(storage_error(INVALID_AUTH_FILE_MESSAGE)),
    }
}

/// `JSON.stringify(data, null, 2)`, the text every write produces.
fn storage_text(data: &AuthStorageData) -> String {
    dpi_ai_core::json_pretty::to_json_pretty_text(&JsonValue::Object(data.clone()))
}

/// One `auth.json` snapshot shared by every store on the same path.
#[derive(Debug, Default)]
struct ReadState {
    data: AuthStorageData,
    revision: Option<String>,
}

/// One path's snapshot, as the registry below stores it.
type SharedReadState = Arc<Mutex<ReadState>>;

/// `sharedAuthFileReadState`: one snapshot per path for the life of the process.
///
/// The original keeps only the last path, to avoid retaining an unbounded set. The registry here
/// keeps every path a store was created on, which is the same set a process can have open.
fn shared_read_state(auth_path: &str) -> SharedReadState {
    static SHARED: OnceLock<Mutex<Vec<(String, SharedReadState)>>> = OnceLock::new();
    let registry = SHARED.get_or_init(|| Mutex::new(Vec::new()));
    let mut entries = registry.lock().expect("shared auth read state lock");
    if let Some((_, state)) = entries.iter().find(|(path, _)| path == auth_path) {
        return Arc::clone(state);
    }
    let state = Arc::new(Mutex::new(ReadState::default()));
    entries.push((auth_path.to_owned(), Arc::clone(&state)));
    state
}

/// What one `modify` callback computed, so the state update happens after the lock is released.
struct ModifyOutcome {
    /// The credential the caller gets: the new one, or the unchanged current one.
    result: Option<Credential>,
    /// The data the read state should hold.
    latest: AuthStorageData,
    /// The revision to record; the original records one only when nothing was written.
    revision: Option<String>,
    /// The key whose cached `!command` result must be forgotten, when a key was written.
    written_key: Option<String>,
}

/// `FileAuthStorageBackend`: a locked UTF-8 file.
#[derive(Debug)]
pub struct FileAuthStorageBackend {
    auth_path: String,
}

impl FileAuthStorageBackend {
    /// The backend for `auth_path`, normalized the way every other path in the crate is.
    #[must_use]
    pub fn new(auth_path: impl AsRef<str>) -> Self {
        Self {
            auth_path: normalize_path(auth_path.as_ref(), &PathInputOptions::default()),
        }
    }

    /// The path this backend locks and writes.
    #[must_use]
    pub fn auth_path(&self) -> &str {
        &self.auth_path
    }

    /// `acquireLockSyncWithRetry`: ten attempts, 20 ms apart, then the error.
    fn acquire_lock_sync(&self) -> Result<LockGuard, LockError> {
        let path = lock_path_for(&self.auth_path);
        let mut last = LockError::Locked;
        for attempt in 1..=SYNC_LOCK_MAX_ATTEMPTS {
            match LockGuard::acquire(&path) {
                Ok(guard) => return Ok(guard),
                Err(error) => {
                    if !error.is_retryable() || attempt == SYNC_LOCK_MAX_ATTEMPTS {
                        return Err(error);
                    }
                    last = error;
                    std::thread::sleep(std::time::Duration::from_millis(SYNC_LOCK_DELAY_MS));
                }
            }
        }
        Err(last)
    }

    /// `acquireLockAsync`: a 30 s deadline, an exponential delay, and a separate EPERM budget.
    async fn acquire_lock_async(
        &self,
        signal: Option<&CancelToken>,
    ) -> Result<LockGuard, ModelsError> {
        let path = lock_path_for(&self.auth_path);
        let started = tokio::time::Instant::now();
        let deadline = std::time::Duration::from_millis(LOCK_STALE_MS);
        let mut retry: u32 = 0;
        let mut eperm_retries: u32 = 0;
        loop {
            if signal.is_some_and(CancelToken::is_cancelled) {
                return Err(ModelsError::aborted());
            }
            match LockGuard::acquire(&path) {
                Ok(guard) => {
                    // The original re-checks the signal after acquiring and releases when set, so a
                    // cancelled caller never holds the lock while doing nothing with it.
                    if signal.is_some_and(CancelToken::is_cancelled) {
                        guard.release();
                        return Err(ModelsError::aborted());
                    }
                    return Ok(guard);
                }
                Err(error) => {
                    if signal.is_some_and(CancelToken::is_cancelled) {
                        return Err(ModelsError::aborted());
                    }
                    let elapsed = started.elapsed();
                    if !error.is_retryable() || elapsed >= deadline {
                        return Err(storage_error(error.message()));
                    }
                    if error == LockError::Retryable {
                        eperm_retries += 1;
                        if eperm_retries > MAX_EPERM_RETRIES {
                            return Err(storage_error(error.message()));
                        }
                    }
                    // `Math.min(10 * 2 ** retry, maxDelayMs / 2)`, capped by what is left.
                    let base = 10u64
                        .saturating_mul(1u64 << retry.min(20))
                        .min(LOCK_MAX_BASE_DELAY_MS);
                    retry = retry.saturating_add(1);
                    let remaining = deadline.saturating_sub(elapsed).as_millis() as u64;
                    let delay_ms = base.min(remaining.max(1));
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
            }
        }
    }

    /// `withLock`: one operation under the synchronous lock, writing its `next` when it has one.
    pub fn with_lock<T>(
        &self,
        operation: &mut dyn FnMut(Option<&str>) -> LockResult<T>,
    ) -> Result<T, ModelsError> {
        ensure_parent_dir(&self.auth_path)?;
        ensure_file_exists(&self.auth_path)?;
        let guard = self
            .acquire_lock_sync()
            .map_err(|error| storage_error(error.message()))?;
        let current = read_auth_file(&self.auth_path)?;
        let LockResult { result, next } = operation(current.as_deref());
        if let Some(next) = next {
            write_auth_file(&self.auth_path, &next)?;
        }
        guard.release();
        Ok(result)
    }

    /// `withLockAsync`.
    ///
    /// The compromise checkpoints are the original's four: after acquiring, after the callback,
    /// after the write and at the end. A lock that vanished means another process decided this one
    /// was abandoned, so its write must not land.
    pub async fn with_lock_async<T, F, Fut>(
        &self,
        operation: F,
        options: Option<&AuthOperationOptions>,
    ) -> Result<T, ModelsError>
    where
        F: FnOnce(Option<String>) -> Fut,
        Fut: Future<Output = Result<LockResult<T>, ModelsError>>,
    {
        let signal = options.and_then(|options| options.signal.as_ref());
        if let Some(options) = options {
            options.check()?;
        }
        ensure_parent_dir(&self.auth_path)?;
        ensure_file_exists(&self.auth_path)?;
        let guard = self.acquire_lock_async(signal).await?;
        let outcome = self.run_locked(&guard, operation, options).await;
        let compromised = if guard.is_held() {
            Ok(())
        } else {
            Err(storage_error(LOCK_COMPROMISED_MESSAGE))
        };
        guard.release();
        let value = outcome?;
        compromised?;
        Ok(value)
    }

    /// The body of [`FileAuthStorageBackend::with_lock_async`], between two compromise checks.
    async fn run_locked<T, F, Fut>(
        &self,
        guard: &LockGuard,
        operation: F,
        options: Option<&AuthOperationOptions>,
    ) -> Result<T, ModelsError>
    where
        F: FnOnce(Option<String>) -> Fut,
        Fut: Future<Output = Result<LockResult<T>, ModelsError>>,
    {
        if !guard.is_held() {
            return Err(storage_error(LOCK_COMPROMISED_MESSAGE));
        }
        if let Some(options) = options {
            options.check()?;
        }
        let current = read_auth_file(&self.auth_path)?;
        let LockResult { result, next } = operation(current).await?;
        if !guard.is_held() {
            return Err(storage_error(LOCK_COMPROMISED_MESSAGE));
        }
        if let Some(options) = options {
            options.check()?;
        }
        if let Some(next) = next {
            write_auth_file(&self.auth_path, &next)?;
        }
        Ok(result)
    }
}

/// `InMemoryAuthStorageBackend`: a string, plus the chain that serializes async operations.
///
/// The chain is a mutex here: the original awaits the previous operation and replaces the tail,
/// which is the same rule - one operation at a time, in call order.
#[derive(Debug, Default)]
pub struct InMemoryAuthStorageBackend {
    value: Mutex<Option<String>>,
    chain: tokio::sync::Mutex<()>,
}

impl InMemoryAuthStorageBackend {
    /// An empty backend.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The current text, for a test that must not go through the lock.
    #[must_use]
    pub fn value(&self) -> Option<String> {
        self.value.lock().expect("auth storage value lock").clone()
    }

    /// [`FileAuthStorageBackend::with_lock`]'s in-memory half.
    pub fn with_lock<T>(
        &self,
        operation: &mut dyn FnMut(Option<&str>) -> LockResult<T>,
    ) -> Result<T, ModelsError> {
        let mut value = self.value.lock().expect("auth storage value lock");
        let LockResult { result, next } = operation(value.as_deref());
        if let Some(next) = next {
            *value = Some(next);
        }
        Ok(result)
    }

    /// [`FileAuthStorageBackend::with_lock_async`]'s in-memory half.
    pub async fn with_lock_async<T, F, Fut>(
        &self,
        operation: F,
        options: Option<&AuthOperationOptions>,
    ) -> Result<T, ModelsError>
    where
        F: FnOnce(Option<String>) -> Fut,
        Fut: Future<Output = Result<LockResult<T>, ModelsError>>,
    {
        if let Some(options) = options {
            options.check()?;
        }
        let _held = self.chain.lock().await;
        if let Some(options) = options {
            options.check()?;
        }
        let current = self.value();
        let LockResult { result, next } = operation(current).await?;
        if let Some(options) = options {
            options.check()?;
        }
        if let Some(next) = next {
            *self.value.lock().expect("auth storage value lock") = Some(next);
        }
        Ok(result)
    }
}

/// The two `AuthStorageBackend` implementations, as one value.
///
/// See the module note on why this is an enum: `with_lock_async` is generic over the callback's
/// result, and a generic method makes the trait unusable behind a pointer.
#[derive(Debug)]
pub enum AuthStorageBackend {
    /// A locked file.
    File(FileAuthStorageBackend),
    /// A string in memory, with a serialized chain.
    InMemory(InMemoryAuthStorageBackend),
}

impl AuthStorageBackend {
    /// `withLock`: one synchronous operation, writing its `next` when it has one.
    pub fn with_lock<T>(
        &self,
        operation: &mut dyn FnMut(Option<&str>) -> LockResult<T>,
    ) -> Result<T, ModelsError> {
        match self {
            AuthStorageBackend::File(backend) => backend.with_lock(operation),
            AuthStorageBackend::InMemory(backend) => backend.with_lock(operation),
        }
    }

    /// `withLockAsync`.
    pub async fn with_lock_async<T, F, Fut>(
        &self,
        operation: F,
        options: Option<&AuthOperationOptions>,
    ) -> Result<T, ModelsError>
    where
        F: FnOnce(Option<String>) -> Fut,
        Fut: Future<Output = Result<LockResult<T>, ModelsError>>,
    {
        match self {
            AuthStorageBackend::File(backend) => backend.with_lock_async(operation, options).await,
            AuthStorageBackend::InMemory(backend) => {
                backend.with_lock_async(operation, options).await
            }
        }
    }
}

/// `ReadOnlyAuthStorage`: reads `auth.json`, validates it, and refuses every write.
///
/// The validation is why this exists rather than a plain file read: a credential whose `key` is not
/// a string, or an OAuth entry missing `access`, would otherwise reach a request and fail there.
#[derive(Debug)]
pub struct ReadOnlyAuthStorage {
    auth_path: String,
    data: Mutex<Option<AuthStorageData>>,
    cache: Arc<ConfigValueCache>,
}

impl ReadOnlyAuthStorage {
    /// A read-only view of `auth_path`.
    #[must_use]
    pub fn new(auth_path: impl AsRef<str>) -> Self {
        Self {
            auth_path: normalize_path(auth_path.as_ref(), &PathInputOptions::default()),
            data: Mutex::new(None),
            cache: Arc::new(ConfigValueCache::new()),
        }
    }

    /// The path this view reads.
    #[must_use]
    pub fn auth_path(&self) -> &str {
        &self.auth_path
    }

    /// `load`: the validated file contents, read once.
    fn load(&self) -> Result<AuthStorageData, ModelsError> {
        if let Some(data) = self.data.lock().expect("read-only auth lock").as_ref() {
            return Ok(data.clone());
        }
        let text = match std::fs::read_to_string(&self.auth_path) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let empty = AuthStorageData::new();
                *self.data.lock().expect("read-only auth lock") = Some(empty.clone());
                return Ok(empty);
            }
            Err(error) => {
                return Err(storage_error(format!("Failed to read auth.json: {error}")));
            }
        };
        let parsed = JsonValue::parse(strip_bom(&text))
            .map_err(|error| storage_error(format!("Failed to read auth.json: {error}")))?;
        let Some(object) = parsed.as_object() else {
            return Err(storage_error(INVALID_AUTH_FILE_MESSAGE));
        };
        for (provider_id, credential) in object.iter() {
            validate_credential(provider_id, credential)?;
        }
        let data = object.clone();
        *self.data.lock().expect("read-only auth lock") = Some(data.clone());
        Ok(data)
    }
}

/// `ReadOnlyAuthStorage.load`'s per-credential rule, as the message it throws.
fn validate_credential(provider_id: &str, credential: &JsonValue) -> Result<(), ModelsError> {
    let invalid = || {
        storage_error(format!(
            "Invalid auth.json credential for provider \"{provider_id}\""
        ))
    };
    let Some(value) = credential.as_object() else {
        return Err(invalid());
    };
    match value.get("type").and_then(JsonValue::as_str) {
        Some("api_key") => {
            let key_valid = value.get("key").is_none_or(|key| key.as_str().is_some());
            let env_valid = match value.get("env") {
                None => true,
                Some(env) => env.as_object().is_some_and(|entries| {
                    entries.iter().all(|(_, entry)| entry.as_str().is_some())
                }),
            };
            if key_valid && env_valid {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        Some("oauth") => {
            let access = value.get("access").and_then(JsonValue::as_str).is_some();
            let refresh = value.get("refresh").and_then(JsonValue::as_str).is_some();
            let expires = value
                .get("expires")
                .and_then(JsonValue::as_number)
                .is_some_and(|expires| expires.get().is_finite());
            if access && refresh && expires {
                Ok(())
            } else {
                Err(invalid())
            }
        }
        _ => Err(invalid()),
    }
}

#[async_trait]
impl CredentialStore for ReadOnlyAuthStorage {
    async fn read(&self, provider_id: &str) -> Result<Option<Credential>, ModelsError> {
        let data = self.load()?;
        match data.get(provider_id) {
            None => Ok(None),
            Some(value) => {
                let credential = credential_from_json(provider_id, value)?;
                Ok(Some(resolve_read_only_credential(&self.cache, credential)))
            }
        }
    }

    async fn list(&self) -> Result<Vec<CredentialInfo>, ModelsError> {
        let data = self.load()?;
        Ok(data
            .iter()
            .map(|(provider_id, credential)| CredentialInfo {
                provider_id: provider_id.to_owned(),
                kind: credential
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
            .collect())
    }

    async fn modify(
        &self,
        _provider_id: &str,
        _mutation: &dyn CredentialMutation,
    ) -> Result<Option<Credential>, ModelsError> {
        Err(storage_error(READ_ONLY_WRITE_MESSAGE))
    }

    async fn delete(&self, _provider_id: &str) -> Result<(), ModelsError> {
        Err(storage_error(READ_ONLY_WRITE_MESSAGE))
    }
}

/// `AuthStorage`: the credential store `auth.json` backs.
pub struct AuthStorage {
    storage: AuthStorageBackend,
    auth_path: Option<String>,
    read_state: Arc<Mutex<ReadState>>,
    cache: Arc<ConfigValueCache>,
}

impl std::fmt::Debug for AuthStorage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthStorage")
            .field("auth_path", &self.auth_path)
            .finish_non_exhaustive()
    }
}

impl AuthStorage {
    /// `AuthStorage.create`: a store over the file at `auth_path`, defaulting to the agent directory.
    #[must_use]
    pub fn create(auth_path: Option<&str>) -> Self {
        let path = auth_path.map_or_else(default_auth_path, str::to_owned);
        let normalized = normalize_path(&path, &PathInputOptions::default());
        let read_state = shared_read_state(&normalized);
        let store = Self {
            storage: AuthStorageBackend::File(FileAuthStorageBackend::new(&normalized)),
            auth_path: Some(normalized),
            read_state,
            cache: Arc::new(ConfigValueCache::new()),
        };
        // The constructor skips the reload when the shared snapshot already holds this revision.
        let unchanged = {
            let state = store.read_state.lock().expect("auth read state lock");
            let revision = get_file_revision(store.auth_path.as_deref().unwrap_or_default());
            revision.is_some() && revision == state.revision
        };
        if !unchanged {
            store.reload();
        }
        store
    }

    /// `AuthStorage.fromStorage`: a store over a caller's backend, with no path.
    ///
    /// The constructor reloads, as the original's private constructor does for every store: the
    /// snapshot is what a read trusts, and an in-memory backend already holds its text.
    #[must_use]
    pub fn from_storage(storage: AuthStorageBackend) -> Self {
        let store = Self {
            storage,
            auth_path: None,
            read_state: Arc::new(Mutex::new(ReadState::default())),
            cache: Arc::new(ConfigValueCache::new()),
        };
        store.reload();
        store
    }

    /// `AuthStorage.inMemory`: a store seeded with `data`.
    ///
    /// The seed is written as `JSON.stringify(data, null, 2)`, the text the file form holds, so both
    /// stores read the same data - which is what makes this usable in a test.
    #[must_use]
    pub fn in_memory(data: AuthStorageData) -> Self {
        let backend = InMemoryAuthStorageBackend::new();
        let _ = backend.with_lock(&mut |_| LockResult {
            result: (),
            next: Some(storage_text(&data)),
        });
        Self::from_storage(AuthStorageBackend::InMemory(backend))
    }

    /// The path this store writes, `None` for an in-memory or caller-supplied backend.
    #[must_use]
    pub fn auth_path(&self) -> Option<&str> {
        self.auth_path.as_deref()
    }

    /// The cache `!command` keys resolve through, so a caller can share or clear one.
    #[must_use]
    pub fn cache(&self) -> &Arc<ConfigValueCache> {
        &self.cache
    }

    /// The snapshot the read state holds, so a caller can observe a shared one.
    #[must_use]
    pub fn snapshot(&self) -> AuthStorageData {
        self.read_state
            .lock()
            .expect("auth read state lock")
            .data
            .clone()
    }

    /// `reload`: re-read the file, keeping the last good snapshot on failure.
    pub fn reload(&self) {
        let content = self
            .storage
            .with_lock(&mut |current| LockResult::unchanged(current.map(|text| text.to_owned())));
        let revision = self.auth_path.as_deref().and_then(get_file_revision);
        let Ok(content) = content else {
            return;
        };
        let parsed = match content {
            None => Ok(AuthStorageData::new()),
            Some(content) => parse_storage_data(Some(&content)),
        };
        if let Ok(data) = parsed {
            self.update_read_state(data, revision);
        }
    }

    /// `updateReadState`.
    fn update_read_state(&self, data: AuthStorageData, revision: Option<String>) {
        let mut state = self.read_state.lock().expect("auth read state lock");
        state.data = data;
        state.revision = revision;
    }

    /// `reloadFromStorageAsync`: re-read under the async lock and answer the snapshot.
    async fn reload_from_storage_async(
        &self,
        options: Option<&AuthOperationOptions>,
    ) -> Result<AuthStorageData, ModelsError> {
        let auth_path = self.auth_path.clone();
        let data = self
            .storage
            .with_lock_async(
                |content| async move {
                    parse_storage_data(content.as_deref()).map(LockResult::unchanged)
                },
                options,
            )
            .await?;
        let revision = auth_path.as_deref().and_then(get_file_revision);
        self.update_read_state(data.clone(), revision);
        Ok(data)
    }

    /// `readLatestData`: the current snapshot, reloaded only when the file changed.
    async fn read_latest_data(
        &self,
        options: Option<&AuthOperationOptions>,
    ) -> Result<AuthStorageData, ModelsError> {
        if let Some(options) = options {
            options.check()?;
        }
        let Some(auth_path) = self.auth_path.clone() else {
            // No path: there is no revision to compare, so the backend answers every time.
            return match self.reload_from_storage_async(options).await {
                Ok(data) => Ok(data),
                Err(_) if options.is_none() => Ok(self.snapshot()),
                Err(error) => Err(error),
            };
        };
        let revision = get_file_revision(&auth_path);
        {
            let state = self.read_state.lock().expect("auth read state lock");
            if revision.is_some() && revision == state.revision {
                return Ok(state.data.clone());
            }
        }
        match self.reload_from_storage_async(options).await {
            Ok(data) => Ok(data),
            Err(_) if options.is_none() => Ok(self.snapshot()),
            Err(error) => Err(error),
        }
    }

    /// `read`: the stored credential, with a `!command` key resolved.
    pub async fn read(
        &self,
        provider_id: &str,
        options: Option<&AuthOperationOptions>,
    ) -> Result<Option<Credential>, ModelsError> {
        let data = self.read_latest_data(options).await?;
        if let Some(options) = options {
            options.check()?;
        }
        let Some(value) = data.get(provider_id) else {
            return Ok(None);
        };
        let credential = credential_from_json(provider_id, value)?;
        Ok(Some(resolve_read_credential(&self.cache, credential)))
    }

    /// `modify`: one read-modify-write under the lock, answering the credential now stored.
    ///
    /// A mutation that answers `None` leaves the entry alone, which is the original's
    /// `if (next === undefined)`: the result is then the credential that was already there, and the
    /// revision the lock saw is recorded because nothing was written. After a write the revision is
    /// cleared, so the next read observes the file the write produced.
    pub async fn modify(
        &self,
        provider_id: &str,
        mutation: &dyn CredentialMutation,
        options: Option<&AuthOperationOptions>,
    ) -> Result<Option<Credential>, ModelsError> {
        let auth_path = self.auth_path.clone();
        let provider = provider_id.to_owned();
        let outcome = self
            .storage
            .with_lock_async(
                |content| {
                    let provider = provider.clone();
                    let auth_path = auth_path.clone();
                    async move {
                        let current = parse_storage_data(content.as_deref())?;
                        let previous = match current.get(&provider) {
                            None => None,
                            Some(value) => Some(credential_from_json(&provider, value)?),
                        };
                        let Some(next) = mutation.apply(previous.clone()).await? else {
                            let revision = auth_path.as_deref().and_then(get_file_revision);
                            return Ok(LockResult {
                                result: ModifyOutcome {
                                    result: previous,
                                    latest: current,
                                    revision,
                                    written_key: None,
                                },
                                next: None,
                            });
                        };
                        let mut merged = AuthStorageData::new();
                        for (key, value) in current.iter() {
                            merged.insert(key, value.clone());
                        }
                        merged.insert(provider.clone(), credential_to_json(&next)?);
                        let written_key = match &next {
                            Credential::ApiKey { key: Some(key), .. } => Some(key.clone()),
                            _ => None,
                        };
                        Ok(LockResult {
                            result: ModifyOutcome {
                                result: Some(next),
                                latest: merged.clone(),
                                revision: None,
                                written_key,
                            },
                            next: Some(storage_text(&merged)),
                        })
                    }
                },
                options,
            )
            .await?;
        // The original updates the read state after the lock, then forgets the written key's cached
        // command result: saving a `!command` key, even the same one, runs the command again, which
        // is how signing in to a secrets manager and saving the key again recovers from a failure.
        self.update_read_state(outcome.latest, outcome.revision);
        if let Some(key) = outcome.written_key {
            self.cache.clear_config_value_cache_entry(&key);
        }
        Ok(outcome.result)
    }

    /// `delete`: remove one provider's credential under the lock.
    pub async fn delete(
        &self,
        provider_id: &str,
        options: Option<&AuthOperationOptions>,
    ) -> Result<(), ModelsError> {
        let provider = provider_id.to_owned();
        let data = self
            .storage
            .with_lock_async(
                |content| {
                    let provider = provider.clone();
                    async move {
                        let mut current = parse_storage_data(content.as_deref())?;
                        current.remove(&provider);
                        Ok(LockResult {
                            result: current.clone(),
                            next: Some(storage_text(&current)),
                        })
                    }
                },
                options,
            )
            .await?;
        self.update_read_state(data, None);
        Ok(())
    }

    /// `list`: credential metadata, without resolving configured key values.
    pub async fn list(
        &self,
        options: Option<&AuthOperationOptions>,
    ) -> Result<Vec<CredentialInfo>, ModelsError> {
        let data = self.read_latest_data(options).await?;
        if let Some(options) = options {
            options.check()?;
        }
        Ok(data
            .iter()
            .map(|(provider_id, credential)| CredentialInfo {
                provider_id: provider_id.to_owned(),
                kind: credential
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
            .collect())
    }
}

#[async_trait]
impl CredentialStore for AuthStorage {
    async fn read(&self, provider_id: &str) -> Result<Option<Credential>, ModelsError> {
        AuthStorage::read(self, provider_id, None).await
    }

    async fn list(&self) -> Result<Vec<CredentialInfo>, ModelsError> {
        AuthStorage::list(self, None).await
    }

    async fn modify(
        &self,
        provider_id: &str,
        mutation: &dyn CredentialMutation,
    ) -> Result<Option<Credential>, ModelsError> {
        AuthStorage::modify(self, provider_id, mutation, None).await
    }

    async fn delete(&self, provider_id: &str) -> Result<(), ModelsError> {
        AuthStorage::delete(self, provider_id, None).await
    }
}

/// `readStoredCredential`: one synchronous read, without a store and without resolving a key.
///
/// The CLI uses it before it has a runtime, which is why it takes a path and does no validation
/// beyond the parse: an unreadable or malformed file answers `None` rather than throwing.
#[must_use]
pub fn read_stored_credential(provider_id: &str, auth_path: Option<&str>) -> Option<Credential> {
    let path = auth_path.map_or_else(default_auth_path, str::to_owned);
    let normalized = normalize_path(&path, &PathInputOptions::default());
    let text = std::fs::read_to_string(&normalized).ok()?;
    let parsed = JsonValue::parse(strip_bom(&text)).ok()?;
    let value = parsed.get(provider_id)?;
    credential_from_json(provider_id, value).ok()
}

/// The path [`AuthStorage::create`] uses when the caller omits one, `join(getAgentDir(), "auth.json")`.
#[must_use]
pub fn default_auth_path() -> String {
    get_auth_path(&PackageInfo::defaults())
}

/// The lock path a store on `auth_path` takes, so a test can create or inspect one.
#[must_use]
pub fn auth_lock_path(auth_path: &str) -> PathBuf {
    lock_path_for(&normalize_path(auth_path, &PathInputOptions::default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_file_is_an_empty_map() {
        assert!(parse_storage_data(None).unwrap().is_empty());
        assert!(parse_storage_data(Some("")).unwrap().is_empty());
    }

    #[test]
    fn a_bom_is_stripped_before_the_parse() {
        let data = parse_storage_data(Some("\u{feff}{\"p\":{\"type\":\"oauth\"}}")).unwrap();
        assert!(data.contains_key("p"));
    }

    #[test]
    fn a_top_level_array_is_refused() {
        let error = parse_storage_data(Some("[]")).expect_err("an array is not a map");
        assert_eq!(error.message, INVALID_AUTH_FILE_MESSAGE);
    }

    #[test]
    fn an_api_key_with_a_numeric_key_is_invalid() {
        let value = JsonValue::parse(r#"{"type":"api_key","key":1}"#).unwrap();
        let error = validate_credential("p", &value).expect_err("a numeric key is invalid");
        assert_eq!(
            error.message,
            "Invalid auth.json credential for provider \"p\""
        );
    }

    #[test]
    fn an_api_key_may_omit_its_key_and_carry_a_string_env() {
        let value = JsonValue::parse(r#"{"type":"api_key","env":{"A":"1"}}"#).unwrap();
        validate_credential("p", &value).expect("a keyless credential with env is valid");
        let value = JsonValue::parse(r#"{"type":"api_key","env":{"A":1}}"#).unwrap();
        assert!(validate_credential("p", &value).is_err());
    }

    #[test]
    fn an_oauth_entry_needs_all_three_members() {
        let value =
            JsonValue::parse(r#"{"type":"oauth","access":"a","refresh":"r","expires":1}"#).unwrap();
        validate_credential("p", &value).expect("a complete token set is valid");
        let value = JsonValue::parse(r#"{"type":"oauth","access":"a","refresh":"r"}"#).unwrap();
        assert!(validate_credential("p", &value).is_err());
    }

    #[test]
    fn a_lock_directory_that_exists_is_held() {
        let dir = std::env::temp_dir().join(format!("dpi-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.lock");
        let guard = LockGuard::acquire(&path).expect("the first lock is taken");
        assert!(guard.is_held());
        assert_eq!(LockGuard::acquire(&path).err(), Some(LockError::Locked));
        guard.release();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
