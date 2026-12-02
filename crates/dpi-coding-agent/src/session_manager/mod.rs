// The transcript store: `core/session-manager.ts`, an append-only tree in a JSONL file.
//
// A session is a tree of entries. Every entry has an `id` and a `parentId`, and a `leaf` pointer marks
// the position new entries attach to. Branching moves the leaf; it never rewrites history. What a
// model is shown is derived, not stored: [`build_session_projection`] walks from the leaf to the root,
// drops what a compaction summarized, applies context edits, and reports the thinking level and model
// the path last recorded.
//
// The rules that are easy to get wrong, each stated again at its site:
//
//   * **A compaction keeps the newest one only, at index zero.** `build_context_entries` may retain an
//     older compaction because its id lies inside the newest kept range; only the newest one at index
//     zero contributes a checkpoint and a summary. A port that emitted every compaction's summary
//     would show the model several histories at once.
//   * **The file is created lazily.** Setup entries (a model change, a thinking level) stay in memory
//     until the session holds a user or assistant message, so opening and closing dpi without chatting
//     leaves no file behind. The flush happens at the *user* message, not the first assistant reply, so
//     a turn that never completes still leaves the prompt on disk.
//   * **A failed write rolls the memory back.** An entry that was not written must not become the
//     parent of later entries, or the file would reference a missing parent.
//   * **`_rewriteFile` truncates; `_persist` appends.** The first write after a load is a rewrite when
//     a migration ran, and an `"wx"` (exclusive create) flush when the file does not exist yet.
//   * **Discovery is best-effort.** One unreadable or oversized file must not stop the others from
//     being listed; a header over the bounded scan limit is reported by a distinct error type that
//     only `open` treats as "fall back to a full load".
//
// ## Deviations, each because a Node API has no Rust counterpart
//
//   * **The clock and the ids are arguments.** `Date.now()`, `new Date().toISOString()`, `randomUUID()`
//     and `uuidv7()` are all reads of process state. Every constructor that stamps an entry takes a
//     [`SessionClock`], and every id comes from it. A test pins both and asserts the exact bytes. This
//     is the same adaptation `timings.rs` makes, for the same reason: a library that reads the clock
//     cannot be recorded.
//   * **The session directory and agent directory are arguments.** `getDefaultSessionDir` resolves
//     `~/.dpi/agent/sessions/<encoded-cwd>`, which reads `$HOME`; the port takes the agent directory
//     and offers [`default_session_dir_path`] to compute the same encoded name.
//   * **`StringDecoder` is not reimplemented.** Node's decoder holds back an incomplete UTF-8 sequence
//     at a chunk boundary. This port reads the file into one buffer instead of streaming it in 1 MiB
//     chunks, so there is no boundary to hold a sequence back across; the parsing rules, the pending
//     line and the "append a newline if the file did not end with one" repair are unchanged.
//   * **Listing is synchronous.** The original lists with a bounded concurrency of 10 session-info
//     loads; here [`SessionManager::list`] walks the directory once. The observable results - order,
//     the `firstMessage`/`allMessagesText` fields, the cwd filter - are the same. Progress callbacks
//     are still reported, at the same publish intervals.
//   * **`readSessionHeader`'s bounded scan is a plain read.** The 1 MiB scan limit exists so a huge
//     header does not stall discovery. Reading a header here reads at most that many bytes and reports
//     [`SessionHeaderScanLimitError`] past it, which is the same decision.

use std::io::Write;

use dpi_agent::AgentMessage;
use dpi_ai_core::JsonValue;
use serde_json::Value as Json;

use crate::utils::paths::{
    PathInputOptions, PathPlatform, normalize_path, paths_equal, resolve_path,
};

/// The session file format version this port writes, `CURRENT_SESSION_VERSION`.
pub const CURRENT_SESSION_VERSION: u32 = 3;

/// The read buffer the original streams the file through, kept as the documented bound.
const SESSION_HEADER_READ_BUFFER_SIZE: usize = 4096;

/// The bounded synchronous header scan, `MAX_SESSION_HEADER_SCAN_BYTES`.
const MAX_SESSION_HEADER_SCAN_BYTES: usize = 1024 * 1024;

/// The intervals at which a listing publishes its partial result.
const CURRENT_SESSION_LIST_PUBLISH_INTERVAL: usize = 10;
/// The interval `list_all` publishes at, which is coarser because it covers every project.
const ALL_SESSION_LIST_PUBLISH_INTERVAL: usize = 100;

/// A header over the bounded scan limit, `SessionHeaderScanLimitError`.
///
/// A distinct type rather than a message because [`SessionManager::open`] catches exactly this and
/// falls back to a full load: the bounded scan is a discovery optimisation, and a legacy file with a
/// very large header is still a valid session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHeaderScanLimitError {
    /// The file whose header exceeded the limit.
    pub path: String,
}

impl std::fmt::Display for SessionHeaderScanLimitError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Session header exceeds {MAX_SESSION_HEADER_SCAN_BYTES}-byte scan limit: {}",
            self.path
        )
    }
}

impl std::error::Error for SessionHeaderScanLimitError {}

/// Everything the store reads from the process: the clock and the id generator.
///
/// Node's store calls `new Date().toISOString()` and `randomUUID()` directly. Both are process state,
/// and a library that reads them cannot be recorded, so a caller supplies them. [`SystemSessionClock`]
/// is the host's answer; [`crate::session_manager::FixedSessionClock`] is a test's.
pub trait SessionClock: Send + Sync {
    /// `Date.now()`, in milliseconds since the epoch.
    fn now_ms(&self) -> f64;

    /// A session id for a new file, `uuidv7()`.
    fn new_session_id(&self) -> String;

    /// A short entry id, `randomUUID().slice(0, 8)`.
    fn short_id(&self) -> String;

    /// A full entry id, `randomUUID()`.
    fn full_id(&self) -> String;
}

/// The host's clock and id source.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSessionClock;

impl SessionClock for SystemSessionClock {
    fn now_ms(&self) -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as f64)
            .unwrap_or(0.0)
    }

    fn new_session_id(&self) -> String {
        uuid_v7_like(self.now_ms())
    }

    fn short_id(&self) -> String {
        random_uuid_like().chars().take(8).collect()
    }

    fn full_id(&self) -> String {
        random_uuid_like()
    }
}

/// A session id in uuidv7's layout: 48 bits of milliseconds, then random.
///
/// A time-ordered session id, delegating to `dpi_ai::uuidv7`.
///
/// The original calls `uuidv7` from `dpi-ai`, and that function is now ported (`dpi_ai::uuidv7`) with the
/// real generator: a monotonic counter within a millisecond, so two ids minted in the same millisecond
/// still sort in creation order. An earlier version of this module avoided the dependency with a
/// `RandomState` hash, which kept the *sort by time* property but was not RFC 9562 and could repeat
/// within a millisecond - so this delegates, and the crate's `SessionClock` remains the seam a test
/// uses to pin an id.
fn uuid_v7_like(now_ms: f64) -> String {
    // `uuidv7_at` is the generator at a supplied instant, which is what lets a caller's clock decide.
    // It answers an error only for a clock outside 1970..year 10889, where the original's `uuidv7`
    // would have produced a nonsense id anyway; falling back keeps a session id valid rather than
    // failing to open a session.
    dpi_ai::uuid::uuidv7_at(now_ms).unwrap_or_else(|_| dpi_ai::uuid::uuidv7().unwrap_or_default())
}

/// A v4-shaped random id, `randomUUID()`.
fn random_uuid_like() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    let mut bytes = [0u8; 16];
    for (index, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_usize(index);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        let value = hasher.finish().to_le_bytes();
        chunk.copy_from_slice(&value[..chunk.len()]);
    }
    bytes[6] = (bytes[6] & 0x0F) | 0x40;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// A pinned clock and id sequence, for a test that asserts exact bytes.
#[derive(Debug)]
pub struct FixedSessionClock {
    now_ms: std::sync::Mutex<f64>,
    next_id: std::sync::Mutex<u64>,
}

impl FixedSessionClock {
    /// A clock frozen at `now_ms`, whose ids count up from zero.
    ///
    /// Counting rather than hashing makes every generated id deterministic and distinct, which is what
    /// a byte-exact test needs. The ids are still valid: `short_id` answers 8 hex characters and
    /// `full_id` a UUID-shaped string, which is what the file format admits.
    #[must_use]
    pub fn new(now_ms: f64) -> Self {
        Self {
            now_ms: std::sync::Mutex::new(now_ms),
            next_id: std::sync::Mutex::new(0),
        }
    }

    /// Moves the clock, for a test that needs two distinct timestamps.
    pub fn set_now_ms(&self, now_ms: f64) {
        *self.now_ms.lock().expect("the clock is not poisoned") = now_ms;
    }
}

impl SessionClock for FixedSessionClock {
    fn now_ms(&self) -> f64 {
        *self.now_ms.lock().expect("the clock is not poisoned")
    }

    fn new_session_id(&self) -> String {
        format!("00000000-0000-7000-8000-{:012x}", self.bump())
    }

    fn short_id(&self) -> String {
        format!("{:08x}", self.bump())
    }

    fn full_id(&self) -> String {
        let n = self.bump();
        format!("00000000-0000-4000-8000-{n:012x}")
    }
}

impl FixedSessionClock {
    fn bump(&self) -> u64 {
        let mut next = self.next_id.lock().expect("the id counter is not poisoned");
        *next += 1;
        *next
    }
}

/// A session file's header.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionHeader {
    /// The format version. A v1 file has none.
    pub version: Option<u32>,
    /// The session's id.
    pub id: String,
    /// When the session was created, as an ISO timestamp.
    pub timestamp: String,
    /// The working directory the session was created in.
    pub cwd: String,
    /// The session this one was forked from, when it was.
    pub parent_session: Option<String>,
}

/// What a new session may be given.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewSessionOptions {
    /// An explicit id, which is validated.
    pub id: Option<String>,
    /// The session this one was forked from.
    pub parent_session: Option<String>,
}

/// One entry of the file, after parsing.
///
/// The union is kept as the original's shapes rather than the session's view
/// ([`crate::core::agent_session::seams::SessionEntry`]) because the store writes what it parsed: a
/// rewrite after a migration must reproduce every member, including the ones no reader uses.
#[derive(Clone, Debug, PartialEq)]
pub enum SessionEntry {
    /// A transcript message.
    Message {
        /// The entry's id.
        id: String,
        /// The parent's id, or `None` for a root.
        parent_id: Option<String>,
        /// When it was written, as an ISO timestamp.
        timestamp: String,
        /// The message, as it was written.
        ///
        /// Held as the parsed JSON because a file may carry a message this build's types cannot
        /// represent; a rewrite must reproduce it rather than drop it.
        message: JsonValue,
    },
    /// A thinking-level change.
    ThinkingLevelChange {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The level, as the file spells it.
        thinking_level: String,
    },
    /// A model change.
    ModelChange {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The provider id.
        provider: String,
        /// The model id.
        model_id: String,
    },
    /// Attributed usage that reaches no request.
    Usage {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The usage category, such as `cache_warm`.
        kind: String,
        /// The provider the usage is attributed to.
        provider: String,
        /// The model the usage is attributed to.
        model: String,
        /// The usage block, as written.
        usage: JsonValue,
        /// A human-readable qualifier.
        note: Option<String>,
    },
    /// A compaction boundary.
    Compaction {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The summary that replaced the history.
        summary: String,
        /// The first entry the compaction kept.
        first_kept_entry_id: String,
        /// A v1 file's positional reference to the first kept entry, which the v1 -> v2 migration
        /// converts to an id. A v2 or later file has none.
        first_kept_entry_index: Option<usize>,
        /// How many tokens the history held before compaction.
        tokens_before: f64,
        /// Extension-specific data.
        details: Option<JsonValue>,
        /// Usage from the summarizing call.
        usage: Option<JsonValue>,
        /// Whether an extension generated it.
        from_hook: Option<bool>,
        /// The complete prompt and tool state at the boundary.
        system_message: Option<JsonValue>,
    },
    /// A branch summary written by tree navigation.
    BranchSummary {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The entry the branch came from.
        from_id: String,
        /// The summary text.
        summary: String,
        /// Extension-specific data.
        details: Option<JsonValue>,
        /// Usage from the summarizing call.
        usage: Option<JsonValue>,
        /// Whether an extension generated it.
        from_hook: Option<bool>,
    },
    /// An extension's own data, which reaches no request.
    Custom {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The extension's type name.
        custom_type: String,
        /// Whatever the extension stored.
        data: Option<JsonValue>,
    },
    /// An extension-injected message that *does* reach a request.
    CustomMessage {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The extension's type name.
        custom_type: String,
        /// The message body.
        content: JsonValue,
        /// Extension-specific metadata, which reaches no request.
        details: Option<JsonValue>,
        /// Whether the TUI shows it.
        display: bool,
    },
    /// An append-only change to an earlier entry's contribution to model context.
    ContextEdit {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The entry being edited.
        target_id: String,
        /// `None` omits the target; `Some` replaces its content.
        replacement: Option<JsonValue>,
    },
    /// A bookmark on an entry.
    Label {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The entry the label is on.
        target_id: String,
        /// The label, or `None` when it was cleared.
        label: Option<String>,
    },
    /// The session's display name.
    SessionInfo {
        /// The entry's id.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The name, or `None` when it was cleared.
        name: Option<String>,
    },
    /// An entry kind this build does not model.
    ///
    /// Kept verbatim so a rewrite does not lose it: a session file is a trust boundary, and a newer dpi
    /// may have written an entry this port has no reader for.
    Unknown {
        /// The entry's id, or an empty string when the file gave none.
        id: String,
        /// The parent's id.
        parent_id: Option<String>,
        /// When it was written.
        timestamp: String,
        /// The whole entry, as parsed.
        raw: JsonValue,
    },
}

impl SessionEntry {
    /// The entry's id.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            SessionEntry::Message { id, .. }
            | SessionEntry::ThinkingLevelChange { id, .. }
            | SessionEntry::ModelChange { id, .. }
            | SessionEntry::Usage { id, .. }
            | SessionEntry::Compaction { id, .. }
            | SessionEntry::BranchSummary { id, .. }
            | SessionEntry::Custom { id, .. }
            | SessionEntry::CustomMessage { id, .. }
            | SessionEntry::ContextEdit { id, .. }
            | SessionEntry::Label { id, .. }
            | SessionEntry::SessionInfo { id, .. }
            | SessionEntry::Unknown { id, .. } => id,
        }
    }

    /// The parent's id, or `None` for a root.
    #[must_use]
    pub fn parent_id(&self) -> Option<&str> {
        match self {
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
            | SessionEntry::Unknown { parent_id, .. } => parent_id.as_deref(),
        }
    }

    /// When it was written, as the file spells it.
    #[must_use]
    pub fn timestamp(&self) -> &str {
        match self {
            SessionEntry::Message { timestamp, .. }
            | SessionEntry::ThinkingLevelChange { timestamp, .. }
            | SessionEntry::ModelChange { timestamp, .. }
            | SessionEntry::Usage { timestamp, .. }
            | SessionEntry::Compaction { timestamp, .. }
            | SessionEntry::BranchSummary { timestamp, .. }
            | SessionEntry::Custom { timestamp, .. }
            | SessionEntry::CustomMessage { timestamp, .. }
            | SessionEntry::ContextEdit { timestamp, .. }
            | SessionEntry::Label { timestamp, .. }
            | SessionEntry::SessionInfo { timestamp, .. }
            | SessionEntry::Unknown { timestamp, .. } => timestamp,
        }
    }

    /// The entry's `type`, as the file spells it.
    #[must_use]
    pub fn kind(&self) -> &str {
        match self {
            SessionEntry::Message { .. } => "message",
            SessionEntry::ThinkingLevelChange { .. } => "thinking_level_change",
            SessionEntry::ModelChange { .. } => "model_change",
            SessionEntry::Usage { .. } => "usage",
            SessionEntry::Compaction { .. } => "compaction",
            SessionEntry::BranchSummary { .. } => "branch_summary",
            SessionEntry::Custom { .. } => "custom",
            SessionEntry::CustomMessage { .. } => "custom_message",
            SessionEntry::ContextEdit { .. } => "context_edit",
            SessionEntry::Label { .. } => "label",
            SessionEntry::SessionInfo { .. } => "session_info",
            SessionEntry::Unknown { raw, .. } => raw
                .get("type")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown"),
        }
    }

    /// The message an entry carries, when it carries one and it parses as an
    /// [`AgentMessage`]-shaped value.
    #[must_use]
    pub fn agent_message(&self) -> Option<AgentMessage> {
        let SessionEntry::Message { message, .. } = self else {
            return None;
        };
        agent_message_from_json(message)
    }
}

/// One line of a session file, which is a header or an entry.
#[derive(Clone, Debug, PartialEq)]
pub enum FileEntry {
    /// The session's header.
    Header(SessionHeader),
    /// An entry.
    Entry(SessionEntry),
}

/// A node of the session tree, `SessionTreeNode`.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionTreeNode {
    /// The entry.
    pub entry: SessionEntry,
    /// Its children, oldest first.
    pub children: Vec<SessionTreeNode>,
    /// The resolved label, when it has one.
    pub label: Option<String>,
    /// When the latest label change for it was written.
    pub label_timestamp: Option<String>,
}

/// One entry's contribution to model context, `ProjectedSessionEntry`.
#[derive(Clone, Debug, PartialEq)]
pub struct ProjectedSessionEntry {
    /// The raw append-only entry that owns this contribution.
    pub source_entry: SessionEntry,
    /// The messages the model sees, after context edits. Empty for state-only entries and omissions.
    pub messages: Vec<AgentMessage>,
}

/// The model context a session's leaf path produces, `SessionProjection`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionProjection {
    /// Every entry's contribution, in order.
    pub entries: Vec<ProjectedSessionEntry>,
    /// The flat message list a request carries.
    pub messages: Vec<AgentMessage>,
    /// The thinking level the path last recorded, `"off"` when it recorded none.
    pub thinking_level: String,
    /// The model the path last recorded, when it recorded one.
    pub model: Option<RecordedModel>,
}

/// A model as a session entry recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedModel {
    /// The provider id.
    pub provider: String,
    /// The model id.
    pub model_id: String,
}

/// The finalized model context, `SessionContext`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionContext {
    /// The messages a request carries.
    pub messages: Vec<AgentMessage>,
    /// The thinking level.
    pub thinking_level: String,
    /// The model.
    pub model: Option<RecordedModel>,
}

/// What a listing is asked to report as it goes, `SessionListProgress`.
pub type SessionListProgress = Box<dyn Fn(usize, usize, Option<&[SessionInfo]>) + Send + Sync>;

/// A session file as the picker lists it, `SessionInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionInfo {
    /// The file's path.
    pub path: String,
    /// The session's id.
    pub id: String,
    /// The working directory, empty for old sessions.
    pub cwd: String,
    /// The user-defined display name.
    pub name: Option<String>,
    /// The path of the session this one was forked from.
    pub parent_session_path: Option<String>,
    /// When it was created, as the header's timestamp string.
    pub created: String,
    /// When it was last active: the newest user/assistant timestamp, else the header's, else the
    /// file's mtime. Milliseconds since the epoch.
    pub modified_ms: f64,
    /// How many messages it holds.
    pub message_count: usize,
    /// The first user message's text, or `(no messages)`.
    pub first_message: String,
    /// Every user and assistant message's text, joined by a space.
    pub all_messages_text: String,
}

/// Validates a session id, `assertValidSessionId`.
///
/// The rule is the original's: non-empty, alphanumeric plus `-`, `_` and `.`, and starting and ending
/// with an alphanumeric. It is written as a scan rather than a regex because the crate has no regex
/// dependency and the rule is small enough to read.
///
/// # Errors
///
/// The message the original throws, which a user sees.
pub fn assert_valid_session_id(id: &str) -> Result<(), String> {
    fn is_allowed(character: char) -> bool {
        character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
    }
    fn is_edge(character: char) -> bool {
        character.is_ascii_alphanumeric()
    }

    let valid = match (id.chars().next(), id.chars().last()) {
        (Some(first), Some(last)) => is_edge(first) && is_edge(last) && id.chars().all(is_allowed),
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(
            "Session id must be non-empty, contain only alphanumeric characters, '-', '_', and '.', and start and end with an alphanumeric character"
                .to_owned(),
        )
    }
}

/// The default session directory's *path*, without creating it, `getDefaultSessionDirPath`.
///
/// The encoded name is the resolved cwd with a leading separator dropped and every separator and colon
/// replaced by `-`, wrapped in `--`. That is how two projects with the same basename stay apart.
#[must_use]
pub fn default_session_dir_path(cwd: &str, agent_dir: &str, platform: PathPlatform) -> String {
    // Resolved per *platform*, not per host. The original reads `process.platform` implicitly through
    // `node:path.resolve`, and a test that asks for the Windows answer asks for it explicitly - so the
    // host's own rules must not be applied to a Windows path. `resolve_path` is the host's resolver,
    // which is why it is bypassed for anything but the host platform.
    let resolve = |path: &str| {
        if platform == PathPlatform::Posix {
            resolve_path(path, "", &PathInputOptions::default())
        } else {
            resolve_windows(path)
        }
    };
    let resolved_cwd = resolve(cwd);
    let resolved_agent_dir = resolve(agent_dir);
    let trimmed = resolved_cwd.trim_start_matches(['/', '\\']);
    let safe: String = trimmed
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    // The relative part uses the platform's separator too: `path.join` on Windows answers `\`, and a
    // hardcoded `/` there would produce a path the store then fails to normalise the same way.
    let separator = match platform {
        PathPlatform::Posix => '/',
        PathPlatform::Windows => '\\',
    };
    join_path(
        &resolved_agent_dir,
        &format!("sessions{separator}--{safe}--"),
        platform,
    )
}

/// The default session directory, created if absent, `getDefaultSessionDir`.
///
/// # Errors
///
/// The error `create_dir_all` reports, which the original's `mkdirSync` would have thrown.
pub fn default_session_dir(
    cwd: &str,
    agent_dir: &str,
    platform: PathPlatform,
) -> std::io::Result<String> {
    let dir = default_session_dir_path(cwd, agent_dir, platform);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Joins two path components with the platform's separator.
///
/// `node:path`'s `join` collapses an absolute second argument; every caller here passes a relative one,
/// so this is the plain concatenation the store needs, plus the separator rule.
fn join_path(base: &str, relative: &str, platform: PathPlatform) -> String {
    let separator = match platform {
        PathPlatform::Posix => '/',
        PathPlatform::Windows => '\\',
    };
    if base.is_empty() {
        return relative.to_owned();
    }
    if base.ends_with(['/', '\\']) {
        return format!("{base}{relative}");
    }
    format!("{base}{separator}{relative}")
}

/// Parses a session file's text into entries, `parseSessionEntries`.
///
/// A malformed line is skipped rather than failing the file, which is what lets a truncated last line
/// (a crash mid-write) still load.
#[must_use]
pub fn parse_session_entries(content: &str) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    for line in content.trim().split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        if let Some(entry) = parse_session_entry_line(line) {
            entries.push(entry);
        }
    }
    entries
}

/// Parses one line, answering `None` for a blank or malformed one.
fn parse_session_entry_line(line: &str) -> Option<FileEntry> {
    if line.trim().is_empty() {
        return None;
    }
    let value: Json = serde_json::from_str(line).ok()?;
    let mut entry = parse_file_entry(&value)?;
    // An entry's payload is replayed verbatim: an export, a rewrite or the protocol's `getEntries`
    // must keep the member order the file had, and `serde_json`'s map has already sorted it. So every
    // stored object member is re-read from the line through this workspace's ordered value, which is
    // the one a writer reproduces; the second parse is the price of the order, and it happens once per
    // line at load time. The entry's own members are not re-read: a writer spells those itself.
    if let FileEntry::Entry(entry) = &mut entry {
        if let Ok(ordered) = JsonValue::parse(line) {
            reorder_payloads(entry, &ordered);
        }
    }
    Some(entry)
}

/// Replaces an entry's stored object members with the ones the line holds, in the line's order.
fn reorder_payloads(entry: &mut SessionEntry, line: &JsonValue) {
    // A stored member is present exactly when the line spells it, which is what `Option` means here:
    // `null` and an absent member both clear it, as `optional_json_member` decides for the parse.
    let optional = |name: &str| {
        line.get(name)
            .filter(|value| !matches!(value, JsonValue::Null))
            .cloned()
    };
    match entry {
        SessionEntry::Message { message, .. } => {
            *message = optional("message").unwrap_or_default();
        }
        SessionEntry::Usage { usage, .. } => {
            *usage = optional("usage").unwrap_or_default();
        }
        SessionEntry::Compaction {
            details,
            usage,
            system_message,
            ..
        } => {
            *details = optional("details");
            *usage = optional("usage");
            *system_message = optional("systemMessage");
        }
        SessionEntry::BranchSummary { details, usage, .. } => {
            *details = optional("details");
            *usage = optional("usage");
        }
        SessionEntry::Custom { data, .. } => {
            *data = optional("data");
        }
        SessionEntry::CustomMessage {
            content, details, ..
        } => {
            *content = optional("content").unwrap_or_default();
            *details = optional("details");
        }
        SessionEntry::ContextEdit { replacement, .. } => {
            *replacement = optional("replacement");
        }
        SessionEntry::Unknown { raw, .. } => {
            *raw = line.clone();
        }
        SessionEntry::ThinkingLevelChange { .. }
        | SessionEntry::ModelChange { .. }
        | SessionEntry::Label { .. }
        | SessionEntry::SessionInfo { .. } => {}
    }
}

/// Classifies a parsed JSON object as a header or an entry.
fn parse_file_entry(value: &Json) -> Option<FileEntry> {
    let kind = value.get("type")?.as_str()?;
    if kind == "session" {
        return Some(FileEntry::Header(SessionHeader {
            version: value
                .get("version")
                .and_then(Json::as_u64)
                .map(|version| version as u32),
            id: value.get("id")?.as_str()?.to_owned(),
            timestamp: string_member(value, "timestamp").unwrap_or_default(),
            cwd: string_member(value, "cwd").unwrap_or_default(),
            parent_session: string_member(value, "parentSession"),
        }));
    }
    Some(FileEntry::Entry(parse_session_entry(value, kind)))
}

/// Reads a string member, treating a non-string as absent.
fn string_member(value: &Json, name: &str) -> Option<String> {
    value.get(name).and_then(Json::as_str).map(str::to_owned)
}

/// Reads an optional JSON member, treating `null` as absent.
fn optional_json_member(value: &Json, name: &str) -> Option<JsonValue> {
    match value.get(name) {
        None | Some(Json::Null) => None,
        Some(other) => JsonValue::parse(&other.to_string()).ok(),
    }
}

/// Reads the `parentId`, where `null` and a missing member both mean a root.
fn parent_id_member(value: &Json) -> Option<String> {
    value
        .get("parentId")
        .and_then(Json::as_str)
        .map(str::to_owned)
}

/// Classifies one non-header entry.
fn parse_session_entry(value: &Json, kind: &str) -> SessionEntry {
    let id = string_member(value, "id").unwrap_or_default();
    let parent_id = parent_id_member(value);
    let timestamp = string_member(value, "timestamp").unwrap_or_default();
    let raw = || JsonValue::parse(&value.to_string()).unwrap_or_default();

    match kind {
        "message" => SessionEntry::Message {
            id,
            parent_id,
            timestamp,
            message: optional_json_member(value, "message").unwrap_or_default(),
        },
        "thinking_level_change" => SessionEntry::ThinkingLevelChange {
            id,
            parent_id,
            timestamp,
            thinking_level: string_member(value, "thinkingLevel").unwrap_or_default(),
        },
        "model_change" => SessionEntry::ModelChange {
            id,
            parent_id,
            timestamp,
            provider: string_member(value, "provider").unwrap_or_default(),
            model_id: string_member(value, "modelId").unwrap_or_default(),
        },
        "usage" => SessionEntry::Usage {
            id,
            parent_id,
            timestamp,
            kind: string_member(value, "kind").unwrap_or_default(),
            provider: string_member(value, "provider").unwrap_or_default(),
            model: string_member(value, "model").unwrap_or_default(),
            usage: optional_json_member(value, "usage").unwrap_or_default(),
            note: string_member(value, "note"),
        },
        "compaction" => SessionEntry::Compaction {
            id,
            parent_id,
            timestamp,
            summary: string_member(value, "summary").unwrap_or_default(),
            first_kept_entry_id: string_member(value, "firstKeptEntryId").unwrap_or_default(),
            first_kept_entry_index: value
                .get("firstKeptEntryIndex")
                .and_then(Json::as_u64)
                .map(|index| index as usize),
            tokens_before: value
                .get("tokensBefore")
                .and_then(Json::as_f64)
                .unwrap_or(0.0),
            details: optional_json_member(value, "details"),
            usage: optional_json_member(value, "usage"),
            from_hook: value.get("fromHook").and_then(Json::as_bool),
            system_message: optional_json_member(value, "systemMessage"),
        },
        "branch_summary" => SessionEntry::BranchSummary {
            id,
            parent_id,
            timestamp,
            from_id: string_member(value, "fromId").unwrap_or_default(),
            summary: string_member(value, "summary").unwrap_or_default(),
            details: optional_json_member(value, "details"),
            usage: optional_json_member(value, "usage"),
            from_hook: value.get("fromHook").and_then(Json::as_bool),
        },
        "custom" => SessionEntry::Custom {
            id,
            parent_id,
            timestamp,
            custom_type: string_member(value, "customType").unwrap_or_default(),
            data: optional_json_member(value, "data"),
        },
        "custom_message" => SessionEntry::CustomMessage {
            id,
            parent_id,
            timestamp,
            custom_type: string_member(value, "customType").unwrap_or_default(),
            content: optional_json_member(value, "content").unwrap_or_default(),
            details: optional_json_member(value, "details"),
            display: value
                .get("display")
                .and_then(Json::as_bool)
                .unwrap_or(false),
        },
        "context_edit" => SessionEntry::ContextEdit {
            id,
            parent_id,
            timestamp,
            target_id: string_member(value, "targetId").unwrap_or_default(),
            replacement: optional_json_member(value, "replacement"),
        },
        "label" => SessionEntry::Label {
            id,
            parent_id,
            timestamp,
            target_id: string_member(value, "targetId").unwrap_or_default(),
            label: string_member(value, "label"),
        },
        "session_info" => SessionEntry::SessionInfo {
            id,
            parent_id,
            timestamp,
            name: string_member(value, "name"),
        },
        _ => SessionEntry::Unknown {
            id,
            parent_id,
            timestamp,
            raw: raw(),
        },
    }
}

/// Turns a parsed message body into an [`AgentMessage`] when it has the shape one needs.
///
/// The session stores what the file said; this is the one place that decides whether a file's message
/// is a message this build can carry into a request. A body that does not parse is reported as absent
/// rather than guessed at, and [`build_session_projection`] then contributes nothing for that entry -
/// the same answer the original gives for an entry kind it does not convert.
#[must_use]
pub fn agent_message_from_json(message: &JsonValue) -> Option<AgentMessage> {
    let text = message.to_json_text();
    serde_json::from_str::<AgentMessage>(&text).ok()
}

/// Loads a session file's entries, `loadEntriesFromFile`.
///
/// A file whose first entry is not a valid header is not a session, and answers empty rather than
/// exposing entries nothing can interpret. A file not ending in a newline is repaired by appending one,
/// which is what the original's `appendFileSync` does: the next append would otherwise concatenate onto
/// the last line.
#[must_use]
pub fn load_entries_from_file(file_path: &str, _platform: PathPlatform) -> Vec<FileEntry> {
    let options = PathInputOptions::default();
    let resolved = normalize_path(file_path, &options);
    let Ok(bytes) = std::fs::read(&resolved) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&bytes);

    let mut entries = Vec::new();
    let mut pending = String::new();
    let mut saw_newline_at_end = false;
    for (index, piece) in text.split('\n').enumerate() {
        let is_last = index == text.split('\n').count() - 1;
        if !is_last {
            let mut line = std::mem::take(&mut pending);
            line.push_str(piece);
            if let Some(entry) = parse_session_entry_line(&line) {
                entries.push(entry);
            }
            saw_newline_at_end = true;
        } else {
            pending.push_str(piece);
            saw_newline_at_end = false;
        }
    }
    if !pending.is_empty() {
        if let Some(entry) = parse_session_entry_line(&pending) {
            entries.push(entry);
        }
    }

    // Validate the header before repairing the file.
    match entries.first() {
        Some(FileEntry::Header(_)) => {}
        _ => return Vec::new(),
    }
    let _ = saw_newline_at_end;

    if !text.ends_with('\n') {
        if let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(&resolved) {
            let _ = file.write_all(b"\n");
        }
    }
    entries
}

/// Reads only a file's header, `readSessionHeader`, within the bounded scan.
///
/// # Errors
///
/// [`SessionHeaderScanLimitError`] when the header lies past the scan limit. Every other read failure
/// is reported as `Ok(None)`: the original's `readSync` on a missing file throws, and its callers all
/// treat that as "not a session".
pub fn read_session_header(
    file_path: &str,
    _platform: PathPlatform,
) -> Result<Option<SessionHeader>, SessionHeaderScanLimitError> {
    let options = PathInputOptions::default();
    let resolved = normalize_path(file_path, &options);
    let Ok(file) = std::fs::File::open(&resolved) else {
        return Ok(None);
    };
    use std::io::Read;
    let mut reader = std::io::BufReader::with_capacity(SESSION_HEADER_READ_BUFFER_SIZE, file);
    let mut scanned = Vec::new();
    let mut chunk = [0u8; SESSION_HEADER_READ_BUFFER_SIZE];

    loop {
        if scanned.len() >= MAX_SESSION_HEADER_SCAN_BYTES {
            // Probe for EOF, so a header ending exactly at the limit is still accepted.
            let mut probe = [0u8; 1];
            match reader.read(&mut probe) {
                Ok(0) => break,
                Ok(_) => {
                    return Err(SessionHeaderScanLimitError {
                        path: file_path.to_owned(),
                    });
                }
                Err(_) => return Ok(None),
            }
        }
        let remaining = MAX_SESSION_HEADER_SCAN_BYTES - scanned.len();
        let want = remaining.min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(read) => {
                scanned.extend_from_slice(&chunk[..read]);
                // A complete line is enough to decide, and the first non-blank line is the header.
                if let Some(candidate) = first_header_candidate(&scanned) {
                    return Ok(candidate);
                }
            }
            Err(_) => return Ok(None),
        }
    }
    Ok(first_header_candidate(&scanned).flatten())
}

/// The first parsed line of a partial read, `parseSessionHeaderCandidate`'s decision.
///
/// `None` inside the outer `Option` means "the file is not a session" (a parsed line that is not a
/// header); the outer `None` means "keep scanning".
fn first_header_candidate(bytes: &[u8]) -> Option<Option<SessionHeader>> {
    let text = String::from_utf8_lossy(bytes);
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        let Some(entry) = parse_session_entry_line(line) else {
            continue;
        };
        return Some(match entry {
            FileEntry::Header(header) => Some(header),
            FileEntry::Entry(_) => None,
        });
    }
    None
}

/// The header, treating any failure as "not a session", `readSessionHeaderForDiscovery`.
fn read_session_header_for_discovery(
    file_path: &str,
    platform: PathPlatform,
) -> Option<SessionHeader> {
    read_session_header(file_path, platform).ok().flatten()
}

/// Whether a header's cwd is the one being searched for.
fn session_cwd_matches(cwd: Option<&str>, resolved_cwd: &str, platform: PathPlatform) -> bool {
    let options = PathInputOptions::default();
    match cwd {
        Some(cwd) if !cwd.is_empty() => {
            paths_equal(&resolve_path(cwd, "", &options), resolved_cwd, platform)
        }
        _ => false,
    }
}

/// The most recent session in a directory, `findMostRecentSession`.
#[must_use]
pub fn find_most_recent_session(
    session_dir: &str,
    cwd: Option<&str>,
    platform: PathPlatform,
) -> Option<String> {
    let options = PathInputOptions::default();
    let resolved_dir = normalize_path(session_dir, &options);
    let resolved_cwd = cwd.map(|cwd| resolve_path(cwd, "", &options));

    let Ok(read_dir) = std::fs::read_dir(&resolved_dir) else {
        return None;
    };
    let mut files: Vec<(String, f64)> = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let path = join_path(&resolved_dir, &name, platform);
        let mtime = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        files.push((path, mtime));
    }
    // Newest first, as the original sorts.
    files.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    for (path, _) in files {
        let Some(header) = read_session_header_for_discovery(&path, platform) else {
            continue;
        };
        match &resolved_cwd {
            Some(resolved) => {
                if session_cwd_matches(Some(&header.cwd), resolved, platform) {
                    return Some(path);
                }
            }
            None => return Some(path),
        }
    }
    None
}

/// Migrates a file's entries to the current version, `migrateSessionEntries`.
///
/// v1 → v2 adds the tree: ids and parent links, and `firstKeptEntryIndex` becomes an id. v2 → v3
/// renames the `hookMessage` role to `custom`. Both are in place, as the original's are, because a
/// rewrite must reproduce what the migration produced.
pub fn migrate_session_entries(entries: &mut [FileEntry]) {
    let version = entries
        .iter()
        .find_map(|entry| match entry {
            FileEntry::Header(header) => Some(header.version.unwrap_or(1)),
            FileEntry::Entry(_) => None,
        })
        .unwrap_or(1);
    if version >= CURRENT_SESSION_VERSION {
        return;
    }
    if version < 2 {
        migrate_v1_to_v2(entries);
    }
    if version < 3 {
        migrate_v2_to_v3(entries);
    }
}

/// v1 → v2: add the tree structure, in place.
fn migrate_v1_to_v2(entries: &mut [FileEntry]) {
    let mut used: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut previous: Option<String> = None;
    // Each entry's assigned id, by its position in the file, so a compaction's
    // `firstKeptEntryIndex` can be resolved once every id exists. A v1 compaction names its first
    // kept entry by position; the ids are assigned in this same pass, and the index is a position in
    // the *whole* file (header included), which is why the table is indexed the same way.
    let mut id_at: Vec<Option<String>> = vec![None; entries.len()];

    for (index, entry) in entries.iter_mut().enumerate() {
        match entry {
            FileEntry::Header(header) => {
                header.version = Some(2);
            }
            FileEntry::Entry(entry) => {
                let id = if entry.id().is_empty() {
                    generate_id(&used)
                } else {
                    entry.id().to_owned()
                };
                used.insert(id.clone());
                entry.set_identity(id.clone(), previous.clone());
                previous = Some(id.clone());
                id_at[index] = Some(id);
            }
        }
    }

    // The index -> id conversion, after the ids exist. The original reads
    // `entries[comp.firstKeptEntryIndex]` on the file array, so a compaction's own index is a
    // position in the file, not among the entries.
    for (index, entry) in entries.iter_mut().enumerate() {
        let FileEntry::Entry(SessionEntry::Compaction {
            id,
            first_kept_entry_id,
            first_kept_entry_index,
            ..
        }) = entry
        else {
            let _ = index;
            continue;
        };
        let Some(position) = *first_kept_entry_index else {
            continue;
        };
        // A target that is not an entry (the header, or past the end) leaves the id as it was, which
        // is the original's `if (targetEntry && targetEntry.type !== "session")` guard.
        if let Some(Some(target)) = id_at.get(position) {
            if target != id {
                *first_kept_entry_id = target.clone();
            }
        }
        *first_kept_entry_index = None;
    }
}

/// v2 → v3: rename the `hookMessage` role to `custom`, in place.
fn migrate_v2_to_v3(entries: &mut [FileEntry]) {
    for entry in entries.iter_mut() {
        match entry {
            FileEntry::Header(header) => header.version = Some(3),
            FileEntry::Entry(SessionEntry::Message { message, .. }) => {
                if let JsonValue::Object(object) = message {
                    if object.get("role").and_then(JsonValue::as_str) == Some("hookMessage") {
                        object.insert("role", JsonValue::String("custom".to_owned()));
                    }
                }
            }
            FileEntry::Entry(_) => {}
        }
    }
}

/// A unique short id, `generateId`.
///
/// The original tries 100 short ids before falling back to a full UUID. `used` is the id set, so the
/// same loop is what keeps a collision out of the file.
fn generate_id(used: &std::collections::BTreeSet<String>) -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};

    for attempt in 0..100u64 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(attempt);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        let id = format!("{:08x}", (hasher.finish() & 0xFFFF_FFFF) as u32);
        if !used.contains(&id) {
            return id;
        }
    }
    random_uuid_like()
}

impl SessionEntry {
    /// Sets an entry's id and parent, which only a migration does.
    fn set_identity(&mut self, new_id: String, new_parent: Option<String>) {
        let (id, parent_id) = match self {
            SessionEntry::Message { id, parent_id, .. }
            | SessionEntry::ThinkingLevelChange { id, parent_id, .. }
            | SessionEntry::ModelChange { id, parent_id, .. }
            | SessionEntry::Usage { id, parent_id, .. }
            | SessionEntry::Compaction { id, parent_id, .. }
            | SessionEntry::BranchSummary { id, parent_id, .. }
            | SessionEntry::Custom { id, parent_id, .. }
            | SessionEntry::CustomMessage { id, parent_id, .. }
            | SessionEntry::ContextEdit { id, parent_id, .. }
            | SessionEntry::Label { id, parent_id, .. }
            | SessionEntry::SessionInfo { id, parent_id, .. }
            | SessionEntry::Unknown { id, parent_id, .. } => (id, parent_id),
        };
        *id = new_id;
        *parent_id = new_parent;
    }

    /// Serialises the entry as one JSONL line, member order as the original writes it.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = dpi_ai_core::JsonObject::new();
        let mut put = |key: &str, value: JsonValue| {
            object.insert(key.to_owned(), value);
        };
        let string = |text: &str| {
            JsonValue::parse(&Json::String(text.to_owned()).to_string()).unwrap_or_default()
        };
        let opt_string = |text: &Option<String>| match text {
            Some(text) => Json::String(text.clone()).to_string(),
            None => "null".to_owned(),
        };

        match self {
            SessionEntry::Message {
                id,
                parent_id,
                timestamp,
                message,
            } => {
                put("type", string("message"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("message", message.clone());
            }
            SessionEntry::ThinkingLevelChange {
                id,
                parent_id,
                timestamp,
                thinking_level,
            } => {
                put("type", string("thinking_level_change"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("thinkingLevel", string(thinking_level));
            }
            SessionEntry::ModelChange {
                id,
                parent_id,
                timestamp,
                provider,
                model_id,
            } => {
                put("type", string("model_change"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("provider", string(provider));
                put("modelId", string(model_id));
            }
            SessionEntry::Usage {
                id,
                parent_id,
                timestamp,
                kind,
                provider,
                model,
                usage,
                note,
            } => {
                put("type", string("usage"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("kind", string(kind));
                put("provider", string(provider));
                put("model", string(model));
                put("usage", usage.clone());
                if let Some(note) = note {
                    put("note", string(note));
                }
            }
            SessionEntry::Compaction {
                id,
                parent_id,
                timestamp,
                summary,
                first_kept_entry_id,
                // A v1 index is a migration input, never a written member: the migration clears it.
                first_kept_entry_index: _,
                tokens_before,
                details,
                usage,
                from_hook,
                system_message,
            } => {
                put("type", string("compaction"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("summary", string(summary));
                put("firstKeptEntryId", string(first_kept_entry_id));
                put(
                    "tokensBefore",
                    JsonValue::parse(&format!("{tokens_before}")).unwrap_or_default(),
                );
                if let Some(details) = details {
                    put("details", details.clone());
                }
                if let Some(usage) = usage {
                    put("usage", usage.clone());
                }
                if let Some(from_hook) = from_hook {
                    put(
                        "fromHook",
                        JsonValue::parse(&from_hook.to_string()).unwrap_or_default(),
                    );
                }
                if let Some(system_message) = system_message {
                    put("systemMessage", system_message.clone());
                }
            }
            SessionEntry::BranchSummary {
                id,
                parent_id,
                timestamp,
                from_id,
                summary,
                details,
                usage,
                from_hook,
            } => {
                put("type", string("branch_summary"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("fromId", string(from_id));
                put("summary", string(summary));
                if let Some(details) = details {
                    put("details", details.clone());
                }
                if let Some(usage) = usage {
                    put("usage", usage.clone());
                }
                if let Some(from_hook) = from_hook {
                    put(
                        "fromHook",
                        JsonValue::parse(&from_hook.to_string()).unwrap_or_default(),
                    );
                }
            }
            SessionEntry::Custom {
                id,
                parent_id,
                timestamp,
                custom_type,
                data,
            } => {
                put("type", string("custom"));
                put("customType", string(custom_type));
                if let Some(data) = data {
                    put("data", data.clone());
                }
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
            }
            SessionEntry::CustomMessage {
                id,
                parent_id,
                timestamp,
                custom_type,
                content,
                details,
                display,
            } => {
                put("type", string("custom_message"));
                put("customType", string(custom_type));
                put("content", content.clone());
                put(
                    "display",
                    JsonValue::parse(&display.to_string()).unwrap_or_default(),
                );
                if let Some(details) = details {
                    put("details", details.clone());
                }
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
            }
            SessionEntry::ContextEdit {
                id,
                parent_id,
                timestamp,
                target_id,
                replacement,
            } => {
                put("type", string("context_edit"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("targetId", string(target_id));
                match replacement {
                    Some(replacement) => put("replacement", replacement.clone()),
                    None => put("replacement", JsonValue::parse("null").unwrap_or_default()),
                }
            }
            SessionEntry::Label {
                id,
                parent_id,
                timestamp,
                target_id,
                label,
            } => {
                put("type", string("label"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                put("targetId", string(target_id));
                put(
                    "label",
                    JsonValue::parse(&opt_string(label)).unwrap_or_default(),
                );
            }
            SessionEntry::SessionInfo {
                id,
                parent_id,
                timestamp,
                name,
            } => {
                put("type", string("session_info"));
                put("id", string(id));
                put(
                    "parentId",
                    JsonValue::parse(&opt_string(parent_id)).unwrap_or_default(),
                );
                put("timestamp", string(timestamp));
                if let Some(name) = name {
                    put("name", string(name));
                }
            }
            SessionEntry::Unknown { raw, .. } => return raw.clone(),
        }
        JsonValue::Object(object)
    }
}

/// The header as one JSONL line.
impl SessionHeader {
    /// Serialises the header with the member order the original writes.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut object = dpi_ai_core::JsonObject::new();
        object.insert(
            "type".to_owned(),
            JsonValue::parse("\"session\"").unwrap_or_default(),
        );
        if let Some(version) = self.version {
            object.insert(
                "version".to_owned(),
                JsonValue::parse(&version.to_string()).unwrap_or_default(),
            );
        }
        object.insert(
            "id".to_owned(),
            JsonValue::parse(&Json::String(self.id.clone()).to_string()).unwrap_or_default(),
        );
        object.insert(
            "timestamp".to_owned(),
            JsonValue::parse(&Json::String(self.timestamp.clone()).to_string()).unwrap_or_default(),
        );
        object.insert(
            "cwd".to_owned(),
            JsonValue::parse(&Json::String(self.cwd.clone()).to_string()).unwrap_or_default(),
        );
        if let Some(parent) = &self.parent_session {
            object.insert(
                "parentSession".to_owned(),
                JsonValue::parse(&Json::String(parent.clone()).to_string()).unwrap_or_default(),
            );
        }
        JsonValue::Object(object)
    }
}

impl FileEntry {
    /// The line this entry occupies in the file.
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        match self {
            FileEntry::Header(header) => header.to_json(),
            FileEntry::Entry(entry) => entry.to_json(),
        }
    }
}

// The store itself, and the context builders, continue in `session_manager/store.rs` and
// `session_manager/context.rs` to keep this file to one concept per section.
pub use context::{
    build_context_entries, build_session_context, build_session_path, build_session_projection,
    get_latest_compaction_entry, project_context_entry, session_entry_to_context_messages,
};
pub use store::{SessionManager, iso_timestamp};

pub mod context;
pub mod store;

/// `node:path.win32.resolve` for a path that is already absolute, which is all this needs.
///
/// A relative path is resolved against the process's directory only on Windows itself; for the Windows
/// answer on another host, a relative path is joined under `C:\\`, which is what
/// `path.win32.resolve("x")` would answer on a drive-less host. Every caller here passes an absolute
/// path, so that branch is a fallback rather than the path a test takes.
fn resolve_windows(path: &str) -> String {
    let unified = path.replace('/', "\\");
    let absolute = unified.len() >= 3
        && unified.as_bytes()[1] == b':'
        && unified.as_bytes()[0].is_ascii_alphabetic()
        && unified.as_bytes()[2] == b'\\';
    // An already-rooted path - a drive-absolute one or a UNC one - is used as it is; anything else is
    // joined under `C:\\`, which is what `path.win32.resolve` answers on a drive-less host.
    let with_root = if absolute || unified.starts_with("\\\\") {
        unified
    } else {
        format!("C:\\{}", unified.trim_start_matches('\\'))
    };
    // Collapse `.` and `..`, and drop a trailing separator, as `path.win32.resolve` does.
    let mut parts: Vec<&str> = Vec::new();
    let drive = &with_root[..2];
    for part in with_root[2..].split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("{drive}\\{}\\{}", parts.join("\\"), "")
        .trim_end_matches('\\')
        .to_owned()
}
