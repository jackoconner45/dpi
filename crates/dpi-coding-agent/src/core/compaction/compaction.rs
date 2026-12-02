// Compaction's decisions: when to compact, where to cut, and what the summary is asked for.
// `core/compaction/compaction.ts`.
//
// The original is 1,106 lines, and it splits cleanly in two. The half in this file is *arithmetic over
// the transcript*: the threshold test, the cut-point search, the projected-context estimate, the
// prompts, the failure kind, and `prepareCompaction`, which produces everything `compact` needs. None
// of it calls a model, which is why it can be verified against the original directly.
//
// The other half - the request, its retry, and the answer's refusals - is
// [`crate::core::compaction::summarize`]; [`compact`] here is the orchestration the original keeps in
// this file: the history summary, a split turn's prefix, and the merge with the file-operation footer.
// Both halves are under `tests/coding_agent_compaction.rs`.
//
// ## The three decisions a plausible port gets wrong
//
//   * **`shouldCompact` is strictly greater than.** `contextTokens > contextWindow - reserveTokens`.
//     `>=` compacts one token early, which is invisible until a session sits exactly on the boundary.
//   * **A cut never lands on a tool result.** A tool result must follow the tool call that produced it,
//     so cutting there would send a result whose call was summarized away. The cut moves to the nearest
//     valid point at or after the budget is exceeded, and only falls back to the last valid point when
//     none exists after.
//   * **`estimateProjectedContextTokens` distrusts a usage recorded before an edit or compaction.** A
//     usage figure measured before a context edit describes a transcript that no longer exists, so when
//     the entry that carried it precedes the newest `context_edit`/`compaction` boundary the estimate
//     falls back to recomputing every message. A port that always trusted the usage would under-count
//     after every edit and compact too late.
//
// ## The clock
//
// `Date.now()` appears once, in `buildSummarizationContext`, and only as a message timestamp. It is
// `now_ms` here, so a recorded prompt is reproducible.

use dpi_agent::{AgentMessage, Clock, StreamFn};
use dpi_ai::retry::Sleeper;
use dpi_ai_core::Usage;
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::message::{UserContent, UserRole};
use dpi_ai_core::{JsNumber, Message, TextContent, UserMessage};

use crate::core::compaction::estimate::estimate_tokens;
use crate::core::compaction::summarize::{self, SummarizationRequest};
use crate::core::compaction::utils::{
    FileOperations, SUMMARIZATION_SYSTEM_PROMPT, compute_file_lists, create_file_ops,
    extract_file_ops_from_message, format_file_operations, serialize_conversation,
};
use crate::core::usage_totals::combine_usage;
use crate::messages::convert_to_llm;
use crate::session_manager::{
    ProjectedSessionEntry, SessionEntry, SessionProjection, session_entry_to_context_messages,
};

// -------------------------------------------------------------------------------------------------
// Settings and the threshold.
// -------------------------------------------------------------------------------------------------

/// The compaction settings the original's `CompactionSettings` carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactionSettings {
    /// Whether compaction runs at all.
    pub enabled: bool,
    /// Tokens held back so the summarization request itself fits.
    pub reserve_tokens: i64,
    /// Tokens of recent conversation kept verbatim.
    pub keep_recent_tokens: i64,
}

/// `DEFAULT_COMPACTION_SETTINGS`.
pub const DEFAULT_COMPACTION_SETTINGS: CompactionSettings = CompactionSettings {
    enabled: true,
    reserve_tokens: 16_384,
    keep_recent_tokens: 20_000,
};

impl Default for CompactionSettings {
    fn default() -> Self {
        DEFAULT_COMPACTION_SETTINGS
    }
}

/// `calculateContextTokens`: the native total when the provider supplied one, else the components.
///
/// The original writes `usage.totalTokens || ...`, so a total of **0** is falsy and the components are
/// used. That is not pedantry: a provider that reports `totalTokens: 0` with nonzero components would
/// otherwise read as an empty context.
#[must_use]
pub fn calculate_context_tokens(usage: &Usage) -> f64 {
    let total = usage.total_tokens.get();
    if total != 0.0 {
        return total;
    }
    usage.input.get() + usage.output.get() + usage.cache_read.get() + usage.cache_write.get()
}

/// `shouldCompact`: the threshold test, with the original's strict comparison.
#[must_use]
pub fn should_compact(
    context_tokens: f64,
    context_window: f64,
    settings: CompactionSettings,
) -> bool {
    if !settings.enabled {
        return false;
    }
    context_tokens > context_window - settings.reserve_tokens as f64
}

// -------------------------------------------------------------------------------------------------
// Usage from the transcript.
// -------------------------------------------------------------------------------------------------

/// `getAssistantUsage`: a usable usage figure, or none.
///
/// Three exclusions, and each is a real case: an aborted message never finished, an error message has
/// no context cost, and an all-zero usage means the provider reported nothing. Returning any of them
/// would make the estimate describe a request that never happened.
fn get_assistant_usage(message: &AgentMessage) -> Option<Usage> {
    let AgentMessage::Llm(Message::Assistant(assistant)) = message else {
        return None;
    };
    if matches!(
        assistant.stop_reason,
        dpi_ai_core::StopReason::Aborted | dpi_ai_core::StopReason::Error
    ) {
        return None;
    }
    let usage = &assistant.usage;
    if calculate_context_tokens(usage) > 0.0 {
        Some(usage.clone())
    } else {
        None
    }
}

/// Whether an entry is a compaction boundary.
fn is_compaction_entry(entry: &SessionEntry) -> bool {
    matches!(entry, SessionEntry::Compaction { .. })
}

/// Whether an entry is a context edit.
fn is_context_edit_entry(entry: &SessionEntry) -> bool {
    matches!(entry, SessionEntry::ContextEdit { .. })
}

/// The message an entry carries, when it is a message entry.
///
/// The entry holds its message as JSON because a file may carry a shape this build cannot represent, so
/// this parses rather than copies - and answers `None` for an entry that is not a message or whose
/// payload does not parse.
fn entry_message(entry: &SessionEntry) -> Option<AgentMessage> {
    entry.agent_message()
}

/// `getLastAssistantUsage`: the newest usable usage along a path.
#[must_use]
pub fn get_last_assistant_usage(entries: &[SessionEntry]) -> Option<Usage> {
    entries
        .iter()
        .rev()
        .find_map(|entry| entry_message(entry).as_ref().and_then(get_assistant_usage))
}

/// `ContextUsageEstimate`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextUsageEstimate {
    /// The estimated context size.
    pub tokens: f64,
    /// The part of it that came from a provider's usage figure.
    pub usage_tokens: f64,
    /// The part estimated by `estimate_tokens` for messages after that usage.
    pub trailing_tokens: f64,
    /// The index of the message whose usage was used, when one was.
    pub last_usage_index: Option<usize>,
}

/// `estimateContextTokens`: a provider's figure plus the messages that followed it.
///
/// The point of the split is that a usage figure covers everything up to and including its own message,
/// so anything appended after it must be estimated separately - otherwise a long user message just
/// typed would not count towards the threshold at all.
#[must_use]
pub fn estimate_context_tokens(messages: &[AgentMessage]) -> ContextUsageEstimate {
    let usage_info = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| get_assistant_usage(message).map(|usage| (index, usage)));

    let Some((index, usage)) = usage_info else {
        let estimated: f64 = messages.iter().map(estimate_tokens).sum();
        return ContextUsageEstimate {
            tokens: estimated,
            usage_tokens: 0.0,
            trailing_tokens: estimated,
            last_usage_index: None,
        };
    };

    let usage_tokens = calculate_context_tokens(&usage);
    let trailing_tokens: f64 = messages[index + 1..].iter().map(estimate_tokens).sum();
    ContextUsageEstimate {
        tokens: usage_tokens + trailing_tokens,
        usage_tokens,
        trailing_tokens,
        last_usage_index: Some(index),
    }
}

/// `estimateProjectedContextTokens`: the estimate, unless its usage predates an edit or a compaction.
///
/// The original walks the projection to find which *entry* carried the usage, then compares that
/// entry's position against the newest `context_edit`/`compaction`. Only when the usage comes after
/// that boundary is it trustworthy; otherwise every message is re-estimated.
#[must_use]
pub fn estimate_projected_context_tokens(
    projection: &SessionProjection,
    branch_entries: &[SessionEntry],
) -> ContextUsageEstimate {
    let estimate = estimate_context_tokens(&projection.messages);
    if let Some(last_usage_index) = estimate.last_usage_index {
        let mut projected_index = 0usize;
        let mut usage_entry_id: Option<&str> = None;
        for entry in &projection.entries {
            let next = projected_index + entry.messages.len();
            if last_usage_index < next {
                usage_entry_id = Some(entry.source_entry.id());
                break;
            }
            projected_index = next;
        }

        let usage_entry_index = usage_entry_id
            .and_then(|id| branch_entries.iter().position(|entry| entry.id() == id))
            .map_or(-1i64, |index| index as i64);
        // The newest boundary that invalidates a usage figure, or -1 when the path has none.
        let latest_invalidating = branch_entries
            .iter()
            .rposition(|entry| is_context_edit_entry(entry) || is_compaction_entry(entry))
            .map_or(-1i64, |index| index as i64);

        if usage_entry_index > latest_invalidating {
            return estimate;
        }
    }

    // The fallback: the current system message plus every non-system message, estimated.
    // `getCurrentSystemMessage` reads LLM messages, so the projection is converted first; its answer is
    // a system message whose cost is estimated the same way as any other.
    let llm_messages = convert_to_llm(&projection.messages);
    let current_system = dpi_ai_core::get_current_system_message(&llm_messages);
    let mut tokens = current_system.map_or(0.0, |system| {
        estimate_tokens(&AgentMessage::Llm(Message::System(system)))
    });
    for message in &projection.messages {
        if !matches!(message, AgentMessage::Llm(Message::System(_))) {
            tokens += estimate_tokens(message);
        }
    }
    ContextUsageEstimate {
        tokens,
        usage_tokens: 0.0,
        trailing_tokens: tokens,
        last_usage_index: None,
    }
}

// -------------------------------------------------------------------------------------------------
// Cut points.
// -------------------------------------------------------------------------------------------------

/// `isCutPointMessage`: which roles a cut may land on.
///
/// A tool result is excluded because it must follow its call. Every other role is a legal cut.
fn is_cut_point_message(message: &AgentMessage) -> bool {
    match message {
        // A tool result must follow its call, so it is never a cut point.
        AgentMessage::Llm(Message::ToolResult(_)) => false,
        AgentMessage::Llm(_) => true,
        // A custom entry (`bashExecution`, `custom`, a summary) is one of the original's cut roles.
        AgentMessage::Custom(_) => true,
    }
}

/// `isTurnStartMessage`: which roles begin a turn.
fn is_turn_start_message(message: &AgentMessage) -> bool {
    match message {
        AgentMessage::Llm(Message::User(_)) => true,
        // `assistant` and `toolResult` continue a turn; `system` is prompt state.
        AgentMessage::Llm(Message::Assistant(_) | Message::ToolResult(_) | Message::System(_)) => {
            false
        }
        // `bashExecution`, `custom`, `branchSummary` and `compactionSummary` all start one.
        AgentMessage::Custom(_) => true,
    }
}

/// `isTurnStartEntry`: an entry that contributes a turn-starting message.
fn is_turn_start_entry(entry: &SessionEntry) -> bool {
    if is_compaction_entry(entry) {
        return false;
    }
    session_entry_to_context_messages(entry)
        .iter()
        .any(is_turn_start_message)
}

/// `CutPointResult`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CutPointResult {
    /// The index of the first entry to keep.
    pub first_kept_entry_index: usize,
    /// The user-message index that started the split turn, or `None`.
    pub turn_start_index: Option<usize>,
    /// Whether the cut falls inside a turn.
    pub is_split_turn: bool,
}

/// `findTurnStartIndex`: the turn-starting entry at or before `entry_index`.
#[must_use]
pub fn find_turn_start_index(
    entries: &[SessionEntry],
    entry_index: usize,
    start_index: usize,
) -> Option<usize> {
    (start_index..=entry_index)
        .rev()
        .find(|&index| is_turn_start_entry(&entries[index]))
}

/// `findValidCutPoints`: the indices between `start` and `end` a cut may land on.
fn find_valid_cut_points(
    entries: &[SessionEntry],
    start_index: usize,
    end_index: usize,
) -> Vec<usize> {
    (start_index..end_index)
        .filter(|&index| {
            let entry = &entries[index];
            if is_compaction_entry(entry) {
                return false;
            }
            session_entry_to_context_messages(entry)
                .iter()
                .any(is_cut_point_message)
        })
        .collect()
}

/// `findCutPoint`: the entry to keep `keep_recent_tokens` from.
///
/// The walk is backwards from the newest entry, accumulating each entry's estimated cost. Once the
/// budget is reached the cut moves to the nearest valid point **at or after** that entry; if the
/// trailing tool results exceed the budget by themselves there is no such point, so the last valid one
/// is used - which keeps their assistant tool call rather than falling all the way back to the first
/// message.
#[must_use]
pub fn find_cut_point(
    entries: &[SessionEntry],
    start_index: usize,
    end_index: usize,
    keep_recent_tokens: f64,
) -> CutPointResult {
    let cut_points = find_valid_cut_points(entries, start_index, end_index);
    if cut_points.is_empty() {
        return CutPointResult {
            first_kept_entry_index: start_index,
            turn_start_index: None,
            is_split_turn: false,
        };
    }

    let mut accumulated = 0.0f64;
    let mut cut_index = cut_points[0];
    for index in (start_index..end_index).rev() {
        let message_tokens: f64 = session_entry_to_context_messages(&entries[index])
            .iter()
            .map(estimate_tokens)
            .sum();
        if message_tokens == 0.0 {
            continue;
        }
        accumulated += message_tokens;
        if accumulated >= keep_recent_tokens {
            cut_index = cut_points
                .iter()
                .copied()
                .find(|&candidate| candidate >= index)
                .unwrap_or_else(|| *cut_points.last().expect("cut points is not empty"));
            break;
        }
    }

    // Absorb adjacent metadata entries: they add nothing to context, so keeping them costs nothing and
    // stops a `label` or `session_info` from being summarized away pointlessly.
    while cut_index > start_index {
        let previous = &entries[cut_index - 1];
        if is_compaction_entry(previous) || !session_entry_to_context_messages(previous).is_empty()
        {
            break;
        }
        cut_index -= 1;
    }

    let starts_turn = is_turn_start_entry(&entries[cut_index]);
    // The original reads `startsTurn ? -1 : findTurnStartIndex(...)`, so a turn start is not searched
    // for when the cut already lands on one.
    let turn_start_index = if starts_turn {
        None
    } else {
        find_turn_start_index(entries, cut_index, start_index)
    };
    CutPointResult {
        first_kept_entry_index: cut_index,
        turn_start_index,
        is_split_turn: !starts_turn && turn_start_index.is_some(),
    }
}

// -------------------------------------------------------------------------------------------------
// Prompts and failure kinds.
// -------------------------------------------------------------------------------------------------

/// `SUMMARIZATION_PROMPT`: the initial checkpoint format.
pub const SUMMARIZATION_PROMPT: &str = "The messages above are a conversation to summarize. Create a structured context checkpoint summary that another LLM will use to continue the work.

Use this EXACT format:

## Goal
[What is the user trying to accomplish? Can be multiple items if the session covers different tasks.]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned by user]
- [Or \"(none)\" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Current work]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [Ordered list of what should happen next]

## Critical Context
- [Any data, examples, or references needed to continue]
- [Or \"(none)\" if not applicable]

Keep each section concise. Preserve exact file paths, function names, and error messages.";

/// `UPDATE_SUMMARIZATION_INSTRUCTIONS`: the rules for folding new messages into an existing summary.
pub const UPDATE_SUMMARIZATION_INSTRUCTIONS: &str =
    "Update the existing structured summary with new information. RULES:
- PRESERVE all existing information from the previous summary
- ADD new progress, decisions, and context from the new messages
- UPDATE the Progress section: move items from \"In Progress\" to \"Done\" when completed
- UPDATE \"Next Steps\" based on what was accomplished
- PRESERVE exact file paths, function names, and error messages
- If something is no longer relevant, you may remove it

Use this EXACT format:

## Goal
[Preserve existing goals, add new ones if the task expanded]

## Constraints & Preferences
- [Preserve existing, add new ones discovered]

## Progress
### Done
- [x] [Include previously done items AND newly completed items]

### In Progress
- [ ] [Current work - update based on progress]

### Blocked
- [Current blockers - remove if resolved]

## Key Decisions
- **[Decision]**: [Brief rationale] (preserve all previous, add new)

## Next Steps
1. [Update based on current state]

## Critical Context
- [Preserve important context, add new if needed]

Keep each section concise. Preserve exact file paths, function names, and error messages.";

/// `UPDATE_SUMMARIZATION_PROMPT`: the update prompt's wrapper around the instructions.
#[must_use]
pub fn update_summarization_prompt() -> String {
    format!(
        "The messages above are NEW conversation messages to incorporate into the existing summary provided in <previous-summary> tags.\n\n{UPDATE_SUMMARIZATION_INSTRUCTIONS}"
    )
}

/// `TURN_PREFIX_SUMMARIZATION_PROMPT`: the prompt for the part of a split turn before the cut.
pub const TURN_PREFIX_SUMMARIZATION_PROMPT: &str = "The messages above are earlier context from an ongoing conversation. Later messages are stored separately and do not need to be reconstructed.

Create a concise checkpoint of the user's request and the progress shown above. This checkpoint will be placed before the later messages so the conversation can continue with the necessary context.

## Original Request
[What did the user ask for?]

## Progress So Far
- [Key decisions and work completed in these messages]

## Context Needed to Continue
- [Information from these messages needed to understand the later work]

Only summarize information explicitly present above. Do not infer or recreate later messages.";

/// `getSummarizationFailure`: why a summary cannot be persisted, or `None` when it can.
///
/// A `length` stop is a failure even though text arrived: the provider cut generation off at the cap,
/// so the summary is a fragment and must not become a checkpoint. The four messages reach the user, so
/// their wording is asserted rather than approximated.
#[must_use]
pub fn get_summarization_failure(
    response: &dpi_ai_core::AssistantMessage,
    label: &str,
) -> Option<String> {
    match response.stop_reason {
        dpi_ai_core::StopReason::Error => Some(format!(
            "{label} failed: {}",
            response
                .error_message
                .as_deref()
                .filter(|text| !text.is_empty())
                .unwrap_or("Unknown error")
        )),
        dpi_ai_core::StopReason::Length => Some(format!(
            "{label} failed: generation hit the token cap and the summary is incomplete"
        )),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------------
// Preparation.
// -------------------------------------------------------------------------------------------------

/// `CompactionDetails`: what a compaction entry records for file tracking.
///
/// `Deserialize` because the details are stored in the session file as written, so reading them back
/// goes through the same parse a v1 file's entry would.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionDetails {
    /// Files the summarized span read.
    pub read_files: Vec<String>,
    /// Files it modified.
    pub modified_files: Vec<String>,
}

/// `CompactionPreparation`: everything `compact` needs, computed without a model.
#[derive(Clone, Debug)]
pub struct CompactionPreparation {
    /// The id of the first entry to keep.
    pub first_kept_entry_id: String,
    /// The messages that will be summarized and discarded.
    pub messages_to_summarize: Vec<AgentMessage>,
    /// The messages of the split turn's prefix, when the cut is mid-turn.
    pub turn_prefix_messages: Vec<AgentMessage>,
    /// Whether the cut falls inside a turn.
    pub is_split_turn: bool,
    /// The projected context size before compaction.
    pub tokens_before: f64,
    /// The previous compaction's summary, for an iterative update.
    pub previous_summary: Option<String>,
    /// File operations extracted from the summarized messages.
    pub file_ops: FileOperations,
    /// The settings the decision was made with.
    pub settings: CompactionSettings,
}

/// `getMessagesFromProjectedEntryForCompaction`: an entry's conversation contribution.
///
/// A compaction entry contributes nothing even when it has messages, because its summary is replayed
/// separately; and system messages are prompt state rather than conversation, so neither is summarized.
fn messages_from_projected_entry(entry: &ProjectedSessionEntry) -> Vec<AgentMessage> {
    if is_compaction_entry(&entry.source_entry) {
        return Vec::new();
    }
    entry
        .messages
        .iter()
        .filter(|message| !matches!(message, AgentMessage::Llm(Message::System(_))))
        .cloned()
        .collect()
}

/// `extractFileOperations`: file operations from the previous compaction and from tool calls.
fn extract_file_operations(
    messages: &[AgentMessage],
    entries: &[SessionEntry],
    previous_compaction_index: Option<usize>,
) -> FileOperations {
    let mut file_ops = create_file_ops();

    // The previous compaction's own record, unless it came from a hook: a hook-generated summary has
    // no details this crate can trust.
    if let Some(index) = previous_compaction_index {
        if let SessionEntry::Compaction {
            details, from_hook, ..
        } = &entries[index]
        {
            // A hook-generated summary has no details this crate can trust, so only a dpi-generated one
            // contributes. `fromHook` is optional in the file, and an absent flag means dpi generated it.
            if !from_hook.unwrap_or(false) {
                if let Some(details) = details {
                    // The details are stored as written, so a malformed block contributes nothing
                    // rather than failing the compaction.
                    let parsed: CompactionDetails =
                        serde_json::from_value(details.clone().into()).unwrap_or_default();
                    for file in parsed.read_files {
                        file_ops.read.insert(file);
                    }
                    for file in parsed.modified_files {
                        file_ops.edited.insert(file);
                    }
                }
            }
        }
    }

    for message in messages {
        if let AgentMessage::Llm(llm) = message {
            extract_file_ops_from_message(llm, &mut file_ops);
        }
    }
    file_ops
}

/// `isProjectedTurnStart`.
fn is_projected_turn_start(entry: &ProjectedSessionEntry) -> bool {
    if is_compaction_entry(&entry.source_entry) {
        return false;
    }
    entry.messages.iter().any(is_turn_start_message)
}

/// `findProjectedTurnStartIndex`.
fn find_projected_turn_start_index(
    entries: &[ProjectedSessionEntry],
    entry_index: usize,
    start_index: usize,
) -> Option<usize> {
    (start_index..=entry_index)
        .rev()
        .find(|&index| is_projected_turn_start(&entries[index]))
}

/// `findProjectedCutPoint`.
///
/// This is `findCutPoint` over projected entries, plus the original's recovery rule: when the budget is
/// exceeded and the suffix after the cut is *entirely* context-invisible - a failed assistant attempt
/// that an omission edit removed - the cut advances one entry so that attempt is summarized rather than
/// kept as nothing. Arbitrary metadata must not move the cut, which is what the "intrinsically visible"
/// test excludes.
fn find_projected_cut_point(
    entries: &[ProjectedSessionEntry],
    start_index: usize,
    end_index: usize,
    keep_recent_tokens: f64,
) -> CutPointResult {
    let cut_points: Vec<usize> = (start_index..end_index)
        .filter(|&index| {
            let entry = &entries[index];
            !is_compaction_entry(&entry.source_entry)
                && entry.messages.iter().any(is_cut_point_message)
        })
        .collect();
    if cut_points.is_empty() {
        return CutPointResult {
            first_kept_entry_index: start_index,
            turn_start_index: None,
            is_split_turn: false,
        };
    }

    let mut accumulated = 0.0f64;
    let mut exceeded_budget = false;
    let mut cut_index = cut_points[0];
    for index in (start_index..end_index).rev() {
        let message_tokens: f64 = entries[index].messages.iter().map(estimate_tokens).sum();
        if message_tokens == 0.0 {
            continue;
        }
        accumulated += message_tokens;
        if accumulated >= keep_recent_tokens {
            exceeded_budget = true;
            cut_index = cut_points
                .iter()
                .copied()
                .find(|&candidate| candidate >= index)
                .unwrap_or_else(|| *cut_points.last().expect("cut points is not empty"));
            break;
        }
    }

    // The recovery-omission rule.
    let suffix = &entries[cut_index + 1..end_index];
    let is_intrinsically_visible = |entry: &ProjectedSessionEntry| {
        !is_context_edit_entry(&entry.source_entry)
            && !session_entry_to_context_messages(&entry.source_entry).is_empty()
    };
    let is_omitted = |entry: &ProjectedSessionEntry| {
        is_intrinsically_visible(entry) && entry.messages.is_empty()
    };
    let omitted_suffix_ids: std::collections::BTreeSet<&str> = suffix
        .iter()
        .filter(|entry| is_omitted(entry))
        .map(|entry| entry.source_entry.id())
        .collect();
    let has_external_replacement = suffix.iter().any(|entry| match &entry.source_entry {
        SessionEntry::ContextEdit {
            target_id,
            replacement,
            ..
        } => replacement.is_some() && !omitted_suffix_ids.contains(target_id.as_str()),
        _ => false,
    });
    let is_recovery_omission_suffix = exceeded_budget
        && !has_external_replacement
        && suffix.iter().any(|entry| {
            entry_message(&entry.source_entry)
                .is_some_and(|message| matches!(message, AgentMessage::Llm(Message::Assistant(_))))
                && is_omitted(entry)
        })
        && suffix.iter().all(|entry| {
            !is_compaction_entry(&entry.source_entry)
                && (!is_intrinsically_visible(entry) || is_omitted(entry))
        });
    if is_recovery_omission_suffix {
        cut_index += 1;
    }

    while cut_index > start_index {
        let previous = &entries[cut_index - 1];
        if is_compaction_entry(&previous.source_entry) || !previous.messages.is_empty() {
            break;
        }
        cut_index -= 1;
    }

    let starts_turn = is_projected_turn_start(&entries[cut_index]);
    let turn_start_index = if starts_turn {
        None
    } else {
        find_projected_turn_start_index(entries, cut_index, start_index)
    };
    CutPointResult {
        first_kept_entry_index: cut_index,
        turn_start_index,
        is_split_turn: !starts_turn && turn_start_index.is_some(),
    }
}

/// `prepareCompaction`: decide what to compact, or `None` when there is nothing to do.
///
/// Three early exits, and the first is the one a session hits on every turn once it has compacted:
/// a path whose last entry is already a compaction has nothing new to summarize.
#[must_use]
pub fn prepare_compaction(
    path_entries: &[SessionEntry],
    settings: CompactionSettings,
) -> Option<CompactionPreparation> {
    if path_entries.last().is_some_and(is_compaction_entry) {
        return None;
    }

    // The path is already the leaf's ancestry, so the projection is over what the caller passed.
    let projection = crate::session_manager::build_session_projection(path_entries, None, None);
    let projected_entries = &projection.entries;
    // The newest compaction with a projection is the boundary; older ones inside its retained range
    // contribute nothing, which the projection has already decided.
    let previous_compaction_index = projected_entries
        .iter()
        .position(|entry| is_compaction_entry(&entry.source_entry) && !entry.messages.is_empty());

    let mut previous_summary = None;
    let mut boundary_start = 0usize;
    if let Some(index) = previous_compaction_index {
        if let SessionEntry::Compaction { summary, .. } = &projected_entries[index].source_entry {
            previous_summary = Some(summary.clone());
        }
        boundary_start = index + 1;
    }
    let boundary_end = projected_entries.len();
    let tokens_before = estimate_projected_context_tokens(&projection, path_entries).tokens;
    let cut_point = find_projected_cut_point(
        projected_entries,
        boundary_start,
        boundary_end,
        settings.keep_recent_tokens as f64,
    );

    let first_kept_entry = projected_entries.get(cut_point.first_kept_entry_index)?;
    let first_kept_entry_id = first_kept_entry.source_entry.id().to_owned();
    let history_end = if cut_point.is_split_turn {
        cut_point.turn_start_index?
    } else {
        cut_point.first_kept_entry_index
    };

    let mut messages_to_summarize: Vec<AgentMessage> = projected_entries
        [boundary_start..history_end]
        .iter()
        .flat_map(messages_from_projected_entry)
        .collect();
    let turn_prefix_messages: Vec<AgentMessage> = if cut_point.is_split_turn {
        projected_entries[cut_point.turn_start_index?..cut_point.first_kept_entry_index]
            .iter()
            .flat_map(messages_from_projected_entry)
            .collect()
    } else {
        Vec::new()
    };

    if messages_to_summarize.is_empty() && turn_prefix_messages.is_empty() {
        return None;
    }

    let source_entries: Vec<SessionEntry> = projected_entries
        .iter()
        .map(|entry| entry.source_entry.clone())
        .collect();
    let mut file_ops = extract_file_operations(
        &messages_to_summarize,
        &source_entries,
        previous_compaction_index,
    );
    if cut_point.is_split_turn {
        for message in &turn_prefix_messages {
            if let AgentMessage::Llm(llm) = message {
                extract_file_ops_from_message(llm, &mut file_ops);
            }
        }
    }

    // `messagesToSummarize` is used below by `compact`; keeping the flat list here means the caller
    // never has to re-derive it.
    messages_to_summarize.shrink_to_fit();

    Some(CompactionPreparation {
        first_kept_entry_id,
        messages_to_summarize,
        turn_prefix_messages,
        is_split_turn: cut_point.is_split_turn,
        tokens_before,
        previous_summary,
        file_ops,
        settings,
    })
}

// -------------------------------------------------------------------------------------------------
// The summary prompt.
// -------------------------------------------------------------------------------------------------

/// `buildSummarizationContext`: the provider context for a standalone summary request.
///
/// The system prompt is the summarization one, not the session's: the model is asked to summarize, and
/// giving it the coding prompt would invite it to continue the conversation instead.
#[must_use]
pub fn build_summarization_context(
    prompt_text: &str,
    now_ms: f64,
) -> dpi_ai_core::TranscriptContext {
    // `normalizeContext` folds the system prompt and tool declarations into a leading system message,
    // which is why the input is a bare `Context` rather than a transcript.
    let context = dpi_ai_core::context::Context {
        system_prompt: Some(SUMMARIZATION_SYSTEM_PROMPT.to_owned()),
        messages: vec![Message::User(UserMessage {
            role: UserRole::User,
            content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent::new(
                prompt_text.to_owned(),
            ))]),
            timestamp: JsNumber::new(now_ms),
            extra: Default::default(),
        })],
        tools: None,
        extra: Default::default(),
    };
    dpi_ai_core::normalize_context(context)
}

/// The prompt text for a summarization request: the conversation, the previous summary if any, and the
/// instruction block.
#[must_use]
pub fn summarization_prompt_text(
    current_messages: &[AgentMessage],
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
) -> String {
    // The update prompt when a summary exists, the initial one otherwise.
    let mut base_prompt = match previous_summary {
        Some(_) => update_summarization_prompt(),
        None => SUMMARIZATION_PROMPT.to_owned(),
    };
    if let Some(instructions) = custom_instructions.filter(|text| !text.is_empty()) {
        base_prompt = format!("{base_prompt}\n\nAdditional focus: {instructions}");
    }

    // The conversation goes through `convertToLlm` first, so a bash execution or custom entry is
    // rendered the way the model would see it rather than summarized as an opaque object.
    let conversation_text = serialize_conversation(&convert_to_llm(current_messages));

    let mut prompt = format!("<conversation>\n{conversation_text}\n</conversation>\n\n");
    if let Some(summary) = previous_summary {
        prompt.push_str(&format!(
            "<previous-summary>\n{summary}\n</previous-summary>\n\n"
        ));
    }
    prompt.push_str(&base_prompt);
    prompt
}

/// The prompt text for a split turn's prefix.
#[must_use]
pub fn turn_prefix_prompt_text(
    messages: &[AgentMessage],
    custom_instructions: Option<&str>,
) -> String {
    let conversation_text = serialize_conversation(&convert_to_llm(messages));
    let mut prompt = format!(
        "# Conversation\n{conversation_text}\n\n# Instructions\n{TURN_PREFIX_SUMMARIZATION_PROMPT}"
    );
    if let Some(instructions) = custom_instructions.filter(|text| !text.is_empty()) {
        prompt.push_str(&format!("\n\nAdditional focus: {instructions}"));
    }
    prompt
}

/// `compact`'s summary assembly, given the two summaries: the merge and the file-operation footer.
///
/// Split out from the async half so the exact separator and footer are assertable without a model. The
/// footer is appended to the summary rather than stored beside it, because the model reading the
/// checkpoint is the only consumer and it can only see the text.
#[must_use]
pub fn assemble_summary(
    history_text: &str,
    turn_prefix_text: Option<&str>,
    history_usage: Option<&Usage>,
    turn_prefix_usage: Option<&Usage>,
    file_ops: &FileOperations,
) -> (String, Option<Usage>, CompactionDetails) {
    let mut summary = match turn_prefix_text {
        Some(prefix) => {
            format!("{history_text}\n\n---\n\n**Turn Context (split turn):**\n\n{prefix}")
        }
        None => history_text.to_owned(),
    };
    let usage = match (history_usage, turn_prefix_usage) {
        (Some(history), Some(prefix)) => Some(combine_usage(history, prefix)),
        (Some(only), None) | (None, Some(only)) => Some(only.clone()),
        (None, None) => None,
    };

    let lists = compute_file_lists(file_ops);
    summary.push_str(&format_file_operations(
        &lists.read_files,
        &lists.modified_files,
    ));
    (
        summary,
        usage,
        CompactionDetails {
            read_files: lists.read_files,
            modified_files: lists.modified_files,
        },
    )
}

// -------------------------------------------------------------------------------------------------
// The summary call.
// -------------------------------------------------------------------------------------------------

/// What `compact` reads from a preparation: the five members a summarization needs.
///
/// A [`CompactionPreparation`] carries three more, and none of them is read by the model calls:
/// `first_kept_entry_id` and `tokens_before` are written into the compaction entry by the caller that
/// holds the preparation, and `settings` already decided the cut in [`prepare_compaction`]. Naming
/// the five here is what lets a caller whose preparation comes from elsewhere - the session's own
/// entry view, which has no settings of its own - summarize without inventing the rest.
pub struct CompactionInput<'a> {
    /// The messages the history summary replaces.
    pub messages_to_summarize: &'a [AgentMessage],
    /// The messages of the split turn's prefix, when the cut is mid-turn.
    pub turn_prefix_messages: &'a [AgentMessage],
    /// Whether the cut falls inside a turn.
    pub is_split_turn: bool,
    /// The previous compaction's summary, for an iterative update.
    pub previous_summary: Option<&'a str>,
    /// File operations from the summarized messages and the previous boundary.
    pub file_ops: &'a FileOperations,
}

/// What one compaction's model calls produced: the merged summary and its file tracking.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactedSummary {
    /// The summary text, with the file-operation footer appended.
    pub summary: String,
    /// Usage from the call or calls, combined when both ran.
    pub usage: Option<Usage>,
    /// What the compaction entry records for file tracking.
    pub details: CompactionDetails,
}

/// `compact`: the history summary, a split turn's prefix, and their merge.
///
/// A split turn runs two requests: the history on this side of the cut, then the rest of the turn as
/// a prefix, and the two texts are joined so the model that reads the checkpoint sees both. A history
/// that is empty while a previous summary exists becomes the original's `"No prior history."`
/// placeholder rather than an empty string.
///
/// # Errors
///
/// The text of the refusal from either request: an error stop, a length stop, or a response that
/// tried to call a tool. A cancellation arrives as a message whose stop reason is `aborted`, which
/// [`get_summarization_failure`] does not turn into a failure; the caller checks its own token.
pub async fn compact(
    input: &CompactionInput<'_>,
    custom_instructions: Option<&str>,
    request: &SummarizationRequest<'_>,
    stream: &dyn StreamFn,
    sleeper: &dyn Sleeper,
    clock: &dyn Clock,
) -> Result<CompactedSummary, String> {
    let (summary, usage, details) = if input.is_split_turn && !input.turn_prefix_messages.is_empty()
    {
        let mut history_text = input
            .previous_summary
            .map_or_else(|| "No prior history.".to_owned(), str::to_owned);
        let mut history_usage = None;
        if !input.messages_to_summarize.is_empty() {
            let history = summarize::generate_summary(
                input.messages_to_summarize,
                input.previous_summary,
                custom_instructions,
                request,
                stream,
                sleeper,
                clock.now_epoch_ms().get(),
            )
            .await?;
            history_text = history.text;
            history_usage = history.usage;
        }
        let prefix = summarize::generate_turn_prefix_summary(
            input.turn_prefix_messages,
            custom_instructions,
            request,
            stream,
            sleeper,
            clock.now_epoch_ms().get(),
        )
        .await?;
        assemble_summary(
            &history_text,
            Some(&prefix.text),
            history_usage.as_ref(),
            prefix.usage.as_ref(),
            input.file_ops,
        )
    } else {
        let history = summarize::generate_summary(
            input.messages_to_summarize,
            input.previous_summary,
            custom_instructions,
            request,
            stream,
            sleeper,
            clock.now_epoch_ms().get(),
        )
        .await?;
        assemble_summary(
            &history.text,
            None,
            history.usage.as_ref(),
            None,
            input.file_ops,
        )
    };
    Ok(CompactedSummary {
        summary,
        usage,
        details,
    })
}
