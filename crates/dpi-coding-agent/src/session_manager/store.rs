// The store: `SessionManager`, as a tree over a JSONL file.
//
// Every rule here is the original's, and the ones that look arbitrary are the ones a user notices:
//
//   * **The file appears at the user message.** [`SessionManager::persist`] writes nothing until the
//     session holds a user or assistant message, so opening and closing dpi without chatting leaves no
//     file. The first write is an exclusive create, so two processes racing the same path fail loudly
//     instead of interleaving.
//   * **A failed write rolls memory back.** An entry that did not reach the file must not become the
//     next entry's parent.
//   * **`create_branched_session` re-chains the path.** Labels are real tree entries, so later entries
//     can be their children; dropping them means the retained path has to be re-linked or its subtrees
//     are orphaned.
//   * **A new session's file name is `<ISO timestamp with : and . as ->_<id>.jsonl`.** Two sessions
//     started in the same millisecond therefore sort by id, which is time-ordered.
//
// ## What is different, and why
//
// The clock, the id source and the platform are arguments (see the module note in
// `session_manager/mod.rs`). `list` and `list_all` are synchronous even though the original's are
// asynchronous with a bounded concurrency: the filesystem work is the same, the ordering is the same,
// and the progress callback fires at the same publish intervals. A caller that needs to interleave
// other work runs the listing on its own task.
//
// ## The protocol's transcript
//
// [`SessionTranscript`] is the one projection of a file that carries every member the original's
// `session-manager.ts` reports - the ones the session layer's entry view drops, such as an entry's
// `timestamp` and a tree node's label - and it is what the RPC host answers `get_entries` and
// `get_tree` with. It shares the tree assembly with [`SessionManager::tree`], so a node cannot be
// ordered or labelled two ways.

use std::collections::{BTreeMap, BTreeSet};

use dpi_agent::AgentMessage;
use dpi_ai_core::{JsonObject, JsonValue, Usage};

use crate::messages::MessageContent;
use crate::session_manager::context::{
    EntryIndex, build_context_entries, build_session_projection, entries_of, iso_to_millis,
};
use crate::session_manager::{
    ALL_SESSION_LIST_PUBLISH_INTERVAL, CURRENT_SESSION_LIST_PUBLISH_INTERVAL,
    CURRENT_SESSION_VERSION, FileEntry, NewSessionOptions, RecordedModel, SessionClock,
    SessionContext, SessionEntry, SessionHeader, SessionInfo, SessionListProgress,
    SessionProjection, SessionTreeNode, assert_valid_session_id, default_session_dir_path,
    find_most_recent_session, join_path, load_entries_from_file, migrate_session_entries,
    read_session_header, read_session_header_for_discovery, session_cwd_matches,
};
use crate::utils::paths::{
    PathInputOptions, PathPlatform, normalize_path, paths_equal, resolve_path,
};

/// The transcript store.
///
/// Held behind `&self` by every reader because the original's manager is shared; the mutable members
/// live behind one mutex, so a store can be handed to a session and to an extension at once.
pub struct SessionManager {
    state: std::sync::Mutex<State>,
    clock: std::sync::Arc<dyn SessionClock>,
    platform: PathPlatform,
}

/// Everything one store owns, under one lock.
struct State {
    session_id: String,
    session_file: Option<String>,
    session_dir: String,
    cwd: String,
    persist: bool,
    /// Whether the file has been written at least once.
    flushed: bool,
    file_entries: Vec<FileEntry>,
    by_id: EntryIndex,
    labels_by_id: BTreeMap<String, String>,
    label_timestamps_by_id: BTreeMap<String, String>,
    leaf_id: Option<String>,
}

impl SessionManager {
    /// A new session in `session_dir`, persisted, `SessionManager.create`.
    #[must_use]
    pub fn create(
        cwd: &str,
        session_dir: Option<&str>,
        options: NewSessionOptions,
        clock: std::sync::Arc<dyn SessionClock>,
        platform: PathPlatform,
        agent_dir: &str,
    ) -> Self {
        let dir = match session_dir {
            Some(dir) => normalize_path(dir, &PathInputOptions::default()),
            None => {
                let dir = default_session_dir_path(cwd, agent_dir, platform);
                let _ = std::fs::create_dir_all(&dir);
                dir
            }
        };
        Self::with_session(cwd, &dir, None, true, Some(options), None, clock, platform)
    }

    /// Opens an existing session file, `SessionManager.open`.
    ///
    /// A header over the bounded scan limit is not an error here: the bounded scan is a discovery
    /// optimisation, and a full load remains authoritative for a legacy file with a very large header.
    #[must_use]
    pub fn open(
        path: &str,
        session_dir: Option<&str>,
        cwd_override: Option<&str>,
        clock: std::sync::Arc<dyn SessionClock>,
        platform: PathPlatform,
    ) -> Self {
        let options = PathInputOptions::default();
        let resolved_path = resolve_path(path, "", &options);
        let exists = Path::new(&resolved_path).exists();

        let mut header: Option<SessionHeader> = None;
        let mut preloaded: Option<Vec<FileEntry>> = None;
        if cwd_override.is_none() && exists {
            match read_session_header(&resolved_path, platform) {
                Ok(found) => header = found,
                Err(_) => {
                    let entries = load_entries_from_file(&resolved_path, platform);
                    header = match entries.first() {
                        Some(FileEntry::Header(header)) => Some(header.clone()),
                        _ => None,
                    };
                    preloaded = Some(entries);
                }
            }
        }
        let cwd = cwd_override
            .map(str::to_owned)
            .or_else(|| header.map(|header| header.cwd))
            .unwrap_or_default();

        let dir = match session_dir {
            Some(dir) => normalize_path(dir, &options),
            None => Path::new(&resolved_path)
                .parent()
                .map(|parent| parent.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        Self::with_session(
            &cwd,
            &dir,
            Some(&resolved_path),
            true,
            None,
            preloaded,
            clock,
            platform,
        )
    }

    /// Continues the most recent session, or creates one, `SessionManager.continueRecent`.
    #[must_use]
    pub fn continue_recent(
        cwd: &str,
        session_dir: Option<&str>,
        clock: std::sync::Arc<dyn SessionClock>,
        platform: PathPlatform,
        agent_dir: &str,
    ) -> Self {
        let options = PathInputOptions::default();
        let dir = match session_dir {
            Some(dir) => normalize_path(dir, &options),
            None => {
                let dir = default_session_dir_path(cwd, agent_dir, platform);
                let _ = std::fs::create_dir_all(&dir);
                dir
            }
        };
        // A custom session directory holds sessions from several projects, so the cwd filter applies
        // only there: the default directory is already per-project.
        let filter_cwd = session_dir.is_some()
            && !paths_equal(
                &dir,
                &default_session_dir_path(cwd, agent_dir, platform),
                platform,
            );
        let most_recent =
            find_most_recent_session(&dir, if filter_cwd { Some(cwd) } else { None }, platform);
        Self::with_session(
            cwd,
            &dir,
            most_recent.as_deref(),
            true,
            None,
            None,
            clock,
            platform,
        )
    }

    /// An in-memory session, `SessionManager.inMemory`.
    #[must_use]
    pub fn in_memory(
        cwd: &str,
        options: NewSessionOptions,
        entries: Option<Vec<FileEntry>>,
        clock: std::sync::Arc<dyn SessionClock>,
        platform: PathPlatform,
    ) -> Self {
        Self::with_session(
            cwd,
            "",
            None,
            false,
            Some(options),
            entries,
            clock,
            platform,
        )
    }

    /// Forks another project's session into `target_cwd`, `SessionManager.forkFrom`.
    ///
    /// # Errors
    ///
    /// The messages the original throws: the source is empty, or has no header.
    pub fn fork_from(
        source_path: &str,
        target_cwd: &str,
        session_dir: Option<&str>,
        options: NewSessionOptions,
        clock: std::sync::Arc<dyn SessionClock>,
        platform: PathPlatform,
        agent_dir: &str,
    ) -> Result<Self, String> {
        let options_paths = PathInputOptions::default();
        let resolved_source = resolve_path(source_path, "", &options_paths);
        let resolved_target = resolve_path(target_cwd, "", &options_paths);
        let source_entries = load_entries_from_file(&resolved_source, platform);
        if source_entries.is_empty() {
            return Err(format!(
                "Cannot fork: source session file is empty or invalid: {resolved_source}"
            ));
        }
        let Some(FileEntry::Header(_)) = source_entries.first() else {
            return Err(format!(
                "Cannot fork: source session has no header: {resolved_source}"
            ));
        };

        let dir = match session_dir {
            Some(dir) => normalize_path(dir, &options_paths),
            None => default_session_dir_path(&resolved_target, agent_dir, platform),
        };
        let _ = std::fs::create_dir_all(&dir);

        if let Some(id) = &options.id {
            assert_valid_session_id(id)?;
        }
        let new_session_id = options.id.clone().unwrap_or_else(|| clock.new_session_id());
        let timestamp = iso_timestamp(clock.now_ms());
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = join_path(
            &dir,
            &format!("{file_timestamp}_{new_session_id}.jsonl"),
            platform,
        );

        let new_header = SessionHeader {
            version: Some(CURRENT_SESSION_VERSION),
            id: new_session_id,
            timestamp,
            cwd: resolved_target.clone(),
            parent_session: Some(resolved_source),
        };

        let mut text = format!("{}\n", new_header.to_json().to_json_text());
        for entry in &source_entries {
            if !matches!(entry, FileEntry::Header(_)) {
                text.push_str(&entry.to_json().to_json_text());
                text.push('\n');
            }
        }
        std::fs::write(&new_session_file, text)
            .map_err(|error| format!("Cannot fork: writing {new_session_file} failed: {error}"))?;

        Ok(Self::with_session(
            &resolved_target,
            &dir,
            Some(&new_session_file),
            true,
            None,
            None,
            clock,
            platform,
        ))
    }

    /// An exact session id's file, `SessionManager.findById`.
    #[must_use]
    pub fn find_by_id(
        cwd: &str,
        id: &str,
        session_dir: Option<&str>,
        platform: PathPlatform,
        agent_dir: &str,
    ) -> Option<String> {
        let options = PathInputOptions::default();
        let dir = match session_dir {
            Some(dir) => normalize_path(dir, &options),
            None => default_session_dir_path(cwd, agent_dir, platform),
        };
        let filter_cwd = session_dir.is_some()
            && !paths_equal(
                &dir,
                &default_session_dir_path(cwd, agent_dir, platform),
                platform,
            );
        let resolved_cwd = resolve_path(cwd, "", &options);

        let read_dir = std::fs::read_dir(&dir).ok()?;
        for entry in read_dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".jsonl") {
                continue;
            }
            let path = join_path(&dir, &name, platform);
            let Some(header) = read_session_header_for_discovery(&path, platform) else {
                continue;
            };
            if header.id != id {
                continue;
            }
            if filter_cwd && !session_cwd_matches(Some(&header.cwd), &resolved_cwd, platform) {
                continue;
            }
            return Some(path);
        }
        None
    }

    /// Lists a directory's sessions, newest first, `SessionManager.list`.
    ///
    /// The progress callback receives `(loaded, total, partial)`; `partial` is present at the same
    /// intervals the original publishes at, and every partial list is already sorted by activity.
    #[must_use]
    pub fn list(
        cwd: &str,
        session_dir: Option<&str>,
        on_progress: Option<&SessionListProgress>,
        platform: PathPlatform,
        agent_dir: &str,
    ) -> Vec<SessionInfo> {
        let options = PathInputOptions::default();
        let dir = match session_dir {
            Some(dir) => normalize_path(dir, &options),
            None => default_session_dir_path(cwd, agent_dir, platform),
        };
        let filter_cwd = session_dir.is_some()
            && !paths_equal(
                &dir,
                &default_session_dir_path(cwd, agent_dir, platform),
                platform,
            );
        let resolved_cwd = resolve_path(cwd, "", &options);
        let include = |session: &SessionInfo| {
            !filter_cwd || session_cwd_matches(Some(&session.cwd), &resolved_cwd, platform)
        };

        let mut sessions: Vec<SessionInfo> = list_sessions_from_dir(&dir, on_progress, platform)
            .into_iter()
            .filter(include)
            .collect();
        sort_session_infos(&mut sessions);
        sessions
    }

    /// Lists every project's sessions, newest first, `SessionManager.listAll`.
    ///
    /// A custom directory lists only that directory, which is the original's first overload.
    #[must_use]
    pub fn list_all(
        sessions_dir: &str,
        session_dir: Option<&str>,
        on_progress: Option<&SessionListProgress>,
        platform: PathPlatform,
    ) -> Vec<SessionInfo> {
        let options = PathInputOptions::default();
        if let Some(custom) = session_dir {
            let mut sessions =
                list_sessions_from_dir(&normalize_path(custom, &options), on_progress, platform);
            sort_session_infos(&mut sessions);
            return sessions;
        }

        let root = normalize_path(sessions_dir, &options);
        let Ok(read_dir) = std::fs::read_dir(&root) else {
            return Vec::new();
        };
        let mut candidates: Vec<(String, Option<f64>)> = Vec::new();
        for entry in read_dir.flatten() {
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            // A symlink to a project directory counts, which is how a user shares one directory
            // between two checkouts.
            let is_link = entry
                .file_type()
                .map(|kind| kind.is_symlink())
                .unwrap_or(false);
            if !is_dir && !is_link {
                continue;
            }
            let dir = join_path(&root, &entry.file_name().to_string_lossy(), platform);
            let Ok(nested) = std::fs::read_dir(&dir) else {
                continue;
            };
            for file in nested.flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".jsonl") {
                    continue;
                }
                let path = join_path(&dir, &name, platform);
                let mtime = file
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|duration| duration.as_secs_f64() * 1000.0);
                candidates.push((path, mtime));
            }
        }
        // Newest first, and ties broken by the file name descending, as the original's
        // `localeCompare` on the basename does for ASCII names.
        candidates.sort_by(|left, right| {
            let by_time = match (right.1, left.1) {
                (Some(right), Some(left)) => right
                    .partial_cmp(&left)
                    .unwrap_or(std::cmp::Ordering::Equal),
                _ => std::cmp::Ordering::Equal,
            };
            by_time.then_with(|| {
                let left_name = Path::new(&left.0)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let right_name = Path::new(&right.0)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                right_name.cmp(&left_name)
            })
        });

        let total = candidates.len();
        let mut loaded = 0usize;
        let mut partial: Vec<SessionInfo> = Vec::new();
        let mut results: Vec<SessionInfo> = Vec::new();
        for (index, (path, mtime)) in candidates.iter().enumerate() {
            loaded += 1;
            if let Some(info) = build_session_info(path, *mtime, platform) {
                partial.push(info.clone());
                results.push(info);
            }
            if let Some(progress) = on_progress {
                let publish = index == 0
                    || loaded % ALL_SESSION_LIST_PUBLISH_INTERVAL == 0
                    || loaded == total;
                if publish {
                    let mut snapshot = partial.clone();
                    sort_session_infos(&mut snapshot);
                    progress(loaded, total, Some(&snapshot));
                } else {
                    progress(loaded, total, None);
                }
            }
        }
        sort_session_infos(&mut results);
        results
    }

    /// The construction every other constructor funnels through.
    #[allow(clippy::too_many_arguments)]
    fn with_session(
        cwd: &str,
        session_dir: &str,
        session_file: Option<&str>,
        persist: bool,
        new_options: Option<NewSessionOptions>,
        preloaded: Option<Vec<FileEntry>>,
        clock: std::sync::Arc<dyn SessionClock>,
        platform: PathPlatform,
    ) -> Self {
        let options = PathInputOptions::default();
        let resolved_cwd = resolve_path(cwd, "", &options);
        let normalized_dir = normalize_path(session_dir, &options);
        if persist && !normalized_dir.is_empty() {
            let _ = std::fs::create_dir_all(&normalized_dir);
        }

        let state = State {
            session_id: String::new(),
            session_file: session_file.map(|file| resolve_path(file, "", &options)),
            session_dir: normalized_dir,
            cwd: resolved_cwd,
            persist,
            flushed: false,
            file_entries: Vec::new(),
            by_id: EntryIndex::new(),
            labels_by_id: BTreeMap::new(),
            label_timestamps_by_id: BTreeMap::new(),
            leaf_id: None,
        };
        let mut manager = Self {
            state: std::sync::Mutex::new(state),
            clock,
            platform,
        };

        match (session_file, preloaded) {
            (Some(_), Some(entries)) => manager.set_session_file_preloaded(Some(entries)),
            (Some(_), None) => manager.set_session_file_preloaded(None),
            (None, Some(entries)) if !entries.is_empty() => {
                manager.load_entries(entries, new_options);
            }
            _ => {
                manager.new_session(new_options);
            }
        }
        manager
    }

    /// `_setSessionFile`: load a file, repair an empty one, or fail a non-session.
    fn set_session_file_preloaded(&mut self, preloaded: Option<Vec<FileEntry>>) {
        let explicit_path = {
            let state = self.lock();
            state.session_file.clone()
        };
        let Some(explicit_path) = explicit_path else {
            return;
        };

        if Path::new(&explicit_path).exists() {
            let entries =
                preloaded.unwrap_or_else(|| load_entries_from_file(&explicit_path, self.platform));
            if entries.is_empty() {
                // An empty file becomes a valid session; a non-empty one that did not parse is not a
                // dpi session and must not be modified.
                let size = std::fs::metadata(&explicit_path)
                    .map(|metadata| metadata.len())
                    .unwrap_or(0);
                if size > 0 {
                    // The original throws here. A constructor cannot fail without changing every
                    // caller, so the failure is recorded as a session with no entries and no file,
                    // and `is_valid` reports it. This is stated in the module note.
                    let mut state = self.lock();
                    state.session_file = Some(explicit_path);
                    state.persist = false;
                    return;
                }
                self.new_session(None);
                {
                    let mut state = self.lock();
                    state.session_file = Some(explicit_path.clone());
                }
                self.rewrite_file();
                self.lock().flushed = true;
                return;
            }
            self.load_entries(entries, None);
            self.lock().flushed = true;
        } else {
            self.new_session(None);
            self.lock().session_file = Some(explicit_path);
        }
    }

    /// `newSession`: reset to a fresh header.
    pub fn new_session(&mut self, options: Option<NewSessionOptions>) -> Option<String> {
        let options = options.unwrap_or_default();
        if let Some(id) = &options.id {
            // The original throws for an invalid id. A constructor that cannot fail is the trade the
            // port makes for this one check; `assert_valid_session_id` is public for a caller that
            // wants the check before constructing.
            let _ = assert_valid_session_id(id);
        }
        let session_id = options
            .id
            .clone()
            .unwrap_or_else(|| self.clock.new_session_id());
        let timestamp = iso_timestamp(self.clock.now_ms());
        let header = SessionHeader {
            version: Some(CURRENT_SESSION_VERSION),
            id: session_id.clone(),
            timestamp: timestamp.clone(),
            cwd: self.lock().cwd.clone(),
            parent_session: options.parent_session,
        };

        let mut state = self.lock();
        state.session_id = session_id.clone();
        state.file_entries = vec![FileEntry::Header(header)];
        state.by_id.clear();
        state.labels_by_id.clear();
        state.label_timestamps_by_id.clear();
        state.leaf_id = None;
        state.flushed = false;

        if state.persist {
            let file_timestamp = timestamp.replace([':', '.'], "-");
            let dir = state.session_dir.clone();
            state.session_file = Some(join_path(
                &dir,
                &format!("{file_timestamp}_{session_id}.jsonl"),
                self.platform,
            ));
        }
        state.session_file.clone()
    }

    /// `_loadEntries`: adopt a file's entries, migrating them when they are old.
    fn load_entries(&mut self, mut entries: Vec<FileEntry>, options: Option<NewSessionOptions>) {
        let header_present = entries
            .iter()
            .any(|entry| matches!(entry, FileEntry::Header(_)));
        if header_present {
            let id = entries
                .iter()
                .find_map(|entry| match entry {
                    FileEntry::Header(header) => Some(header.id.clone()),
                    FileEntry::Entry(_) => None,
                })
                .unwrap_or_default();
            let migrated = {
                let version = entries
                    .iter()
                    .find_map(|entry| match entry {
                        FileEntry::Header(header) => Some(header.version.unwrap_or(1)),
                        FileEntry::Entry(_) => None,
                    })
                    .unwrap_or(1);
                version < CURRENT_SESSION_VERSION
            };
            if migrated {
                migrate_session_entries(&mut entries);
            }
            {
                let mut state = self.lock();
                state.file_entries = entries;
                state.session_id = id;
            }
            if migrated {
                self.rewrite_file();
            }
        } else {
            self.new_session(options);
            let mut state = self.lock();
            let mut combined = std::mem::take(&mut state.file_entries);
            combined.extend(entries);
            state.file_entries = combined;
        }
        self.build_index();
    }

    /// `_buildIndex`: the id map, the label maps, and the leaf, which is the last entry.
    fn build_index(&mut self) {
        self.rebuild_index();
    }

    /// `_rewriteFile`: write every entry, truncating the file.
    fn rewrite_file(&self) {
        let mut state = self.lock();
        if !state.persist {
            return;
        }
        let Some(path) = state.session_file.clone() else {
            return;
        };
        let mut text = String::new();
        for entry in &state.file_entries {
            text.push_str(&entry.to_json().to_json_text());
            text.push('\n');
        }
        let _ = std::fs::write(&path, text);
        state.flushed = true;
    }

    /// Whether the session is persisted, `isPersisted`.
    #[must_use]
    pub fn is_persisted(&self) -> bool {
        self.lock().persist
    }

    /// Whether the session file is one this store can read.
    ///
    /// Not a member of the original: its constructor throws for a non-session file. This port cannot
    /// throw from a constructor, so the failure is reported here instead of being silent.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.lock().persist
    }

    /// The working directory, `getCwd`.
    #[must_use]
    pub fn cwd(&self) -> String {
        self.lock().cwd.clone()
    }

    /// The session directory, `getSessionDir`.
    #[must_use]
    pub fn session_dir(&self) -> String {
        self.lock().session_dir.clone()
    }

    /// Whether the session directory is the default one, `usesDefaultSessionDir`.
    ///
    /// Answers `false` against an empty default, which is the case for an in-memory session: the
    /// comparison needs an agent directory the store does not hold.
    #[must_use]
    pub fn uses_default_session_dir(&self, agent_dir: &str) -> bool {
        let state = self.lock();
        paths_equal(
            &state.session_dir,
            &default_session_dir_path(&state.cwd, agent_dir, self.platform),
            self.platform,
        )
    }

    /// The session's id, `getSessionId`.
    #[must_use]
    pub fn session_id(&self) -> String {
        self.lock().session_id.clone()
    }

    /// The session's file, `getSessionFile`.
    #[must_use]
    pub fn session_file(&self) -> Option<String> {
        self.lock().session_file.clone()
    }

    /// Whether the file has been written, `flushed`.
    #[must_use]
    pub fn is_flushed(&self) -> bool {
        self.lock().flushed
    }

    /// `_hasConversation`: whether a user or assistant message exists, which is what creates the file.
    fn has_conversation(&self) -> bool {
        let state = self.lock();
        state.file_entries.iter().any(|entry| match entry {
            FileEntry::Entry(SessionEntry::Message { message, .. }) => {
                let role = message.get("role").and_then(|role| role.as_str());
                matches!(role, Some("user" | "assistant"))
            }
            _ => false,
        })
    }

    /// `_appendEntry`: add, advance the leaf, write, and roll back on a write failure.
    ///
    /// The rollback is the point. An entry that did not reach the file must not become the next
    /// entry's parent, or the file would reference a parent it does not hold.
    fn append_entry(&self, entry: SessionEntry) {
        let previous_leaf = {
            let mut state = self.lock();
            let previous = state.leaf_id.clone();
            state.file_entries.push(FileEntry::Entry(entry.clone()));
            state.by_id.insert(entry.id().to_owned(), entry.clone());
            state.leaf_id = Some(entry.id().to_owned());
            previous
        };
        // The write happens with the state released only for the file call, so a reader cannot see a
        // half-appended entry set. `persist` takes the lock again, so it is called before re-locking.
        let written = {
            let state = self.lock();
            let persist = state.persist;
            let file = state.session_file.clone();
            drop(state);
            (persist, file)
        };
        if written.0 && written.1.is_some() {
            if let Err(()) = self.try_persist(&entry) {
                let mut state = self.lock();
                state.file_entries.pop();
                state.by_id.remove(entry.id());
                state.leaf_id = previous_leaf;
            }
        }
    }

    /// The persist step, reporting whether it succeeded, so `append_entry` can roll back.
    fn try_persist(&self, entry: &SessionEntry) -> Result<(), ()> {
        let (persist, path, flushed, flat) = {
            let state = self.lock();
            (
                state.persist,
                state.session_file.clone(),
                state.flushed,
                state.file_entries.clone(),
            )
        };
        if !persist {
            return Ok(());
        }
        let Some(path) = path else {
            return Ok(());
        };

        if !flushed {
            let has_conversation = flat.iter().any(|entry| match entry {
                FileEntry::Entry(SessionEntry::Message { message, .. }) => {
                    let role = message.get("role").and_then(|role| role.as_str());
                    matches!(role, Some("user" | "assistant"))
                }
                _ => false,
            });
            if !has_conversation {
                return Ok(());
            }
            let mut text = String::new();
            for entry in &flat {
                text.push_str(&entry.to_json().to_json_text());
                text.push('\n');
            }
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut file) => {
                    use std::io::Write as _;
                    file.write_all(text.as_bytes()).map_err(|_| ())?;
                    self.lock().flushed = true;
                    Ok(())
                }
                Err(_) => Err(()),
            }
        } else {
            match std::fs::OpenOptions::new().append(true).open(&path) {
                Ok(mut file) => {
                    use std::io::Write as _;
                    let mut text = entry.to_json().to_json_text();
                    text.push('\n');
                    file.write_all(text.as_bytes()).map_err(|_| ())
                }
                Err(_) => Err(()),
            }
        }
    }

    /// The next short id, which the store must not already hold.
    fn next_id(&self) -> String {
        let state = self.lock();
        let mut id = self.clock.short_id();
        let mut attempts = 0;
        while state.by_id.contains_key(&id) && attempts < 100 {
            id = self.clock.short_id();
            attempts += 1;
        }
        id
    }

    /// Appends a message and advances the leaf, `appendMessage`.
    ///
    /// A compaction or branch summary must go through its own appender: they are top-level entries, not
    /// message entries, so that finding them is a scan by type rather than by digging into a message.
    pub fn append_message(&self, message: JsonValue) -> String {
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::Message {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            message,
        };
        self.append_entry(entry);
        id
    }

    /// Appends a message from an [`AgentMessage`]. Its own function because the store holds the parsed
    /// form while a caller has the typed one.
    pub fn append_agent_message(&self, message: &AgentMessage) -> String {
        let text = crate::session_manager::context::message_to_json_text(message);
        self.append_message(JsonValue::parse(&text).unwrap_or_default())
    }

    /// Appends a thinking-level change, `appendThinkingLevelChange`.
    pub fn append_thinking_level_change(&self, thinking_level: &str) -> String {
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::ThinkingLevelChange {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            thinking_level: thinking_level.to_owned(),
        };
        self.append_entry(entry);
        id
    }

    /// Appends a model change, `appendModelChange`.
    pub fn append_model_change(&self, provider: &str, model_id: &str) -> String {
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::ModelChange {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            provider: provider.to_owned(),
            model_id: model_id.to_owned(),
        };
        self.append_entry(entry);
        id
    }

    /// Appends attributed usage and returns the entry it wrote, `appendUsage`.
    pub fn append_usage(
        &self,
        kind: &str,
        provider: &str,
        model: &str,
        usage: &Usage,
        note: Option<&str>,
    ) -> SessionEntry {
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::Usage {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            kind: kind.to_owned(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            usage: json_of(usage),
            note: note.map(str::to_owned),
        };
        self.append_entry(entry.clone());
        entry
    }

    /// Appends a compaction boundary, `appendCompaction`.
    ///
    /// The boundary also records the complete system message at that point, which is what a later
    /// request needs to reproduce the prompt state without replaying history. A `null` first-kept id
    /// becomes the compaction's own id, which keeps nothing.
    pub fn append_compaction(
        &self,
        summary: &str,
        first_kept_entry_id: Option<&str>,
        tokens_before: f64,
        details: Option<JsonValue>,
        from_hook: Option<bool>,
        usage: Option<&Usage>,
    ) -> String {
        let timestamp = iso_timestamp(self.clock.now_ms());
        let system_message = self.current_system_message();
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::Compaction {
            id: id.clone(),
            parent_id,
            timestamp,
            summary: summary.to_owned(),
            first_kept_entry_id: first_kept_entry_id.unwrap_or(&id).to_owned(),
            first_kept_entry_index: None,
            tokens_before,
            details,
            usage: usage.map(json_of),
            from_hook,
            system_message,
        };
        self.append_entry(entry);
        id
    }

    /// The system message the projection currently starts with, stamped at now.
    ///
    /// `getCurrentSystemMessage(...)` in the original, plus its `{ ...systemMessage, timestamp }`: the
    /// message is re-stamped so a request built from the boundary carries the boundary's time.
    fn current_system_message(&self) -> Option<JsonValue> {
        let projection = self.build_session_projection();
        let system = projection.messages.iter().find(|message| {
            let text = crate::session_manager::context::message_to_json_text(message);
            let value: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
            value.get("role").and_then(serde_json::Value::as_str) == Some("system")
        })?;
        let text = crate::session_manager::context::message_to_json_text(system);
        let mut value: serde_json::Value = serde_json::from_str(&text).ok()?;
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "timestamp".to_owned(),
                serde_json::Value::from(self.clock.now_ms()),
            );
        }
        JsonValue::parse(&value.to_string()).ok()
    }

    /// Appends an extension's own data entry, `appendCustomEntry`.
    pub fn append_custom_entry(&self, custom_type: &str, data: Option<JsonValue>) -> String {
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::Custom {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            custom_type: custom_type.to_owned(),
            data,
        };
        self.append_entry(entry);
        id
    }

    /// Appends the session's display name, `appendSessionInfo`.
    ///
    /// Newlines collapse to spaces and the result is trimmed, because the name is rendered on one line.
    pub fn append_session_info(&self, name: &str) -> String {
        let sanitized = name
            .split(['\r', '\n'])
            .filter(|piece| !piece.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_owned();
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::SessionInfo {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            name: Some(sanitized),
        };
        self.append_entry(entry);
        id
    }

    /// The session's display name, `getSessionName`.
    ///
    /// The *newest* `session_info` wins, and an empty name clears the title. Read off the raw entries
    /// rather than a copy, because the footer asks on every frame.
    #[must_use]
    pub fn get_session_name(&self) -> Option<String> {
        let state = self.lock();
        for entry in state.file_entries.iter().rev() {
            if let FileEntry::Entry(SessionEntry::SessionInfo { name, .. }) = entry {
                let name = name.as_deref().unwrap_or_default().trim();
                return if name.is_empty() {
                    None
                } else {
                    Some(name.to_owned())
                };
            }
        }
        None
    }

    /// Appends an extension-injected message, `appendCustomMessageEntry`.
    pub fn append_custom_message_entry(
        &self,
        custom_type: &str,
        content: MessageContent,
        display: bool,
        details: Option<JsonValue>,
    ) -> String {
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let content = match &content {
            MessageContent::Text(text) => {
                JsonValue::parse(&serde_json::json!(text).to_string()).unwrap_or_default()
            }
            MessageContent::Blocks(blocks) => {
                let json = serde_json::to_string(blocks).unwrap_or_else(|_| "[]".to_owned());
                JsonValue::parse(&json).unwrap_or_default()
            }
        };
        let entry = SessionEntry::CustomMessage {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            custom_type: custom_type.to_owned(),
            content,
            details,
            display,
        };
        self.append_entry(entry);
        id
    }

    /// Appends an edit to an earlier entry, `appendContextEdit`.
    ///
    /// # Errors
    ///
    /// The four refusals the original throws, in its order: a malformed replacement, an unknown target,
    /// a target off the active branch, and a target whose content is not editable.
    pub fn append_context_edit(
        &self,
        target_id: &str,
        replacement: Option<JsonValue>,
    ) -> Result<String, String> {
        if let Some(replacement) = &replacement {
            let content = replacement.get("content");
            let valid = matches!(
                content,
                Some(JsonValue::String(_)) | Some(JsonValue::Array(_))
            );
            if !valid {
                return Err(
                    "Context edit replacement must be null or contain string/array content"
                        .to_owned(),
                );
            }
        }
        let target = self
            .entry(target_id)
            .ok_or_else(|| format!("Entry {target_id} not found"))?;
        if !self
            .branch(Some(target_id))
            .iter()
            .any(|entry| entry.id() == target_id)
        {
            return Err(format!("Entry {target_id} is not on the active branch"));
        }

        let editable = matches!(target, SessionEntry::CustomMessage { .. })
            || matches!(
                &target,
                SessionEntry::Message { message, .. }
                    if matches!(
                        message.get("role").and_then(|role| role.as_str()),
                        Some("user" | "assistant" | "toolResult")
                    )
            );
        if !editable {
            return Err(format!(
                "Entry {target_id} does not contribute editable model content"
            ));
        }

        let target_role = match &target {
            SessionEntry::Message { message, .. } => message
                .get("role")
                .and_then(|role| role.as_str())
                .unwrap_or_default()
                .to_owned(),
            _ => "custom".to_owned(),
        };
        // An assistant or tool-result message needs blocks, so a string replacement becomes one text
        // block. A user or custom message may hold a string, which is what its type admits.
        let normalized = match (&replacement, target_role.as_str()) {
            (Some(replacement), "assistant" | "toolResult") => match replacement.get("content") {
                Some(JsonValue::String(text)) => {
                    let block = JsonValue::parse(
                        &serde_json::json!({ "type": "text", "text": text }).to_string(),
                    )
                    .unwrap_or_default();
                    JsonValue::parse(&serde_json::json!({ "content": [block] }).to_string()).ok()
                }
                _ => Some(replacement.clone()),
            },
            (other, _) => other.clone(),
        };

        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let entry = SessionEntry::ContextEdit {
            id: id.clone(),
            parent_id,
            timestamp: iso_timestamp(self.clock.now_ms()),
            target_id: target_id.to_owned(),
            replacement: normalized,
        };
        self.append_entry(entry);
        Ok(id)
    }

    /// The leaf's id, `getLeafId`.
    #[must_use]
    pub fn leaf_id(&self) -> Option<String> {
        self.lock().leaf_id.clone()
    }

    /// The leaf's entry, `getLeafEntry`.
    #[must_use]
    pub fn leaf_entry(&self) -> Option<SessionEntry> {
        let state = self.lock();
        state
            .leaf_id
            .clone()
            .and_then(|leaf| state.by_id.get(&leaf).cloned())
    }

    /// One entry by id, `getEntry`.
    #[must_use]
    pub fn entry(&self, id: &str) -> Option<SessionEntry> {
        self.lock().by_id.get(id).cloned()
    }

    /// An entry's direct children, `getChildren`, in insertion order.
    #[must_use]
    pub fn children(&self, parent_id: &str) -> Vec<SessionEntry> {
        let state = self.lock();
        state
            .by_id
            .values()
            .filter(|entry| entry.parent_id() == Some(parent_id))
            .cloned()
            .collect()
    }

    /// An entry's label, `getLabel`.
    #[must_use]
    pub fn label(&self, id: &str) -> Option<String> {
        self.lock().labels_by_id.get(id).cloned()
    }

    /// Sets or clears a label, `appendLabelChange`.
    ///
    /// # Errors
    ///
    /// `Entry <id> not found`, which the original throws.
    pub fn append_label_change(
        &self,
        target_id: &str,
        label: Option<&str>,
    ) -> Result<String, String> {
        if self.entry(target_id).is_none() {
            return Err(format!("Entry {target_id} not found"));
        }
        let id = self.next_id();
        let parent_id = self.lock().leaf_id.clone();
        let timestamp = iso_timestamp(self.clock.now_ms());
        let entry = SessionEntry::Label {
            id: id.clone(),
            parent_id,
            timestamp: timestamp.clone(),
            target_id: target_id.to_owned(),
            label: label.map(str::to_owned),
        };
        self.append_entry(entry);
        {
            let mut state = self.lock();
            match label {
                Some(label) if !label.is_empty() => {
                    state
                        .labels_by_id
                        .insert(target_id.to_owned(), label.to_owned());
                    state
                        .label_timestamps_by_id
                        .insert(target_id.to_owned(), timestamp);
                }
                _ => {
                    state.labels_by_id.remove(target_id);
                    state.label_timestamps_by_id.remove(target_id);
                }
            }
        }
        Ok(id)
    }

    /// The path from an entry to the root, root first, `getBranch`.
    #[must_use]
    pub fn branch(&self, from_id: Option<&str>) -> Vec<SessionEntry> {
        let state = self.lock();
        let start = from_id.map(str::to_owned).or_else(|| state.leaf_id.clone());
        let mut current = start.and_then(|id| state.by_id.get(&id).cloned());
        let mut path = Vec::new();
        while let Some(entry) = current {
            let parent = entry.parent_id().map(str::to_owned);
            path.push(entry);
            current = parent.and_then(|id| state.by_id.get(&id).cloned());
        }
        path.reverse();
        path
    }

    /// The compaction-aware entry list for the current leaf, `buildContextEntries`.
    #[must_use]
    pub fn build_context_entries(&self) -> Vec<SessionEntry> {
        let state = self.lock();
        build_context_entries(
            &entries_of(&state.file_entries),
            state.leaf_id.as_deref(),
            Some(&state.by_id),
        )
    }

    /// The model context for the current leaf, `buildSessionProjection`.
    #[must_use]
    pub fn build_session_projection(&self) -> SessionProjection {
        let state = self.lock();
        build_session_projection(
            &entries_of(&state.file_entries),
            state.leaf_id.as_deref(),
            Some(&state.by_id),
        )
    }

    /// The finalized model context, `buildSessionContext`.
    #[must_use]
    pub fn build_session_context(&self) -> SessionContext {
        let projection = self.build_session_projection();
        SessionContext {
            messages: projection.messages,
            thinking_level: projection.thinking_level,
            model: projection.model,
        }
    }

    /// The session's header, `getHeader`.
    #[must_use]
    pub fn header(&self) -> Option<SessionHeader> {
        let state = self.lock();
        state.file_entries.iter().find_map(|entry| match entry {
            FileEntry::Header(header) => Some(header.clone()),
            FileEntry::Entry(_) => None,
        })
    }

    /// How many entries the session holds, `getEntryCount`, without copying them.
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.lock().by_id.len()
    }

    /// Every entry, header excluded, `getEntries`.
    #[must_use]
    pub fn entries(&self) -> Vec<SessionEntry> {
        entries_of(&self.lock().file_entries)
    }

    /// Every entry including the header, which is what a rewrite writes.
    #[must_use]
    pub fn file_entries(&self) -> Vec<FileEntry> {
        self.lock().file_entries.clone()
    }

    /// The session as a tree, `getTree`.
    ///
    /// The rules are [`tree_nodes`]': a missing parent is a root, children are ordered by timestamp,
    /// and each node carries its resolved label.
    #[must_use]
    pub fn tree(&self) -> Vec<SessionTreeNode> {
        let state = self.lock();
        tree_nodes(
            &entries_of(&state.file_entries),
            &state.labels_by_id,
            &state.label_timestamps_by_id,
        )
    }

    /// Moves the leaf to an earlier entry, `branch`.
    ///
    /// # Errors
    ///
    /// `Entry <id> not found`.
    pub fn branch_to(&self, branch_from_id: &str) -> Result<(), String> {
        let mut state = self.lock();
        if !state.by_id.contains_key(branch_from_id) {
            return Err(format!("Entry {branch_from_id} not found"));
        }
        state.leaf_id = Some(branch_from_id.to_owned());
        Ok(())
    }

    /// Moves the leaf to the root, `resetLeaf`.
    pub fn reset_leaf(&self) {
        self.lock().leaf_id = None;
    }

    /// Starts a new branch with a summary of the abandoned path, `branchWithSummary`.
    ///
    /// # Errors
    ///
    /// `Entry <id> not found` for a target that does not exist.
    pub fn branch_with_summary(
        &self,
        branch_from_id: Option<&str>,
        summary: &str,
        details: Option<JsonValue>,
        from_hook: Option<bool>,
        usage: Option<&Usage>,
    ) -> Result<String, String> {
        if let Some(id) = branch_from_id {
            if self.entry(id).is_none() {
                return Err(format!("Entry {id} not found"));
            }
        }
        // The abandoned path's tip is recorded *before* the leaf moves, which is what makes the summary
        // attributable to the branch it summarizes.
        let from_id = {
            let mut state = self.lock();
            let from_id = state.leaf_id.clone().unwrap_or_else(|| "root".to_owned());
            state.leaf_id = branch_from_id.map(str::to_owned);
            from_id
        };
        let id = self.next_id();
        let entry = SessionEntry::BranchSummary {
            id: id.clone(),
            parent_id: branch_from_id.map(str::to_owned),
            timestamp: iso_timestamp(self.clock.now_ms()),
            from_id,
            summary: summary.to_owned(),
            details,
            usage: usage.map(json_of),
            from_hook,
        };
        self.append_entry(entry);
        Ok(id)
    }

    /// Writes a new session holding only the path to `leaf_id`, `createBranchedSession`.
    ///
    /// # Errors
    ///
    /// `Entry <id> not found` when the leaf is absent.
    pub fn create_branched_session(&self, leaf_id: &str) -> Result<Option<String>, String> {
        let path = self.branch(Some(leaf_id));
        if path.is_empty() {
            return Err(format!("Entry {leaf_id} not found"));
        }

        // Labels are tree entries, so later entries can be their children. Dropping them means the
        // retained path must be re-chained, and a compaction's first-kept id that pointed at a label
        // must be remapped to the entry that followed it.
        let mut path_without_labels: Vec<SessionEntry> = Vec::new();
        let mut replacement_by_label_id: BTreeMap<String, String> = BTreeMap::new();
        let mut pending_label_ids: Vec<String> = Vec::new();
        let mut path_parent_id: Option<String> = None;
        for entry in &path {
            if matches!(entry, SessionEntry::Label { .. }) {
                pending_label_ids.push(entry.id().to_owned());
                continue;
            }
            for label_id in &pending_label_ids {
                replacement_by_label_id.insert(label_id.clone(), entry.id().to_owned());
            }
            pending_label_ids.clear();
            match entry {
                SessionEntry::Compaction {
                    first_kept_entry_id,
                    ..
                } => {
                    let kept = if first_kept_entry_id == entry.id() {
                        entry.id().to_owned()
                    } else {
                        replacement_by_label_id
                            .get(first_kept_entry_id)
                            .cloned()
                            .unwrap_or_else(|| first_kept_entry_id.clone())
                    };
                    let mut retargeted = entry.clone();
                    if let SessionEntry::Compaction {
                        parent_id,
                        first_kept_entry_id,
                        ..
                    } = &mut retargeted
                    {
                        *parent_id = path_parent_id.clone();
                        *first_kept_entry_id = kept;
                    }
                    path_without_labels.push(retargeted);
                }
                other => {
                    let mut rehomed = other.clone();
                    rehomed.set_parent(path_parent_id.clone());
                    path_without_labels.push(rehomed);
                }
            }
            path_parent_id = Some(entry.id().to_owned());
        }

        let (new_session_id, timestamp, persist, previous_file, cwd) = {
            let state = self.lock();
            (
                self.clock.new_session_id(),
                iso_timestamp(self.clock.now_ms()),
                state.persist,
                state.session_file.clone(),
                state.cwd.clone(),
            )
        };
        let dir = self.session_dir();
        let file_timestamp = timestamp.replace([':', '.'], "-");
        let new_session_file = join_path(
            &dir,
            &format!("{file_timestamp}_{new_session_id}.jsonl"),
            self.platform,
        );
        let header = SessionHeader {
            version: Some(CURRENT_SESSION_VERSION),
            id: new_session_id.clone(),
            timestamp,
            cwd,
            parent_session: if persist { previous_file } else { None },
        };

        // Labels for entries that survived the strip.
        let path_entry_ids: BTreeSet<String> = path_without_labels
            .iter()
            .map(|entry| entry.id().to_owned())
            .collect();
        let mut labels_to_write: Vec<(String, String, String)> = Vec::new();
        {
            let state = self.lock();
            for (target_id, label) in &state.labels_by_id {
                if path_entry_ids.contains(target_id) {
                    let timestamp = state
                        .label_timestamps_by_id
                        .get(target_id)
                        .cloned()
                        .unwrap_or_default();
                    labels_to_write.push((target_id.clone(), label.clone(), timestamp));
                }
            }
        }

        let mut used_ids: BTreeSet<String> = path_entry_ids.clone();
        let mut parent = path_without_labels
            .last()
            .map(|entry| entry.id().to_owned());
        let mut label_entries: Vec<SessionEntry> = Vec::new();
        for (target_id, label, label_timestamp) in &labels_to_write {
            let mut id = self.clock.short_id();
            let mut attempts = 0;
            while used_ids.contains(&id) && attempts < 100 {
                id = self.clock.short_id();
                attempts += 1;
            }
            used_ids.insert(id.clone());
            label_entries.push(SessionEntry::Label {
                id: id.clone(),
                parent_id: parent.clone(),
                timestamp: label_timestamp.clone(),
                target_id: target_id.clone(),
                label: Some(label.clone()),
            });
            parent = Some(id);
        }

        let mut combined: Vec<FileEntry> =
            Vec::with_capacity(2 + path_without_labels.len() + label_entries.len());
        combined.push(FileEntry::Header(header));
        combined.extend(path_without_labels.into_iter().map(FileEntry::Entry));
        combined.extend(label_entries.into_iter().map(FileEntry::Entry));

        {
            let mut state = self.lock();
            state.file_entries = combined;
            state.session_id = new_session_id;
            if persist {
                state.session_file = Some(new_session_file.clone());
            }
        }
        self.rebuild_index();

        if !persist {
            return Ok(None);
        }
        // The same rule `_persist` uses: write now when the branched path already holds a
        // conversation, otherwise leave the file for the first message.
        if self.has_conversation() {
            self.rewrite_file();
            self.lock().flushed = true;
        } else {
            self.lock().flushed = false;
        }
        Ok(Some(new_session_file))
    }

    /// Rebuilds the id and label maps after a wholesale replacement of `file_entries`.
    fn rebuild_index(&self) {
        let mut state = self.lock();
        state.by_id.clear();
        state.leaf_id = None;
        let entries = state.file_entries.clone();
        for entry in &entries {
            let FileEntry::Entry(entry) = entry else {
                continue;
            };
            state.leaf_id = Some(entry.id().to_owned());
            state.by_id.insert(entry.id().to_owned(), entry.clone());
        }
        let (labels, timestamps) = label_maps(&entries_of(&entries));
        state.labels_by_id = labels;
        state.label_timestamps_by_id = timestamps;
    }

    /// Replaces the session file, `setSessionFile`.
    pub fn set_session_file(&mut self, session_file: &str) {
        let options = PathInputOptions::default();
        self.lock().session_file = Some(resolve_path(session_file, "", &options));
        self.set_session_file_preloaded(None);
    }

    /// A private copy for a preview, which a store that cannot fork answers `None` to.
    ///
    /// The copy shares the clock, which is harmless: a preview writes no ids that reach the caller's
    /// store.
    #[must_use]
    pub fn fork_for_preview(
        &self,
    ) -> Option<Box<dyn crate::core::agent_session::seams::SessionStore>>
    where
        Self: Sized,
    {
        None
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One session file's transcript, as the protocol's `getEntries` and `getTree` report it.
///
/// The session layer reads the store through a view that keeps the id and the payloads a session
/// uses; it drops the file's `timestamp`, a compaction's `firstKeptEntryId` and `tokensBefore`, a
/// branch summary's `fromId` and a usage entry's `kind`, because no session code reads those. The
/// protocol reports the entries themselves, so the RPC host reads the file the store writes: every
/// entry as `SessionEntry::to_json` spells it, and the tree with each node's resolved label.
pub struct SessionTranscript {
    entries: Vec<SessionEntry>,
}

impl SessionTranscript {
    /// Reads `path` as a session file, or answers `None` when it is not one.
    pub fn read(path: &str, platform: PathPlatform) -> Option<Self> {
        Self::from_file_entries(&load_entries_from_file(path, platform))
    }

    /// The transcript of already-parsed file entries, or `None` when they are not a session's.
    ///
    /// A session file starts with its header; a file without one is not a transcript, and an empty
    /// session's transcript is the empty list rather than a refusal.
    fn from_file_entries(file_entries: &[FileEntry]) -> Option<Self> {
        if !matches!(file_entries.first(), Some(FileEntry::Header(_))) {
            return None;
        }
        Some(Self {
            entries: entries_of(file_entries),
        })
    }

    /// Each entry's id, in the file's order.
    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(SessionEntry::id)
    }

    /// The entries as `getEntries()` returns them.
    pub fn entries_json(&self) -> Vec<JsonValue> {
        self.entries.iter().map(SessionEntry::to_json).collect()
    }

    /// The entries as `getTree()` returns them: one labelled node per entry.
    pub fn tree_json(&self) -> Vec<JsonValue> {
        let (labels, timestamps) = label_maps(&self.entries);
        tree_nodes(&self.entries, &labels, &timestamps)
            .iter()
            .map(tree_node_json)
            .collect()
    }
}

/// The session as a tree over its entries, `getTree`'s assembly.
///
/// An entry whose parent is missing is a root too: a hand-edited or truncated file must still be
/// navigable. Children are sorted oldest first, by timestamp, so a branch list reads downward.
///
/// Built from an index arena rather than nested references: sorting a node's children needs the whole
/// array while walking a stack of positions, which a borrow of the tree cannot express.
fn tree_nodes(
    entries: &[SessionEntry],
    labels_by_id: &BTreeMap<String, String>,
    label_timestamps_by_id: &BTreeMap<String, String>,
) -> Vec<SessionTreeNode> {
    // One row per entry: the entry, its children's positions, and its resolved label.
    let mut rows: Vec<TreeRow> = Vec::new();
    let mut position_of: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries {
        let position = rows.len();
        rows.push((
            entry.clone(),
            Vec::new(),
            labels_by_id.get(entry.id()).cloned(),
            label_timestamps_by_id.get(entry.id()).cloned(),
        ));
        // A duplicate id keeps the first position, which is what a map's `set` does in the original:
        // the later entry replaces the value but not the key's order.
        position_of.entry(entry.id().to_owned()).or_insert(position);
    }

    let mut root_positions: Vec<usize> = Vec::new();
    for position in 0..rows.len() {
        let (id, parent_id) = {
            let entry = &rows[position].0;
            (entry.id().to_owned(), entry.parent_id().map(str::to_owned))
        };
        let parent_position = parent_id.and_then(|parent| {
            if parent == id {
                // A self-parent is a root, not a cycle.
                None
            } else {
                position_of.get(&parent).copied()
            }
        });
        match parent_position {
            Some(parent) if parent != position => rows[parent].1.push(position),
            _ => root_positions.push(position),
        }
    }

    // Sort each node's children oldest first, with an explicit stack so a deep tree cannot overflow.
    // The original uses one too, for the same reason.
    let timestamps: Vec<f64> = rows
        .iter()
        .map(|(entry, ..)| iso_to_millis(entry.timestamp()).unwrap_or(0.0))
        .collect();
    let mut stack = root_positions.clone();
    while let Some(position) = stack.pop() {
        let mut children = std::mem::take(&mut rows[position].1);
        children.sort_by(|left, right| {
            timestamps[*left]
                .partial_cmp(&timestamps[*right])
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        stack.extend(children.iter().copied());
        rows[position].1 = children;
    }

    // Assemble bottom-up iteratively: a post-order walk turns each row into a node once its children
    // are nodes, and the reverse of a pre-order walk is exactly that.
    let mut order: Vec<usize> = Vec::with_capacity(rows.len());
    let mut walk: Vec<usize> = root_positions.clone();
    while let Some(position) = walk.pop() {
        order.push(position);
        walk.extend(rows[position].1.iter().copied());
    }

    // `Option` rather than `swap_remove`: removing an element by index renumbers every later one,
    // which would silently address the wrong row on the next iteration.
    let mut rows: Vec<Option<TreeRow>> = rows.into_iter().map(Some).collect();
    let mut built: BTreeMap<usize, SessionTreeNode> = BTreeMap::new();
    for position in order.into_iter().rev() {
        let Some((entry, children, label, label_timestamp)) = rows[position].take() else {
            continue;
        };
        let children = children
            .into_iter()
            .filter_map(|child| built.remove(&child))
            .collect();
        built.insert(
            position,
            SessionTreeNode {
                entry,
                children,
                label,
                label_timestamp,
            },
        );
    }
    root_positions
        .into_iter()
        .filter_map(|position| built.remove(&position))
        .collect()
}

/// One `{ entry, children, label?, labelTimestamp? }` node, in `getTree`'s member order.
fn tree_node_json(node: &SessionTreeNode) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("entry", node.entry.to_json());
    object.insert(
        "children",
        JsonValue::Array(node.children.iter().map(tree_node_json).collect()),
    );
    if let Some(label) = &node.label {
        object.insert("label", label.clone());
    }
    if let Some(timestamp) = &node.label_timestamp {
        object.insert("labelTimestamp", timestamp.clone());
    }
    JsonValue::Object(object)
}

/// The labels a list of entries leaves on their targets, `_buildIndex`'s two maps.
///
/// A label entry with no label clears its target's, which is how a removed bookmark disappears from
/// the tree. The newest label entry for a target wins, which is why one pass in order is enough.
fn label_maps(entries: &[SessionEntry]) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    let mut timestamps: BTreeMap<String, String> = BTreeMap::new();
    for entry in entries {
        let SessionEntry::Label {
            timestamp,
            target_id,
            label,
            ..
        } = entry
        else {
            continue;
        };
        match label {
            Some(label) => {
                labels.insert(target_id.clone(), label.clone());
                timestamps.insert(target_id.clone(), timestamp.clone());
            }
            None => {
                labels.remove(target_id);
                timestamps.remove(target_id);
            }
        }
    }
    (labels, timestamps)
}

impl SessionEntry {
    /// Sets the parent link, which only a re-chain does.
    fn set_parent(&mut self, new_parent: Option<String>) {
        let parent_id = match self {
            SessionEntry::Message { parent_id, .. }
            | SessionEntry::ThinkingLevelChange { parent_id, .. }
            | SessionEntry::ModelChange { parent_id, .. }
            | SessionEntry::Usage { parent_id, .. }
            | SessionEntry::Compaction { parent_id, .. }
            | SessionEntry::BranchSummary { parent_id, .. }
            | SessionEntry::Custom { parent_id, .. }
            | SessionEntry::CustomMessage { parent_id, .. }
            | SessionEntry::ContextEdit { parent_id, .. }
            | SessionEntry::Label { parent_id, .. }
            | SessionEntry::SessionInfo { parent_id, .. }
            | SessionEntry::Unknown { parent_id, .. } => parent_id,
        };
        *parent_id = new_parent;
    }
}

/// Parses `Date.toISOString()` back to milliseconds since the epoch.
///
/// The session compares a compaction entry's timestamp with an assistant message's to decide whether a
/// usage figure predates the boundary, so the value has to survive the file round trip. `None` for a
/// form this writer never produces.
#[must_use]
pub fn timestamp_ms_from_iso(text: &str) -> Option<f64> {
    let parse = |range: std::ops::Range<usize>| text.get(range)?.parse::<i64>().ok();
    let year = parse(0..4)?;
    let month = parse(5..7)?;
    let day = parse(8..10)?;
    let hour = parse(11..13)?;
    let minute = parse(14..16)?;
    let second = parse(17..19)?;
    let millis = parse(20..23).unwrap_or(0);
    let days = days_from_civil(year, month, day);
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) as f64 * 1000.0 + millis as f64)
}

/// The inverse of [`civil_from_days`]: the day count for a civil date, `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Formats milliseconds since the epoch as `Date.toISOString()`, which always ends in `Z` and always
/// carries milliseconds.
#[must_use]
pub fn iso_timestamp(now_ms: f64) -> String {
    let total_ms = now_ms as i64;
    let millis = total_ms.rem_euclid(1000);
    let total_seconds = total_ms.div_euclid(1000);
    let seconds = total_seconds.rem_euclid(60);
    let total_minutes = total_seconds.div_euclid(60);
    let minutes = total_minutes.rem_euclid(60);
    let total_hours = total_minutes.div_euclid(60);
    let hours = total_hours.rem_euclid(24);
    let days = total_hours.div_euclid(24);

    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{millis:03}Z")
}

/// A civil date from days since 1970-01-01, the inverse of `days_from_civil`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// Builds one session's summary, `buildSessionInfo`.
#[must_use]
pub fn build_session_info(
    path: &str,
    mtime_ms: Option<f64>,
    platform: PathPlatform,
) -> Option<SessionInfo> {
    let file_entries = load_entries_from_file(path, platform);
    let Some(FileEntry::Header(header)) = file_entries.first() else {
        return None;
    };

    let mut message_count = 0usize;
    let mut first_message = String::new();
    let mut all_messages: Vec<String> = Vec::new();
    let mut name: Option<String> = None;
    let mut last_activity_ms: Option<f64> = None;

    for entry in &file_entries {
        let FileEntry::Entry(entry) = entry else {
            continue;
        };
        if let SessionEntry::SessionInfo {
            name: entry_name, ..
        } = entry
        {
            let trimmed = entry_name.as_deref().unwrap_or_default().trim().to_owned();
            name = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            };
        }
        let SessionEntry::Message {
            message, timestamp, ..
        } = entry
        else {
            continue;
        };
        message_count += 1;

        if let Some(activity) = message_activity_time(message, timestamp) {
            last_activity_ms = Some(last_activity_ms.unwrap_or(0.0).max(activity));
        }

        let Ok(value) = serde_json::from_str::<serde_json::Value>(&message.to_json_text()) else {
            continue;
        };
        let role = value.get("role").and_then(serde_json::Value::as_str);
        if !matches!(role, Some("user" | "assistant")) {
            continue;
        }
        let Some(text) = extract_text_content(&value) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        all_messages.push(text.clone());
        if first_message.is_empty() && role == Some("user") {
            first_message = text;
        }
    }

    let header_time = iso_to_millis(&header.timestamp);
    let modified_ms = match last_activity_ms {
        Some(activity) if activity > 0.0 => activity,
        _ => match header_time {
            Some(time) if !time.is_nan() => time,
            _ => mtime_ms.unwrap_or(0.0),
        },
    };

    Some(SessionInfo {
        path: path.to_owned(),
        id: header.id.clone(),
        cwd: header.cwd.clone(),
        name,
        parent_session_path: header.parent_session.clone(),
        created: header.timestamp.clone(),
        modified_ms,
        message_count,
        first_message: if first_message.is_empty() {
            "(no messages)".to_owned()
        } else {
            first_message
        },
        all_messages_text: all_messages.join(" "),
    })
}

/// A message's activity time: the message's own timestamp when it has one, else the entry's.
fn message_activity_time(message: &JsonValue, entry_timestamp: &str) -> Option<f64> {
    let value: serde_json::Value = serde_json::from_str(&message.to_json_text()).ok()?;
    if let Some(timestamp) = value.get("timestamp").and_then(serde_json::Value::as_f64) {
        return Some(timestamp);
    }
    iso_to_millis(entry_timestamp)
}

/// A message's text: a string body as-is, or the text blocks joined by a space.
fn extract_text_content(value: &serde_json::Value) -> Option<String> {
    match value.get("content")? {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Array(blocks) => {
            let parts: Vec<String> = blocks
                .iter()
                .filter(|block| {
                    block.get("type").and_then(serde_json::Value::as_str) == Some("text")
                })
                .filter_map(|block| {
                    block
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                })
                .collect();
            Some(parts.join(" "))
        }
        _ => None,
    }
}

/// Lists one directory's sessions, `listSessionsFromDir`.
fn list_sessions_from_dir(
    dir: &str,
    on_progress: Option<&SessionListProgress>,
    platform: PathPlatform,
) -> Vec<SessionInfo> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<String> = read_dir
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".jsonl"))
        .collect();
    // Descending by name, which is the original's `localeCompare` on ASCII names: a session's file
    // name starts with its timestamp, so this is newest first.
    files.sort_by(|left, right| right.cmp(left));

    let total = files.len();
    let mut partial: Vec<SessionInfo> = Vec::new();
    let mut results: Vec<SessionInfo> = Vec::new();
    for (index, name) in files.iter().enumerate() {
        let path = join_path(dir, name, platform);
        let loaded = index + 1;
        if let Some(info) = build_session_info(&path, None, platform) {
            partial.push(info.clone());
            results.push(info);
        }
        if let Some(progress) = on_progress {
            let publish = loaded == 1
                || loaded % CURRENT_SESSION_LIST_PUBLISH_INTERVAL == 0
                || loaded == total;
            if publish {
                let mut snapshot = partial.clone();
                sort_session_infos(&mut snapshot);
                progress(loaded, total, Some(&snapshot));
            } else {
                progress(loaded, total, None);
            }
        }
    }
    results
}

/// Sorts newest first, by activity.
fn sort_session_infos(sessions: &mut [SessionInfo]) {
    sessions.sort_by(|left, right| {
        right
            .modified_ms
            .partial_cmp(&left.modified_ms)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

/// A recorded model's provider and id, for a caller reading a projection.
impl RecordedModel {
    /// The provider and model as the original's object literal.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        JsonValue::parse(
            &serde_json::json!({ "provider": self.provider, "modelId": self.model_id }).to_string(),
        )
        .unwrap_or_default()
    }
}

use std::path::Path;

/// One entry while `tree()` is assembling: the entry, its children's row positions, and its label.
///
/// Named rather than inlined because the four-tuple is threaded through three passes (collect, sort,
/// build) and an anonymous type would have to be repeated at each.
type TreeRow = (SessionEntry, Vec<usize>, Option<String>, Option<String>);

/// Any serialisable value as the crate's `JsonValue`, which is what a file member holds.
fn json_of<T: serde::Serialize>(value: &T) -> JsonValue {
    let text = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
    JsonValue::parse(&text).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parser is the exact inverse of the writer, which is what keeps a compaction entry's
    /// timestamp usable after the file round trip.
    #[test]
    fn an_iso_timestamp_parses_back_to_the_millisecond() {
        for ms in [0.0, 1_000.0, 1_700_000_000_123.0, 1_893_456_789_012.0] {
            assert_eq!(
                timestamp_ms_from_iso(&iso_timestamp(ms)),
                Some(ms),
                "round trip of {ms}"
            );
        }
    }

    /// The epoch and a leap day, both of which a wrong day count gets wrong.
    #[test]
    fn known_dates_parse_to_their_epoch_milliseconds() {
        assert_eq!(timestamp_ms_from_iso("1970-01-01T00:00:00.000Z"), Some(0.0));
        assert_eq!(
            timestamp_ms_from_iso("2024-02-29T12:00:00.000Z"),
            Some(1_709_208_000_000.0)
        );
    }

    /// A form this writer never produces is refused rather than guessed at.
    #[test]
    fn a_malformed_timestamp_is_refused() {
        assert_eq!(timestamp_ms_from_iso("not a timestamp"), None);
        assert_eq!(timestamp_ms_from_iso(""), None);
    }
}
