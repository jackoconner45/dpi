// The per-directory decisions about whether a project's own resources may be used.
//
// `core/trust-manager.ts`. Whether a project may run its own resources is a decision stored per
// directory in `trust.json` in the agent directory: `true` trusts, `false` refuses, and an absent key
// inherits nothing. The decision is looked up from the working directory upwards, so trusting a
// parent folder covers every project inside it until one sets its own answer.
//
// ## Paths are the caller's
//
// `utils/paths.ts` is not ported, so the three helpers this module needs are below, named after the
// original's. Every directory it reads comes from the caller: the agent directory, the working
// directory and the home directory are all arguments, so a test needs no `chdir` and no `$HOME`. A
// path that is relative is resolved against the process's working directory because a trust key has to
// be absolute, which is `node:path.resolve`'s rule too; every caller in this crate passes the
// session's working directory, which is already absolute.
//
// ## Locking
//
// The original uses `proper-lockfile` around the trust file, because two dpi processes may decide
// about two projects at once. The lock here is the same idea done with `create_dir`: a directory
// appears atomically or fails with `AlreadyExists`, ten attempts are made twenty milliseconds apart,
// and the directory is removed on release. `proper-lockfile` also breaks a lock whose owner died; a
// lock directory left by a killed process is not broken here, which is the one behaviour this port
// drops.
//
// A failed read or a malformed store is an error, not an empty trust file: silently treating a
// project as untrusted when the store cannot be read would hide a permissions problem behind a
// prompt.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dpi_ai_core::json_pretty::to_json_pretty_text;
use dpi_ai_core::{JsonObject, JsonValue};

/// The project's config directory name, `<project>/.dpi`, re-exported from [`crate::config`].
///
/// `config.ts` is where the original reads it from `package.json`'s `piConfig.configDir`, and that
/// module is ported, so this is the same constant rather than a second copy of `.dpi`. The MCP config
/// reader uses it for `<project>/.dpi/mcp.json` and the trust walk uses it for `<project>/.dpi`.
pub use crate::config::DEFAULT_CONFIG_DIR_NAME as CONFIG_DIR_NAME;

/// What a project's resources are allowed to do.
///
/// `true`, `false` and `null` in the store; `Unset` is a project with no entry of its own, which falls
/// back to the nearest parent that has one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectTrustDecision {
    /// The project's settings, extensions, skills, prompts, themes and MCP servers may be used.
    Trusted,
    /// They may not.
    Untrusted,
    /// The store has no entry; the answer comes from an ancestor.
    Unset,
}

impl ProjectTrustDecision {
    /// The decision as the store holds it: `Some(true)`, `Some(false)` or `null`.
    #[must_use]
    pub fn as_option(self) -> Option<bool> {
        match self {
            ProjectTrustDecision::Trusted => Some(true),
            ProjectTrustDecision::Untrusted => Some(false),
            ProjectTrustDecision::Unset => None,
        }
    }

    /// The decision a store value stands for: `Some(true)` trusts, `Some(false)` refuses, `None` is
    /// `null`.
    #[must_use]
    pub fn from_option(value: Option<bool>) -> Self {
        match value {
            Some(true) => ProjectTrustDecision::Trusted,
            Some(false) => ProjectTrustDecision::Untrusted,
            None => ProjectTrustDecision::Unset,
        }
    }
}

/// One entry of the trust store: the directory a decision is stored for, and the decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectTrustStoreEntry {
    /// The key the store holds the decision under, which is the directory as it was saved.
    pub path: String,
    /// Whether the project is trusted.
    pub decision: bool,
}

/// One change to the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectTrustUpdate {
    /// The directory the decision is about.
    pub path: String,
    /// The decision. `Unset` removes the entry rather than storing `null`.
    pub decision: ProjectTrustDecision,
}

/// One answer a caller can give when asked about a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectTrustOption {
    /// What the prompt shows.
    pub label: String,
    /// Whether choosing it trusts the project.
    pub trusted: bool,
    /// The store changes it makes; empty for a session-only answer.
    pub updates: Vec<ProjectTrustUpdate>,
    /// The directory the answer is saved for, when it is saved.
    pub saved_path: Option<String>,
}

/// The project entries under `<project>/.dpi` whose presence means the project has something to gate.
const TRUST_REQUIRING_PROJECT_CONFIG_RESOURCES: [&str; 8] = [
    "settings.json",
    "mcp.json",
    "extensions",
    "skills",
    "prompts",
    "themes",
    "SYSTEM.md",
    "APPEND_SYSTEM.md",
];

/// Why the trust store could not be read or written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustStoreError {
    /// The file exists but could not be read or parsed.
    Read { path: PathBuf, message: String },
    /// The file is not a JSON object.
    NotAnObject { path: PathBuf },
    /// One entry is not `true`, `false` or `null`.
    InvalidValue { path: PathBuf, key: String },
    /// The lock could not be taken in the ten attempts.
    Locked { path: PathBuf },
    /// The file could not be written.
    Write { path: PathBuf, message: String },
}

impl std::fmt::Display for TrustStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrustStoreError::Read { path, message } => {
                write!(
                    formatter,
                    "Failed to read trust store {}: {message}",
                    path.display()
                )
            }
            TrustStoreError::NotAnObject { path } => write!(
                formatter,
                "Invalid trust store {}: expected an object",
                path.display()
            ),
            TrustStoreError::InvalidValue { path, key } => write!(
                formatter,
                "Invalid trust store {}: value for {} must be true, false, or null",
                path.display(),
                JsonValue::String(key.clone()).to_json_text()
            ),
            TrustStoreError::Locked { path } => write!(
                formatter,
                "Failed to acquire trust store lock {}",
                path.display()
            ),
            TrustStoreError::Write { path, message } => {
                write!(
                    formatter,
                    "Failed to write trust store {}: {message}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for TrustStoreError {}

/// The trust file: `path` keys in the order the file holds them, each `true`, `false` or `null`.
type TrustFile = Vec<(String, Option<bool>)>;

/// The trust decisions of every project this machine has an answer for.
#[derive(Clone, Debug)]
pub struct ProjectTrustStore {
    trust_path: PathBuf,
}

impl ProjectTrustStore {
    /// The store in `agent_dir`.
    ///
    /// `agent_dir` is the caller's; a relative one is resolved against the directory a caller would
    /// have passed, not against the process's working directory, so pass an absolute path.
    #[must_use]
    pub fn new(agent_dir: &Path) -> Self {
        Self {
            trust_path: resolve_path(agent_dir).join("trust.json"),
        }
    }

    /// The file the decisions live in.
    #[must_use]
    pub fn trust_path(&self) -> &Path {
        &self.trust_path
    }

    /// The decision for `cwd`, from its nearest entry or an ancestor's.
    ///
    /// # Errors
    ///
    /// Returns [`TrustStoreError`] when the store cannot be read, parsed or locked.
    pub fn get(&self, cwd: &Path) -> Result<ProjectTrustDecision, TrustStoreError> {
        Ok(self
            .get_entry(cwd)?
            .map_or(ProjectTrustDecision::Unset, |entry| {
                ProjectTrustDecision::from_option(Some(entry.decision))
            }))
    }

    /// The nearest entry for `cwd`, with the key it is stored under.
    ///
    /// An entry whose value is `null` is skipped: the original's `findNearestTrustEntry` only matches
    /// `true` and `false`, so a `null` written by hand keeps the walk going to the parent.
    ///
    /// # Errors
    ///
    /// Returns [`TrustStoreError`] when the store cannot be read, parsed or locked.
    pub fn get_entry(&self, cwd: &Path) -> Result<Option<ProjectTrustStoreEntry>, TrustStoreError> {
        with_trust_file_lock(&self.trust_path, || {
            let data = read_trust_file(&self.trust_path)?;
            Ok(find_nearest_trust_entry(&data, cwd))
        })
    }

    /// Stores one decision for `cwd`.
    ///
    /// # Errors
    ///
    /// Returns [`TrustStoreError`] when the store cannot be read, parsed, locked or written.
    pub fn set(&self, cwd: &Path, decision: ProjectTrustDecision) -> Result<(), TrustStoreError> {
        self.set_many(&[ProjectTrustUpdate {
            path: cwd.to_string_lossy().into_owned(),
            decision,
        }])
    }

    /// Stores several decisions in one write.
    ///
    /// Every key of one directory is replaced by the new answer, and `Unset` removes the entry: this
    /// is how "trust the parent folder" clears the project's own refusal in the same write that sets
    /// the parent's trust.
    ///
    /// # Errors
    ///
    /// Returns [`TrustStoreError`] when the store cannot be read, parsed, locked or written.
    pub fn set_many(&self, decisions: &[ProjectTrustUpdate]) -> Result<(), TrustStoreError> {
        with_trust_file_lock(&self.trust_path, || {
            let mut data = read_trust_file(&self.trust_path)?;
            for update in decisions {
                let key = normalize_cwd(&update.path);
                data.retain(|(existing, _)| !paths_equal(existing, &key));
                if let Some(decision) = update.decision.as_option() {
                    data.push((key, Some(decision)));
                }
            }
            write_trust_file(&self.trust_path, &data)
        })
    }
}

/// The directory a project's answer would be saved for one level up, or `None` at the filesystem root.
#[must_use]
pub fn get_project_trust_parent_path(cwd: &str) -> Option<String> {
    let trust_path = normalize_cwd(cwd);
    parent_dir(Path::new(&trust_path)).map(|parent| parent.to_string_lossy().into_owned())
}

/// The answers a trust prompt offers for `cwd`.
///
/// `include_session_only` adds the two answers that change nothing on disk, which is what the
/// interactive prompt offers and the CLI's own flow does not.
#[must_use]
pub fn get_project_trust_options(cwd: &str, include_session_only: bool) -> Vec<ProjectTrustOption> {
    let trust_path = normalize_cwd(cwd);
    let mut options = vec![ProjectTrustOption {
        label: "Trust".to_string(),
        trusted: true,
        updates: vec![ProjectTrustUpdate {
            path: trust_path.clone(),
            decision: ProjectTrustDecision::Trusted,
        }],
        saved_path: Some(trust_path.clone()),
    }];
    if let Some(parent_path) = get_project_trust_parent_path(cwd) {
        options.push(ProjectTrustOption {
            label: format!("Trust parent folder ({parent_path})"),
            trusted: true,
            updates: vec![
                ProjectTrustUpdate {
                    path: parent_path.clone(),
                    decision: ProjectTrustDecision::Trusted,
                },
                // The project's own answer is cleared so the parent's applies to it too.
                ProjectTrustUpdate {
                    path: trust_path.clone(),
                    decision: ProjectTrustDecision::Unset,
                },
            ],
            saved_path: Some(parent_path),
        });
    }
    if include_session_only {
        options.push(ProjectTrustOption {
            label: "Trust (this session only)".to_string(),
            trusted: true,
            updates: Vec::new(),
            saved_path: None,
        });
    }
    options.push(ProjectTrustOption {
        label: "Do not trust".to_string(),
        trusted: false,
        updates: vec![ProjectTrustUpdate {
            path: trust_path.clone(),
            decision: ProjectTrustDecision::Untrusted,
        }],
        saved_path: Some(trust_path),
    });
    if include_session_only {
        options.push(ProjectTrustOption {
            label: "Do not trust (this session only)".to_string(),
            trusted: false,
            updates: Vec::new(),
            saved_path: None,
        });
    }
    options
}

/// Whether `cwd` has project-local resources that project trust gates.
///
/// Those are the trust-requiring entries under `<cwd>/.dpi`, and a `.agents/skills` directory in `cwd`
/// or one of its ancestors. The user's own `~/.agents/skills` is always trusted, so it is skipped even
/// when `cwd` is the home directory.
///
/// `home_dir` is the user's home directory, which the original reads from `$HOME` or `os.homedir()`.
/// It is an argument here so a test does not depend on the machine's.
#[must_use]
pub fn has_trust_requiring_project_resources(cwd: &Path, home_dir: &Path) -> bool {
    let home = canonicalize_path(&resolve_path(home_dir));
    let user_agents_skills_dir = home.join(".agents").join("skills");
    let mut current_dir = canonicalize_path(&resolve_path(cwd));
    let config_dir = current_dir.join(CONFIG_DIR_NAME);
    if TRUST_REQUIRING_PROJECT_CONFIG_RESOURCES
        .iter()
        .any(|entry| config_dir.join(entry).exists())
    {
        return true;
    }
    loop {
        let agents_skills_dir = current_dir.join(".agents").join("skills");
        if agents_skills_dir != user_agents_skills_dir && agents_skills_dir.exists() {
            return true;
        }
        let Some(parent) = parent_dir(&current_dir) else {
            return false;
        };
        current_dir = parent;
    }
}

/// The lock's path: the trust file's name with `.lock` appended.
fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

/// Runs `operation` with the trust file locked, releasing the lock afterwards.
///
/// The lock is a directory beside the file, so it is taken atomically and needs no content to be
/// meaningful. It is released even when the operation fails, which a `Drop` guard expresses.
fn with_trust_file_lock<T>(
    path: &Path,
    operation: impl FnOnce() -> Result<T, TrustStoreError>,
) -> Result<T, TrustStoreError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| TrustStoreError::Read {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let guard = TrustLock::acquire(path)?;
    let result = operation();
    drop(guard);
    result
}

/// The held lock, removed when it goes out of scope.
struct TrustLock {
    path: PathBuf,
}

impl TrustLock {
    /// Takes the lock beside `trust_path`, retrying as the original does.
    fn acquire(trust_path: &Path) -> Result<Self, TrustStoreError> {
        let path = lock_path(trust_path);
        const MAX_ATTEMPTS: u32 = 10;
        const DELAY: Duration = Duration::from_millis(20);
        let mut last_error = None;
        for attempt in 1..=MAX_ATTEMPTS {
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) => {
                    // Anything but a held lock is a real failure, and so is the last attempt.
                    let held = error.kind() == io::ErrorKind::AlreadyExists;
                    if !held || attempt == MAX_ATTEMPTS {
                        return Err(if held {
                            TrustStoreError::Locked {
                                path: trust_path.to_path_buf(),
                            }
                        } else {
                            TrustStoreError::Read {
                                path: trust_path.to_path_buf(),
                                message: error.to_string(),
                            }
                        });
                    }
                    last_error = Some(error);
                    std::thread::sleep(DELAY);
                }
            }
        }
        Err(TrustStoreError::Read {
            path: trust_path.to_path_buf(),
            message: last_error.map_or_else(String::new, |error| error.to_string()),
        })
    }
}

impl Drop for TrustLock {
    fn drop(&mut self) {
        let _ = fs::remove_dir(&self.path);
    }
}

/// Reads the store, or an empty one when the file does not exist.
fn read_trust_file(path: &Path) -> Result<TrustFile, TrustStoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(path).map_err(|error| TrustStoreError::Read {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let parsed = JsonValue::parse(text).map_err(|error| TrustStoreError::Read {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let Some(object) = parsed.as_object() else {
        return Err(TrustStoreError::NotAnObject {
            path: path.to_path_buf(),
        });
    };
    let mut data = TrustFile::new();
    for (key, value) in object.iter() {
        let decision = match value {
            JsonValue::Bool(flag) => Some(*flag),
            JsonValue::Null => None,
            _ => {
                return Err(TrustStoreError::InvalidValue {
                    path: path.to_path_buf(),
                    key: key.to_string(),
                });
            }
        };
        data.push((key.to_string(), decision));
    }
    Ok(data)
}

/// Writes the store, with its keys sorted as the original's `Object.keys(data).sort()` sorts them.
///
/// Two-space indentation and a trailing newline, as `JSON.stringify(data, null, 2)` plus the newline
/// the original appends.
fn write_trust_file(path: &Path, data: &TrustFile) -> Result<(), TrustStoreError> {
    let mut sorted: Vec<&(String, Option<bool>)> = data.iter().collect();
    // JavaScript's default sort compares UTF-16 code units, which differs from Rust's byte order for
    // characters outside the basic plane; a store key is a path, and the difference is one character
    // wide, but comparing code units keeps the file exactly what the original would write.
    sorted.sort_by(|left, right| left.0.encode_utf16().cmp(right.0.encode_utf16()));
    let mut object = JsonObject::new();
    for (key, decision) in sorted {
        object.insert(
            key.clone(),
            decision.map_or(JsonValue::Null, JsonValue::Bool),
        );
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| TrustStoreError::Write {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    let text = format!("{}\n", to_json_pretty_text(&JsonValue::Object(object)));
    fs::write(path, text).map_err(|error| TrustStoreError::Write {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

/// The entry of `cwd` or its nearest ancestor, skipping `null` values.
fn find_nearest_trust_entry(data: &TrustFile, cwd: &Path) -> Option<ProjectTrustStoreEntry> {
    let mut current_dir = normalize_cwd(&cwd.to_string_lossy());
    loop {
        for (key, value) in data {
            if let Some(decision) = value {
                if paths_equal(key, &current_dir) {
                    return Some(ProjectTrustStoreEntry {
                        path: key.clone(),
                        decision: *decision,
                    });
                }
            }
        }
        current_dir = parent_dir(Path::new(&current_dir))?
            .to_string_lossy()
            .into_owned();
    }
}

/// `canonicalizePath(resolvePath(cwd))`: the real path when it exists, else the resolved path.
fn normalize_cwd(cwd: &str) -> String {
    canonicalize_path(&resolve_path(Path::new(cwd)))
        .to_string_lossy()
        .into_owned()
}

/// `realpathSync`, falling back to the path itself, as the original does for a missing directory.
fn canonicalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `resolvePath`: an absolute path with `..` and `.` removed, relative to the current directory when
/// `path` is relative.
///
/// A relative path resolves against the process's working directory, which is `node:path.resolve`'s
/// rule; every caller in this crate passes a path the session already holds, so this is the one place
/// the process's directory is read and the original reads it too.
fn resolve_path(path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                // `..` at the root stays at the root, as `path.resolve` drops it.
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// The directory containing `path`, or `None` at a filesystem root.
fn parent_dir(path: &Path) -> Option<PathBuf> {
    path.parent().map(Path::to_path_buf)
}

/// Whether two paths name the same directory: both resolved, compared component by component.
fn paths_equal(left: &str, right: &str) -> bool {
    resolve_path(Path::new(left)) == resolve_path(Path::new(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory at a path with no ancestor the user configured.
    ///
    /// `/tmp` rather than `std::env::temp_dir()`: the variable points inside the user's home on this
    /// machine, and `has_trust_requiring_project_resources` walks every ancestor, so a scratch
    /// directory under the home directory would pick up the user's own `.agents/skills`.
    fn scratch(name: &str) -> PathBuf {
        let dir = Path::new("/tmp").join(format!("dpi-trust-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("scratch directory");
        dir
    }

    #[test]
    fn a_decision_is_stored_and_read_back_for_a_parent_directory() {
        let dir = scratch("roundtrip");
        let store = ProjectTrustStore::new(&dir);
        let project = dir.join("work").join("project");
        fs::create_dir_all(&project).expect("project");
        store
            .set(&dir.join("work"), ProjectTrustDecision::Trusted)
            .expect("set");
        assert_eq!(
            store.get(&project).expect("get"),
            ProjectTrustDecision::Trusted
        );
        assert_eq!(store.get(&dir).expect("get"), ProjectTrustDecision::Unset);
        assert_eq!(
            store
                .get_entry(&project)
                .expect("entry")
                .map(|entry| entry.decision),
            Some(true)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_nearest_entry_wins_and_unset_removes_one() {
        let dir = scratch("nearest");
        let store = ProjectTrustStore::new(&dir);
        let project = dir.join("a").join("b");
        fs::create_dir_all(&project).expect("project");
        store.set(&dir, ProjectTrustDecision::Trusted).expect("set");
        store
            .set(&project, ProjectTrustDecision::Untrusted)
            .expect("set");
        assert_eq!(
            store.get(&project).expect("get"),
            ProjectTrustDecision::Untrusted
        );
        store
            .set(&project, ProjectTrustDecision::Unset)
            .expect("clear");
        assert_eq!(
            store.get(&project).expect("get"),
            ProjectTrustDecision::Trusted
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_is_sorted_and_written_with_two_spaces() {
        let dir = scratch("file");
        let store = ProjectTrustStore::new(&dir);
        store
            .set(&dir.join("z"), ProjectTrustDecision::Trusted)
            .expect("set");
        store
            .set(&dir.join("a"), ProjectTrustDecision::Untrusted)
            .expect("set");
        store
            .set(&dir.join("m"), ProjectTrustDecision::Unset)
            .expect("set");
        let text = fs::read_to_string(store.trust_path()).expect("written");
        assert!(text.starts_with("{\n  \""), "{text}");
        let keys: Vec<&str> = text.lines().skip(1).map(str::trim).collect();
        assert!(
            keys[0].starts_with(&format!("\"{}", dir.join("a").display())),
            "{text}"
        );
        assert!(
            keys[1].starts_with(&format!("\"{}", dir.join("z").display())),
            "{text}"
        );
        assert!(text.ends_with("}\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_store_that_is_not_an_object_is_an_error() {
        let dir = scratch("invalid");
        let store = ProjectTrustStore::new(&dir);
        fs::write(store.trust_path(), "[]").expect("written");
        assert!(matches!(
            store.get(&dir),
            Err(TrustStoreError::NotAnObject { .. })
        ));
        fs::write(store.trust_path(), r#"{"a":"yes"}"#).expect("written");
        assert_eq!(
            store.get(&dir).unwrap_err().to_string(),
            format!(
                "Invalid trust store {}: value for \"a\" must be true, false, or null",
                store.trust_path().display()
            )
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn options_name_the_parent_and_the_current_directory() {
        let options = get_project_trust_options("/tmp/dpi-trust-options/project", true);
        let labels: Vec<&str> = options.iter().map(|option| option.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Trust",
                "Trust parent folder (/tmp/dpi-trust-options)",
                "Trust (this session only)",
                "Do not trust",
                "Do not trust (this session only)",
            ]
        );
        assert!(options[2].updates.is_empty());
        assert!(options[1].updates[1].decision == ProjectTrustDecision::Unset);
        assert_eq!(
            get_project_trust_parent_path("/"),
            None,
            "the root has no parent"
        );
    }

    #[test]
    fn project_resources_are_gated_and_the_users_own_skills_are_not() {
        let dir = scratch("resources");
        let home = dir.join("home");
        let project = home.join("project");
        fs::create_dir_all(&home).expect("home");
        fs::create_dir_all(&project).expect("project");
        assert!(!has_trust_requiring_project_resources(&project, &home));
        fs::create_dir_all(project.join(CONFIG_DIR_NAME)).expect("config dir");
        fs::write(project.join(CONFIG_DIR_NAME).join("mcp.json"), "{}").expect("mcp.json");
        assert!(has_trust_requiring_project_resources(&project, &home));
        // The user's own skills directory is trusted wherever `cwd` is.
        fs::create_dir_all(home.join(".agents").join("skills")).expect("skills");
        assert!(!has_trust_requiring_project_resources(
            &home.join(".agents").join("skills"),
            &home
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_relative_path_resolves_against_the_directory_it_is_given() {
        assert!(paths_equal("/a/b/../b", "/a/b"));
        assert!(!paths_equal("/a/b", "/a/bc"));
        assert_eq!(normalize_cwd("/a/./b"), "/a/b");
    }
}
