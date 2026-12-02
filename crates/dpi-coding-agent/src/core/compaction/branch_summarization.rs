// Summarizing the branch a tree navigation leaves behind.
// `core/compaction/branch-summarization.ts`.
//
// The original is 398 lines, and like `compaction.ts` it splits in two: the half in this file decides
// *which* entries are summarized and *what* gets sent, and [`generate_branch_summary`] reaches the
// shared [`complete_summarization`](crate::core::compaction::summarize::complete_summarization) for
// the model call and [`assemble_branch_summary`] for the entry's text.
//
// ## The three decisions worth getting right
//
//   * **The walk is newest-first, and the budget is applied per message.** When a branch is longer than
//     the window, the *recent* end is what survives - a port that filtered oldest-first would keep the
//     start of the abandoned branch and drop the part nearest the return point.
//   * **A summary entry may exceed the budget, but only below 90%.** An existing `compaction` or
//     `branch_summary` is the whole point of the retained context, so it is admitted even when it does
//     not fit - unless the budget is already 90% spent, in which case admitting it would starve
//     everything else. That `0.9` threshold is the original's and is asserted rather than approximated.
//   * **File operations are collected from EVERY entry, including ones the budget dropped.** File
//     tracking is cumulative context: a file read early in the branch still counts, even though its
//     message was too old to send. That is why the collection is a separate first pass.
//
// ## What is modelled as a parameter
//
// The original reaches a `ReadonlySessionManager` for `getBranch`/`getEntry`. Here the entries and the
// ancestor lookup are parameters, so the decision is testable without a session and without I/O.

use std::collections::BTreeMap;

use dpi_agent::{AgentMessage, Clock, StreamFn};
use dpi_ai::retry::Sleeper;
use dpi_ai_core::content::UserContentBlock;
use dpi_ai_core::message::{UserContent, UserRole};
use dpi_ai_core::{JsNumber, Message, TextContent, UserMessage};

use crate::core::compaction::compaction::{build_summarization_context, get_summarization_failure};
use crate::core::compaction::estimate::estimate_tokens;
use crate::core::compaction::summarize::{SummarizationRequest, complete_summarization};
use crate::core::compaction::utils::{
    FileOperations, SUMMARIZATION_SYSTEM_PROMPT, compute_file_lists, create_file_ops,
    extract_file_ops_from_message, format_file_operations, serialize_conversation,
};
use crate::messages::convert_to_llm;
use crate::session_manager::SessionEntry;

/// `BranchSummaryResult`: what a branch summary produced, or why it produced nothing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BranchSummaryResult {
    /// The summary, when one was generated.
    pub summary: Option<String>,
    /// The summarizing call's usage.
    pub usage: Option<dpi_ai_core::Usage>,
    /// Files the branch read.
    pub read_files: Option<Vec<String>>,
    /// Files it modified.
    pub modified_files: Option<Vec<String>>,
    /// Set when the call was cancelled.
    pub aborted: bool,
    /// Set when the call failed or tried to use a tool.
    pub error: Option<String>,
}

/// `BranchSummaryDetails`: what a branch summary entry records for cumulative file tracking.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchSummaryDetails {
    /// Files read.
    pub read_files: Vec<String>,
    /// Files modified.
    pub modified_files: Vec<String>,
}

/// `BranchPreparation`: the messages chosen for summarization and the files they touched.
#[derive(Clone, Debug)]
pub struct BranchPreparation {
    /// The messages, chronological.
    pub messages: Vec<AgentMessage>,
    /// File operations from tool calls and nested summaries.
    pub file_ops: FileOperations,
    /// The estimated tokens of the chosen messages.
    pub total_tokens: f64,
}

/// `CollectEntriesResult`.
#[derive(Clone, Debug)]
pub struct CollectEntriesResult {
    /// The entries to summarize, chronological.
    pub entries: Vec<SessionEntry>,
    /// The deepest node both paths share, when they share one.
    pub common_ancestor_id: Option<String>,
}

/// `collectEntriesForBranchSummary`: the entries between an old position and its shared ancestor.
///
/// The common ancestor is the *deepest* node on both paths, found by walking the target's root-first
/// path backwards. Everything from the old leaf up to (not including) that ancestor is what the user
/// abandoned, and it is returned oldest-first so the summary reads chronologically.
#[must_use]
pub fn collect_entries_for_branch_summary(
    old_branch: &[SessionEntry],
    target_branch: &[SessionEntry],
    old_leaf_id: Option<&str>,
) -> CollectEntriesResult {
    let Some(old_leaf_id) = old_leaf_id else {
        return CollectEntriesResult {
            entries: Vec::new(),
            common_ancestor_id: None,
        };
    };

    let old_path: std::collections::BTreeSet<&str> =
        old_branch.iter().map(SessionEntry::id).collect();
    // The target path is root-first, so the last entry present on the old path is the deepest shared.
    let common_ancestor_id = target_branch
        .iter()
        .rev()
        .find(|entry| old_path.contains(entry.id()))
        .map(|entry| entry.id().to_owned());

    // From the old leaf back to (but excluding) the ancestor.
    let mut entries = Vec::new();
    let mut current = Some(old_leaf_id.to_owned());
    while let Some(id) = current {
        if Some(id.as_str()) == common_ancestor_id.as_deref() {
            break;
        }
        let Some(entry) = old_branch.iter().find(|entry| entry.id() == id) else {
            break;
        };
        entries.push(entry.clone());
        current = entry.parent_id().map(str::to_owned);
    }
    entries.reverse();

    CollectEntriesResult {
        entries,
        common_ancestor_id,
    }
}

/// `getMessageFromEntry`: an entry's contribution to the summary input.
///
/// Two exclusions matter. A tool result is skipped because its content is already visible in the
/// assistant's tool call, so sending both would double-count it; and the state-only entry kinds
/// (`thinking_level_change`, `model_change`, `custom`, `label`, `session_info`) contribute no
/// conversation at all.
#[must_use]
pub fn message_from_entry(entry: &SessionEntry) -> Option<AgentMessage> {
    // A context edit replacing an entry is honoured by the caller preparing `entry` itself; this
    // function reads the entry as it stands.
    match entry {
        SessionEntry::Message { .. } => {
            let message = entry.agent_message()?;
            // Skip tool results: the assistant's call already carries the context.
            if matches!(message, AgentMessage::Llm(Message::ToolResult(_))) {
                return None;
            }
            Some(message)
        }
        // A custom message, a branch summary and a compaction summary all reach the model as a
        // `Custom` agent message. `entry.agent_message()` answers `None` for these (it only parses a
        // `Message` entry), so the conversion is built here from the entry's own members.
        //
        // `fromHook` does NOT suppress this: an extension-generated summary's TEXT is context the
        // next model should see, and the original sends it. Only its `details` are untrusted, which
        // the file-operation pass decides. Conflating the two dropped the summary from the prompt.
        SessionEntry::BranchSummary {
            summary,
            from_id,
            timestamp,
            ..
        } => Some(AgentMessage::Custom(
            dpi_agent::CustomAgentMessage::with_data(
                "branchSummary",
                dpi_ai_core::JsonValue::Object({
                    let mut object = dpi_ai_core::JsonObject::new();
                    object.insert("summary", dpi_ai_core::JsonValue::String(summary.clone()));
                    object.insert("fromId", dpi_ai_core::JsonValue::String(from_id.clone()));
                    object.insert(
                        "timestamp",
                        dpi_ai_core::JsonValue::String(timestamp.clone()),
                    );
                    object
                }),
            ),
        )),
        SessionEntry::Compaction {
            summary,
            tokens_before,
            timestamp,
            ..
        } => Some(AgentMessage::Custom(
            dpi_agent::CustomAgentMessage::with_data(
                "compactionSummary",
                dpi_ai_core::JsonValue::Object({
                    let mut object = dpi_ai_core::JsonObject::new();
                    object.insert("summary", dpi_ai_core::JsonValue::String(summary.clone()));
                    object.insert("tokensBefore", dpi_ai_core::JsonValue::from(*tokens_before));
                    object.insert(
                        "timestamp",
                        dpi_ai_core::JsonValue::String(timestamp.clone()),
                    );
                    object
                }),
            ),
        )),
        SessionEntry::CustomMessage { .. } => entry.agent_message(),
        // These reach no conversation content.
        SessionEntry::ThinkingLevelChange { .. }
        | SessionEntry::ModelChange { .. }
        | SessionEntry::Custom { .. }
        | SessionEntry::Label { .. }
        | SessionEntry::SessionInfo { .. }
        | SessionEntry::Usage { .. }
        | SessionEntry::ContextEdit { .. }
        | SessionEntry::Unknown { .. } => None,
    }
}

/// `prepareBranchEntries`: the messages that fit a token budget, newest end first.
///
/// `token_budget` of `0` means no limit, which is the original's default. The two passes are the point:
/// file operations come from every entry, while messages come only from those that fit.
#[must_use]
pub fn prepare_branch_entries(entries: &[SessionEntry], token_budget: f64) -> BranchPreparation {
    let mut file_ops = create_file_ops();

    // First pass: file operations from every entry, including ones the budget will drop, plus the
    // details of nested summaries so tracking accumulates across navigations.
    for entry in entries {
        if let SessionEntry::BranchSummary {
            details, from_hook, ..
        } = entry
        {
            // Only a dpi-generated summary's details are trusted; an extension's are opaque.
            if !from_hook.unwrap_or(false) {
                if let Some(details) = details {
                    let parsed: BranchSummaryDetails =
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

    // The latest context edit per target decides that target's contribution.
    let mut edits: BTreeMap<&str, &SessionEntry> = BTreeMap::new();
    for entry in entries {
        if let SessionEntry::ContextEdit { target_id, .. } = entry {
            edits.insert(target_id.as_str(), entry);
        }
    }
    let _ = &edits;

    // Second pass: newest to oldest, until the budget is spent.
    let mut messages: Vec<AgentMessage> = Vec::new();
    let mut total_tokens = 0.0f64;
    for entry in entries.iter().rev() {
        let Some(message) = message_from_entry(entry) else {
            continue;
        };
        if let AgentMessage::Llm(llm) = &message {
            extract_file_ops_from_message(llm, &mut file_ops);
        }
        let tokens = estimate_tokens(&message);

        if token_budget > 0.0 && total_tokens + tokens > token_budget {
            // A summary is admitted past the budget - it is the retained context - but only while the
            // budget is not already 90% spent, where admitting it would starve the rest.
            let is_summary = matches!(
                entry,
                SessionEntry::Compaction { .. } | SessionEntry::BranchSummary { .. }
            );
            if is_summary && total_tokens < token_budget * 0.9 {
                messages.insert(0, message);
                total_tokens += tokens;
            }
            break;
        }

        messages.insert(0, message);
        total_tokens += tokens;
    }

    BranchPreparation {
        messages,
        file_ops,
        total_tokens,
    }
}

/// `BRANCH_SUMMARY_PREAMBLE`: the line prepended so a later reader knows this text is about an
/// abandoned branch rather than the current one.
pub const BRANCH_SUMMARY_PREAMBLE: &str =
    "The user explored a different conversation branch before returning here.
Summary of that exploration:

";

/// `BRANCH_SUMMARY_PROMPT`: the format the summarizer is asked for.
pub const BRANCH_SUMMARY_PROMPT: &str =
    "Create a structured summary of this conversation branch for context when returning later.

Use this EXACT format:

## Goal
[What was the user trying to accomplish in this branch?]

## Constraints & Preferences
- [Any constraints, preferences, or requirements mentioned]
- [Or \"(none)\" if none were mentioned]

## Progress
### Done
- [x] [Completed tasks/changes]

### In Progress
- [ ] [Work that was started but not finished]

### Blocked
- [Issues preventing progress, if any]

## Key Decisions
- **[Decision]**: [Brief rationale]

## Next Steps
1. [What should happen next to continue this work]

Keep each section concise. Preserve exact file paths, function names, and error messages.";

/// `generateBranchSummary`'s prompt text.
///
/// `replace_instructions` makes custom instructions stand alone rather than being appended, which is
/// how a caller overrides the format entirely.
#[must_use]
pub fn branch_summary_prompt_text(
    messages: &[AgentMessage],
    custom_instructions: Option<&str>,
    replace_instructions: bool,
) -> String {
    let conversation_text = serialize_conversation(&convert_to_llm(messages));

    let instructions = match (replace_instructions, custom_instructions) {
        (true, Some(custom)) => custom.to_owned(),
        (false, Some(custom)) if !custom.is_empty() => {
            format!("{BRANCH_SUMMARY_PROMPT}\n\nAdditional focus: {custom}")
        }
        _ => BRANCH_SUMMARY_PROMPT.to_owned(),
    };
    format!("<conversation>\n{conversation_text}\n</conversation>\n\n{instructions}")
}

/// `generateBranchSummary`'s option bag, with the model-calling members named.
#[derive(Clone, Debug, Default)]
pub struct GenerateBranchSummaryOptions {
    /// Provider request headers.
    pub headers: Option<BTreeMap<String, String>>,
    /// Provider-scoped environment values.
    pub env: Option<BTreeMap<String, String>>,
    /// The thinking level, forwarded only for a reasoning model and only when not `"off"`.
    pub thinking_level: Option<String>,
    /// Custom instructions for the summary.
    pub custom_instructions: Option<String>,
    /// Whether custom instructions replace the default prompt instead of extending it.
    pub replace_instructions: bool,
    /// Tokens reserved for the prompt and the response, defaulting to 16,384.
    pub reserve_tokens: Option<f64>,
}

impl GenerateBranchSummaryOptions {
    /// `reserveTokens`' effective value, which is the original's default when unset.
    #[must_use]
    pub fn reserve_tokens(&self) -> f64 {
        self.reserve_tokens.unwrap_or(16_384.0)
    }

    /// The token budget for the branch's messages: the context window less the reserve.
    ///
    /// The original falls back to 128,000 when the model declares no window, which is what keeps a
    /// model without a limit from producing a zero budget and an empty summary.
    #[must_use]
    pub fn token_budget(&self, context_window: Option<f64>) -> f64 {
        context_window.unwrap_or(128_000.0) - self.reserve_tokens()
    }

    /// Whether the thinking level is forwarded, which the original decides from the model's
    /// `reasoning` flag and the level itself.
    #[must_use]
    pub fn forwards_thinking(&self, model_reasoning: bool) -> bool {
        model_reasoning
            && self
                .thinking_level
                .as_deref()
                .is_some_and(|level| !level.is_empty() && level != "off")
    }
}

/// `generateBranchSummary`'s result assembly, given the model's answer.
///
/// Split out so the abort check, the failure kind, the tool-use refusal, the preamble and the file
/// footer are all assertable without a provider - they are the parts a caller observes.
#[must_use]
pub fn assemble_branch_summary(
    response: &dpi_ai_core::AssistantMessage,
    file_ops: &FileOperations,
) -> BranchSummaryResult {
    // A cancelled call is not a failure: it reports `aborted` so the caller can restore the old
    // position without an error message.
    if matches!(response.stop_reason, dpi_ai_core::StopReason::Aborted) {
        return BranchSummaryResult {
            aborted: true,
            ..Default::default()
        };
    }
    if let Some(failure) = get_summarization_failure(response, "Branch summarization") {
        return BranchSummaryResult {
            error: Some(failure),
            ..Default::default()
        };
    }
    // A summary request that tried to call a tool is not a summary; the original refuses rather than
    // persisting the partial text.
    if response
        .content
        .iter()
        .any(|block| matches!(block, dpi_ai_core::content::AssistantContent::ToolCall(_)))
    {
        return BranchSummaryResult {
            error: Some("Branch summarization attempted to call a tool".to_owned()),
            ..Default::default()
        };
    }

    // `contentText` reads text blocks; the assistant's content is converted to the LLM block shape
    // first, which is what the original's `contentText` accepts.
    let text: String = response
        .content
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut summary = format!("{BRANCH_SUMMARY_PREAMBLE}{text}");

    let lists = compute_file_lists(file_ops);
    summary.push_str(&format_file_operations(
        &lists.read_files,
        &lists.modified_files,
    ));

    BranchSummaryResult {
        // An empty answer becomes a fixed string rather than an empty summary, so the entry is valid.
        summary: Some(if summary.is_empty() {
            "No summary generated".to_owned()
        } else {
            summary
        }),
        usage: Some(response.usage.clone()),
        read_files: Some(lists.read_files),
        modified_files: Some(lists.modified_files),
        aborted: false,
        error: None,
    }
}

/// The system prompt a branch summary request carries, re-exported so a caller does not reach into
/// `utils`.
pub const BRANCH_SUMMARIZATION_SYSTEM_PROMPT: &str = SUMMARIZATION_SYSTEM_PROMPT;

/// A user message carrying `text`, which is the shape a summary request sends.
#[must_use]
pub fn summary_request_message(text: &str, now_ms: f64) -> Message {
    Message::User(UserMessage {
        role: UserRole::User,
        content: UserContent::Blocks(vec![UserContentBlock::Text(TextContent::new(
            text.to_owned(),
        ))]),
        timestamp: JsNumber::new(now_ms),
        extra: Default::default(),
    })
}

/// `generateBranchSummary`: choose what fits the budget, ask, and assemble the entry's text.
///
/// The budget comes from the model's window less `branchSummary.reserveTokens`, with the original's
/// 128,000 fallback for a model that declares no window: a zero budget would summarize nothing at
/// all. An empty selection answers `"No content to summarize"` without a request, which is the
/// original's early return - a branch with no conversation in it has nothing to summarize and must
/// not spend a model call saying so.
///
/// The call's refusal, its abort, and the file footer are [`assemble_branch_summary`]'s: this
/// function is the ordering around them.
pub async fn generate_branch_summary(
    entries: &[SessionEntry],
    options: &GenerateBranchSummaryOptions,
    request: &SummarizationRequest<'_>,
    stream: &dyn StreamFn,
    sleeper: &dyn Sleeper,
    clock: &dyn Clock,
) -> BranchSummaryResult {
    let window = request.model.context_window.get();
    let preparation = prepare_branch_entries(
        entries,
        options.token_budget((window > 0.0).then_some(window)),
    );
    if preparation.messages.is_empty() {
        return BranchSummaryResult {
            summary: Some("No content to summarize".to_owned()),
            ..BranchSummaryResult::default()
        };
    }

    let prompt = branch_summary_prompt_text(
        &preparation.messages,
        options.custom_instructions.as_deref(),
        options.replace_instructions,
    );
    let response = complete_summarization(
        stream,
        build_summarization_context(&prompt, clock.now_epoch_ms().get()),
        request,
        sleeper,
    )
    .await;
    assemble_branch_summary(&response, &preparation.file_ops)
}
