// Compaction: when to compact, which of the three cases applies, and what to do with a failure.
//
// The summarization call itself is not here. `core/compaction/compaction.ts` calls `completeSimple`,
// which is the `dpi-ai` dispatch slice this crate excludes, so the call arrives as a
// [`Compactor`](crate::core::agent_session::seams::Compactor). What *is* here is the whole decision,
// and it is the part that goes wrong:
//
//   1. **Overflow with retry**, when the provider rejected the request (`stopReason: "error"` naming
//      overflow) or the response was cut off with room left in the output budget. The failed attempt
//      is omitted from context - with its tool results, or the next request has an unpaired result -
//      then compaction runs and the turn is retried once.
//   2. **Overflow without retry**, when a *successful* response's usage exceeded the window. Compact,
//      but do not retry: `agent.continue()` cannot continue from a completed response.
//   3. **Threshold**, when valid or estimated usage crossed `contextWindow - reserveTokens`. Compact,
//      do not retry.
//
// ## Three guards that exist because they were bugs
//
//   * **A stale message does not re-trigger compaction.** A message whose timestamp predates the latest
//     compaction boundary is left alone; otherwise the first prompt after a compaction would compact
//     again using the pre-compaction usage figure.
//   * **A message from another model does not trigger overflow handling.** Switching from a large-window
//     model to a small one must not act on the old model's overflow error. Under a virtual selection the
//     *physical* model that produced the message supplies the window.
//   * **A context-edited attempt does not need re-omission.** Whether the failed attempt is still in the
//     projection decides whether an explicit-overflow error is recoverable; a boundary handler that
//     already edited it out does not get a second edit.
//
// ## Why the case is an enum
//
// The original's `_checkCompaction` returns a `bool` and takes `skipAbortedCheck` and a `willRetry`
// local, so which case ran is only visible in the events it emitted. [`CompactionCase`] states it, and
// [`plan`] answers one from the evidence; the run's caller then has one decision to act on.

use dpi_ai_core::{AssistantMessage, Model, StopReason, Usage};

use crate::core::agent_session::seams::{CompactionSettings, SessionEntry, SessionStore};

/// Which of the original's three cases applies, or none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactionCase {
    /// Nothing to do.
    None,
    /// A context overflow the loop can recover from by compacting and retrying once.
    OverflowWithRetry {
        /// Whether the overflow was reported by the provider rather than inferred from usage.
        ///
        /// The distinction picks the failure message when recovery is already spent: a context
        /// overflow and a truncated response are different problems for the user.
        explicit: bool,
    },
    /// A successful response exceeded the window: compact, do not retry.
    OverflowNoRetry,
    /// Usage crossed the threshold: compact, do not retry.
    Threshold,
}

impl CompactionCase {
    /// Whether this case compacts at all.
    #[must_use]
    pub fn compacts(self) -> bool {
        !matches!(self, CompactionCase::None)
    }

    /// Whether the loop should continue the turn afterwards.
    #[must_use]
    pub fn retries(self) -> bool {
        matches!(self, CompactionCase::OverflowWithRetry { .. })
    }
}

/// The evidence a compaction decision is taken from.
///
/// Assembled by the session from what it already reads - the branch, the projection, the message's
/// usage - so the decision itself is a pure function and a test can call it with a fixture.
pub struct CompactionEvidence<'a> {
    /// The message whose usage or failure is being judged.
    pub message: &'a AssistantMessage,
    /// The model those limits apply to, or `None` when the message came from another model.
    pub message_model: Option<&'a Model>,
    /// The model selected now, which supplies the window when the message names no model.
    pub selected_model: Option<&'a Model>,
    /// The projection the next request would carry.
    pub projection: &'a [SessionEntry],
    /// The branch, for locating the message and the latest boundary.
    pub branch: &'a [SessionEntry],
    /// The id of the persisted entry holding `message`, when it has one.
    pub message_entry_id: Option<&'a str>,
    /// Whether the previous case already spent this run's single recovery.
    pub recovery_attempted: bool,
    /// The compaction policy.
    pub settings: CompactionSettings,
    /// Whether an aborted message counts, which is the original's `skipAbortedCheck`.
    pub skip_aborted_check: bool,
}

impl CompactionEvidence<'_> {
    /// The window the message's usage is judged against.
    fn context_window(&self) -> f64 {
        self.message_model
            .or(self.selected_model)
            .map_or(0.0, |model| model.context_window.get())
    }

    /// The output budget the message's length stop is judged against.
    fn desired_max_output(&self) -> f64 {
        self.message_model
            .map_or(0.0, |model| model.max_tokens.get())
    }
}

/// Decides which case applies, `_checkCompaction`'s body.
///
/// Order matters and follows the original: the policy gate, the aborted gate, the stale-boundary gate,
/// then the overflow cases, then the threshold. Each earlier gate is a reason not to look further, so
/// the cost of the later ones is only paid on a message that could act.
#[must_use]
pub fn plan(evidence: &CompactionEvidence<'_>) -> CompactionCase {
    if !evidence.settings.enabled {
        return CompactionCase::None;
    }
    if evidence.skip_aborted_check && evidence.message.stop_reason == StopReason::Aborted {
        return CompactionCase::None;
    }

    let message_model = evidence.message_model;
    let same_model = message_model.is_some();
    let context_window = evidence.context_window();

    // A stale pre-compaction usage figure or error must not retrigger compaction. The boundary only
    // *excludes* a message from consideration - it must not short-circuit to the threshold case, or a
    // session with no compaction yet would never see the overflow cases at all (the original guards
    // with `if (assistantIsFromBeforeCompaction) return false` and then evaluates overflow
    // unconditionally).
    let boundary_ms = match latest_compaction(evidence.branch) {
        Some(SessionEntry::Compaction { timestamp_ms, .. }) => Some(*timestamp_ms),
        _ => None,
    };
    if boundary_ms.is_some_and(|boundary| evidence.message.timestamp.get() <= boundary) {
        return CompactionCase::None;
    }

    // Automatic cases 1 and 2.
    let assistant_projected = match evidence.message_entry_id {
        None => true,
        Some(id) => evidence.projection.iter().any(|entry| entry.id() == id),
    };
    let after = entries_after(evidence.branch, evidence.message_entry_id);
    let has_post_context_edit = after
        .iter()
        .any(|entry| matches!(entry, SessionEntry::ContextEdit { .. }));
    let latest_edit_of_message = after.iter().rev().find(|entry| {
        matches!(entry, SessionEntry::ContextEdit { target_id, .. } if Some(target_id.as_str()) == evidence.message_entry_id)
    });
    let retained_for_explicit_recovery = match evidence.message_entry_id {
        None => true,
        Some(_) => {
            !after
                .iter()
                .any(|entry| matches!(entry, SessionEntry::Compaction { .. }))
                && latest_edit_of_message
                    .map(|entry| match entry {
                        SessionEntry::ContextEdit { replacement, .. } => replacement.is_some(),
                        _ => false,
                    })
                    .unwrap_or(true)
        }
    };
    let usage_matches_projection = assistant_projected && !has_post_context_edit;

    let explicit_overflow = evidence.message.stop_reason == StopReason::Error
        && dpi_ai::agent_loop_helpers::is_context_overflow(evidence.message, None);
    let context_overflow = same_model
        && ((explicit_overflow && retained_for_explicit_recovery)
            || (usage_matches_projection
                && dpi_ai::agent_loop_helpers::is_context_overflow(
                    evidence.message,
                    Some(context_window as u64),
                )));
    let recoverable_length = same_model
        && assistant_projected
        && is_recoverable_length(evidence.message, evidence.desired_max_output());

    if context_overflow || recoverable_length {
        if evidence.message.stop_reason == StopReason::Stop {
            return CompactionCase::OverflowNoRetry;
        }
        return CompactionCase::OverflowWithRetry {
            explicit: context_overflow,
        };
    }

    threshold_or_none(evidence, context_window, boundary_ms)
}

/// The threshold case, which is the fallback once overflow handling declined.
fn threshold_or_none(
    evidence: &CompactionEvidence<'_>,
    context_window: f64,
    boundary_ms: Option<f64>,
) -> CompactionCase {
    let direct = if evidence.message.stop_reason == StopReason::Pending {
        0.0
    } else {
        calculate_context_tokens(&evidence.message.usage)
    };
    let context_tokens = if evidence.message.stop_reason == StopReason::Error || direct == 0.0 {
        // Without provider usage the estimate is the pure message-size figure, and only a
        // usage-backed estimate needs the stale check below.
        let estimate = estimate_projected(evidence.projection, evidence.branch);
        match (boundary_ms, estimate.last_usage_entry_ms) {
            (Some(boundary), Some(usage_ms)) if usage_ms <= boundary => {
                return CompactionCase::None;
            }
            _ => estimate.tokens,
        }
    } else {
        direct
    };
    if should_compact(context_tokens, context_window, evidence.settings) {
        CompactionCase::Threshold
    } else {
        CompactionCase::None
    }
}

/// Whether a length stop is recoverable: the model stopped short of the output it wanted.
///
/// `isRecoverableLength` in `utils/overflow.ts`. A `length` stop with the full output budget spent means
/// the model chose its limit; stopping early means the server truncated it, which compaction can help.
#[must_use]
pub fn is_recoverable_length(message: &AssistantMessage, desired_max_output: f64) -> bool {
    message.stop_reason == StopReason::Length
        && desired_max_output > 0.0
        && message.usage.output.get() < desired_max_output
}

/// `calculateContextTokens`: the provider's total when it reported one, else the four parts summed.
#[must_use]
pub fn calculate_context_tokens(usage: &Usage) -> f64 {
    dpi_ai::estimate::calculate_context_tokens(usage)
}

/// `CHARS_PER_TOKEN` for `compaction.ts`'s own estimate, which is `4` and not `dpi-ai`'s `3.5`.
///
/// Two different constants for two different questions, and the difference is measured: with 400
/// characters of user text the compaction estimate is 100 tokens and `dpi-ai`'s request estimate is 115.
/// Agent-session's context accounting is the compaction figure, so it is computed here rather than
/// reusing `dpi_ai::estimate`.
const COMPACTION_CHARS_PER_TOKEN: f64 = 4.0;

/// `ESTIMATED_IMAGE_CHARS`: an image is charged a flat size, whatever its data.
const COMPACTION_IMAGE_CHARS: usize = 4800;

/// `estimateTokens`: one transcript entry's cost, by role.
///
/// The original's switch over `role` is exhaustive; this one has a `None` arm for a custom role the
/// session does not model (a `bashExecution`, both summary kinds, and anything an extension injected),
/// which the original charges from `summary` or `command`+`output` and here charges from the payload the
/// message carries. A role with no text costs nothing.
#[must_use]
pub fn estimate_tokens(message: &dpi_agent::AgentMessage) -> f64 {
    let chars = match message.as_message() {
        Some(dpi_ai_core::Message::System(system)) => {
            let mut chars = content_chars(&dpi_ai_core::message::UserContent::Blocks(
                system_blocks(system),
            ));
            if let Some(sections) = &system.sections {
                for text in sections.iter().flat_map(|(_, value)| value) {
                    chars += text.encode_utf16().count();
                }
            }
            if let Some(tools) = &system.tools_added {
                // `JSON.stringify(system.toolsAdded).length`: the *whole* declaration list, not just
                // the names. Charging the names alone undercounted every stored system message by
                // each tool's description and schema - at 110 columns the TUI footer read 0.4%
                // where the original read 1.0% on the same session.
                chars += serde_json::to_string(tools)
                    .map(|json| json.encode_utf16().count())
                    .unwrap_or(0);
            }
            chars
        }
        Some(dpi_ai_core::Message::User(user)) => content_chars(&user.content),
        Some(dpi_ai_core::Message::Assistant(assistant)) => {
            let mut chars = 0usize;
            for block in &assistant.content {
                chars += match block {
                    dpi_ai_core::content::AssistantContent::Text(text) => {
                        text.text.encode_utf16().count()
                    }
                    dpi_ai_core::content::AssistantContent::Thinking(thinking) => {
                        thinking.thinking.encode_utf16().count()
                    }
                    dpi_ai_core::content::AssistantContent::ToolCall(call) => {
                        call.name.encode_utf16().count()
                            + json_length(&dpi_ai_core::JsonValue::Object(call.arguments.clone()))
                    }
                };
            }
            chars
        }
        Some(dpi_ai_core::Message::ToolResult(result)) => result
            .content
            .iter()
            .map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => {
                    text.text.encode_utf16().count()
                }
                dpi_ai_core::content::UserContentBlock::Image(_) => COMPACTION_IMAGE_CHARS,
            })
            .sum(),
        None => custom_entry_chars(message),
    };
    (chars as f64 / COMPACTION_CHARS_PER_TOKEN).ceil()
}

/// The chars of a system message's content, as blocks.
fn system_blocks(
    system: &dpi_ai_core::SystemMessage,
) -> Vec<dpi_ai_core::content::UserContentBlock> {
    match &system.content {
        dpi_ai_core::message::SystemContent::Text(text) => {
            vec![dpi_ai_core::TextContent::new(text.clone()).into()]
        }
        dpi_ai_core::message::SystemContent::Blocks(blocks) => {
            blocks.iter().cloned().map(Into::into).collect()
        }
    }
}

/// The chars of `string | (TextContent | ImageContent)[]`.
fn content_chars(content: &dpi_ai_core::message::UserContent) -> usize {
    match content {
        dpi_ai_core::message::UserContent::Text(text) => text.encode_utf16().count(),
        dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
            .iter()
            .map(|block| match block {
                dpi_ai_core::content::UserContentBlock::Text(text) => {
                    text.text.encode_utf16().count()
                }
                dpi_ai_core::content::UserContentBlock::Image(_) => COMPACTION_IMAGE_CHARS,
            })
            .sum(),
    }
}

/// The chars of a custom entry: its `command` plus its `output`, or its `summary`, or its text blocks.
///
/// The original charges a `bashExecution` as `command.length + output.length` (and nothing at all when
/// `!!` excluded it), both summary kinds as `summary.length`, and an injected message by its content.
fn custom_entry_chars(message: &dpi_agent::AgentMessage) -> usize {
    let Some(custom) = message.as_custom() else {
        return 0;
    };
    let data = &custom.data;
    match custom.role.as_str() {
        "bashExecution" => {
            if data.get("excludeFromContext").and_then(|v| v.as_bool()) == Some(true) {
                return 0;
            }
            data.get("command")
                .and_then(|value| value.as_str())
                .map_or(0, |text| text.encode_utf16().count())
                + data
                    .get("output")
                    .and_then(|value| value.as_str())
                    .map_or(0, |text| text.encode_utf16().count())
        }
        "branchSummary" | "compactionSummary" => data
            .get("summary")
            .and_then(|value| value.as_str())
            .map_or(0, |text| text.encode_utf16().count()),
        _ => match data.get("content") {
            Some(dpi_ai_core::JsonValue::String(text)) => text.encode_utf16().count(),
            Some(dpi_ai_core::JsonValue::Array(blocks)) => blocks
                .iter()
                .map(
                    |block| match block.get("type").and_then(|value| value.as_str()) {
                        Some("text") => block
                            .get("text")
                            .and_then(|value| value.as_str())
                            .map_or(0, |text| text.encode_utf16().count()),
                        Some("image") => COMPACTION_IMAGE_CHARS,
                        _ => 0,
                    },
                )
                .sum(),
            _ => 0,
        },
    }
}

/// `JSON.stringify(value).length`, which is what a tool call's arguments are charged.
fn json_length(value: &dpi_ai_core::JsonValue) -> usize {
    value.to_json_text().encode_utf16().count()
}

/// `estimateContextTokens`: the last applicable usage plus whatever follows it, or a full estimate.
///
/// Only an assistant message with a non-zero usage and a normal stop supplies a figure: an aborted or
/// failed message has no usable usage, and a block superseded by a newer prefix message describes a
/// context that no longer exists, so the walk skips it and keeps looking.
#[must_use]
pub fn estimate_context_tokens(messages: &[dpi_agent::AgentMessage]) -> ContextEstimate {
    match last_assistant_usage(messages) {
        None => {
            let estimated: f64 = messages.iter().map(estimate_tokens).sum();
            ContextEstimate {
                tokens: estimated,
                usage_tokens: 0.0,
                trailing_tokens: estimated,
                last_usage_index: None,
            }
        }
        Some((usage, index)) => {
            let usage_tokens = calculate_context_tokens(&usage);
            let trailing: f64 = messages[index + 1..].iter().map(estimate_tokens).sum();
            ContextEstimate {
                tokens: usage_tokens + trailing,
                usage_tokens,
                trailing_tokens: trailing,
                last_usage_index: Some(index),
            }
        }
    }
}

/// The context estimate, `ContextUsageEstimate`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContextEstimate {
    /// Estimated total context tokens.
    pub tokens: f64,
    /// Tokens reported by the most recent applicable usage block.
    pub usage_tokens: f64,
    /// Estimated tokens after that block.
    pub trailing_tokens: f64,
    /// Index of the message that provided the usage, or `None`.
    pub last_usage_index: Option<usize>,
}

/// The last assistant usage a context estimate may trust, and where it was.
///
/// A usage block is usable only from a message that stopped normally with a non-zero figure. And a block
/// that predates a later prefix message cannot describe the current prefix, because that message was not
/// in the request the block came from - which is why the walk keeps a running maximum timestamp and skips
/// a block older than it.
fn last_assistant_usage(messages: &[dpi_agent::AgentMessage]) -> Option<(Usage, usize)> {
    let mut latest_prefix_timestamp = f64::NEG_INFINITY;
    let mut found: Option<(Usage, usize)> = None;
    for (index, message) in messages.iter().enumerate() {
        let Some(assistant) = message.as_assistant() else {
            // A non-assistant message is part of the prefix: a block before it cannot describe the
            // context that now includes it.
            continue;
        };
        let usable = assistant.stop_reason != StopReason::Aborted
            && assistant.stop_reason != StopReason::Error
            && calculate_context_tokens(&assistant.usage) > 0.0;
        if usable && assistant.timestamp.get() >= latest_prefix_timestamp {
            found = Some((assistant.usage.clone(), index));
        }
        latest_prefix_timestamp = latest_prefix_timestamp.max(assistant.timestamp.get());
    }
    found
}

/// `shouldCompact`: whether `contextTokens` leaves less than the reserve free.
#[must_use]
pub fn should_compact(
    context_tokens: f64,
    context_window: f64,
    settings: CompactionSettings,
) -> bool {
    if !settings.enabled {
        return false;
    }
    context_tokens > context_window - settings.reserve_tokens
}

/// The latest compaction entry on a branch, `getLatestCompactionEntry`.
#[must_use]
pub fn latest_compaction(branch: &[SessionEntry]) -> Option<&SessionEntry> {
    branch
        .iter()
        .rev()
        .find(|entry| matches!(entry, SessionEntry::Compaction { .. }))
}

/// The entries after `entry_id` on the branch, or none when the id is absent or unknown.
fn entries_after<'a>(branch: &'a [SessionEntry], entry_id: Option<&str>) -> &'a [SessionEntry] {
    let Some(entry_id) = entry_id else {
        return &[];
    };
    match branch.iter().position(|entry| entry.id() == entry_id) {
        Some(index) => &branch[index + 1..],
        None => &[],
    }
}

/// An estimate of the context, plus where its usage figure came from.
///
/// The session needs the timestamp of the message that supplied the usage, because a figure captured
/// before the latest compaction boundary is stale. The original looks the index up in
/// `agent.state.messages` and then in the branch; here the projection's entries carry their timestamps
/// through [`ContextUsageEstimate`]'s index.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProjectedEstimate {
    /// The estimated context tokens.
    pub tokens: f64,
    /// When the message that supplied the usage figure was written, if one did.
    pub last_usage_entry_ms: Option<f64>,
}

/// Estimates a projection's context, refusing a usage figure captured before a later edit or boundary.
///
/// `estimateProjectedContextTokens` in `compaction.ts`. The messages come from the store's projection, so
/// the estimation itself is `dpi-ai`'s; what this adds is the refusal: when the entry that supplied the
/// usage was written before the latest `context_edit` or `compaction` on the branch, its figure
/// describes a context that no longer exists, so the estimate falls back to message sizes.
#[must_use]
pub fn estimate_projected(
    projection: &[SessionEntry],
    branch: &[SessionEntry],
) -> ProjectedEstimate {
    let messages: Vec<dpi_agent::AgentMessage> = projection
        .iter()
        .filter_map(|entry| match entry {
            SessionEntry::Message { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect();
    let estimate = estimate_context_tokens(&messages);
    let Some(index) = estimate.last_usage_index else {
        return ProjectedEstimate {
            tokens: estimate.tokens,
            last_usage_entry_ms: None,
        };
    };
    // Which projected entry supplied the usage figure.
    let mut walked = 0usize;
    let mut usage_entry_id: Option<&str> = None;
    for entry in projection {
        let contributes = usize::from(matches!(entry, SessionEntry::Message { .. }));
        if index < walked + contributes {
            usage_entry_id = Some(entry.id());
            break;
        }
        walked += contributes;
    }
    let usage_index =
        usage_entry_id.and_then(|id| branch.iter().position(|entry| entry.id() == id));
    let latest_invalidating = branch.iter().rposition(|entry| {
        matches!(
            entry,
            SessionEntry::ContextEdit { .. } | SessionEntry::Compaction { .. }
        )
    });
    // The original starts both indexes at `-1`, where `-1` means "no such entry". A path with no
    // context edit and no compaction is the ordinary case, and there the provider's figure stands:
    // requiring a boundary here would discard every usage in a plain conversation and fall through to
    // the character estimate, which is how the footer came to report the system prompt's size.
    let trusted = usage_index.is_some_and(|usage| match latest_invalidating {
        Some(invalidating) => usage > invalidating,
        None => true,
    });
    if trusted {
        return ProjectedEstimate {
            tokens: estimate.tokens,
            last_usage_entry_ms: usage_index.and_then(|index| usage_entry_ms(branch, index)),
        };
    }

    // Refused: fall back to message sizes. A system message is charged on its own because the
    // original charges the *current* system message once, not every historical one.
    let mut tokens = 0.0;
    let mut seen_system = false;
    for message in &messages {
        if message.role() == "system" {
            if seen_system {
                continue;
            }
            seen_system = true;
        }
        tokens += estimate_tokens(message);
    }
    ProjectedEstimate {
        tokens,
        last_usage_entry_ms: None,
    }
}

/// When the message entry at `index` was written, from its message's timestamp.
fn usage_entry_ms(branch: &[SessionEntry], index: usize) -> Option<f64> {
    match branch.get(index)? {
        SessionEntry::Message { message, .. } => message
            .as_assistant()
            .map(|assistant| assistant.timestamp.get()),
        _ => None,
    }
}

/// The estimate the session reports as context usage, `estimateProjectedContextTokens`.
#[must_use]
pub fn projected_usage(store: &dyn SessionStore) -> ProjectedEstimate {
    estimate_projected(&store.entries(), &store.branch())
}

/// What the session should do with a failed attempt before retrying, `_omitRecoveryAttempt`.
///
/// The failed assistant message and the tool results answering *its* calls must both leave the model's
/// context, or the next request carries an unpaired tool result, which providers reject. `context_edit`
/// entries express that in the transcript without rewriting history, so a resume replays the same
/// omission.
///
/// Returns the entry ids to omit, in transcript order. An empty vector means nothing to do, which is the
/// case when the message was never persisted (a retry of a prompt that never reached the store).
#[must_use]
pub fn omission_targets(
    message: &AssistantMessage,
    message_entry_id: Option<&str>,
    messages: &[dpi_agent::AgentMessage],
    entry_ids: &[Option<String>],
) -> Vec<String> {
    let call_ids: Vec<&str> = message
        .content
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::AssistantContent::ToolCall(call) => Some(call.id.as_str()),
            _ => None,
        })
        .collect();

    // The failed attempt's position, by entry id when it has one (a context edit replaces the
    // projected copy, so identity is not enough) and by identity otherwise.
    let start = messages.iter().position(|candidate| {
        candidate
            .as_assistant()
            .is_some_and(|assistant| std::ptr::eq(assistant, message))
    });
    let start = match (start, message_entry_id) {
        (Some(index), _) => Some(index),
        (None, Some(id)) => entry_ids
            .iter()
            .position(|entry| entry.as_deref() == Some(id)),
        (None, None) => None,
    };

    let mut targets: Vec<String> = message_entry_id.map(str::to_owned).into_iter().collect();
    let Some(start) = start else {
        return targets;
    };
    for (offset, candidate) in messages.iter().enumerate().skip(start + 1) {
        if candidate.role() == "assistant" {
            break;
        }
        let Some(result) = candidate.as_tool_result() else {
            continue;
        };
        if call_ids.contains(&result.tool_call_id.as_str()) {
            if let Some(Some(id)) = entry_ids.get(offset) {
                targets.push(id.clone());
            }
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{Api, JsNumber, ProviderId};

    fn settings() -> CompactionSettings {
        CompactionSettings {
            enabled: true,
            reserve_tokens: 1000.0,
            keep_recent_tokens: 500.0,
        }
    }

    fn model(context_window: f64, max_tokens: f64) -> Model {
        Model {
            context_window: JsNumber::new(context_window),
            max_tokens: JsNumber::new(max_tokens),
            ..Model::default()
        }
    }

    fn assistant(stop: StopReason, usage: Usage, timestamp: f64) -> AssistantMessage {
        let mut message = AssistantMessage::pending(
            Api::from("openai-completions"),
            ProviderId::from("openai"),
            "m",
            JsNumber::new(timestamp),
        );
        message.stop_reason = stop;
        message.usage = usage;
        message
    }

    fn usage(input: f64, output: f64) -> Usage {
        let mut usage = Usage::zero();
        usage.input = JsNumber::new(input);
        usage.output = JsNumber::new(output);
        usage
    }

    fn message_entry(id: &str, message: AgentMessage) -> SessionEntry {
        SessionEntry::Message {
            id: id.to_owned(),
            message,
        }
    }

    use dpi_agent::AgentMessage;

    #[test]
    fn a_disabled_policy_never_compacts() {
        let disabled = CompactionSettings {
            enabled: false,
            ..settings()
        };
        let assistant = assistant(StopReason::Stop, usage(2000.0, 10.0), 10.0);
        let branch = vec![message_entry(
            "a",
            AgentMessage::assistant(assistant.clone()),
        )];
        let evidence = CompactionEvidence {
            message: &assistant,
            message_model: Some(&model(1000.0, 100.0)),
            selected_model: Some(&model(1000.0, 100.0)),
            projection: &branch,
            branch: &branch,
            message_entry_id: Some("a"),
            recovery_attempted: false,
            settings: disabled,
            skip_aborted_check: true,
        };
        assert_eq!(plan(&evidence), CompactionCase::None);
    }

    #[test]
    fn an_aborted_message_is_skipped_when_the_caller_says_so() {
        let assistant = assistant(StopReason::Aborted, usage(5000.0, 0.0), 10.0);
        let branch = vec![message_entry(
            "a",
            AgentMessage::assistant(assistant.clone()),
        )];
        let evidence = CompactionEvidence {
            message: &assistant,
            message_model: Some(&model(1000.0, 100.0)),
            selected_model: None,
            projection: &branch,
            branch: &branch,
            message_entry_id: Some("a"),
            recovery_attempted: false,
            settings: settings(),
            skip_aborted_check: true,
        };
        assert_eq!(plan(&evidence), CompactionCase::None);
    }

    #[test]
    fn a_message_from_before_the_latest_boundary_does_not_compact() {
        let assistant = assistant(StopReason::Stop, usage(5000.0, 10.0), 5.0);
        let branch = vec![
            message_entry("a", AgentMessage::assistant(assistant.clone())),
            SessionEntry::Compaction {
                id: "c".to_owned(),
                timestamp_ms: 10.0,
                summary: "s".to_owned(),
                tokens_before: 0,
                usage: None,
            },
        ];
        let evidence = CompactionEvidence {
            message: &assistant,
            message_model: Some(&model(1000.0, 100.0)),
            selected_model: None,
            projection: &branch,
            branch: &branch,
            message_entry_id: Some("a"),
            recovery_attempted: false,
            settings: settings(),
            skip_aborted_check: true,
        };
        assert_eq!(plan(&evidence), CompactionCase::None);
    }

    #[test]
    fn a_message_from_another_model_does_not_trigger_overflow_handling() {
        // The message came from a model the session no longer has: no overflow case, and the threshold
        // case is judged against the *current* window, which is large enough.
        let assistant = assistant(StopReason::Error, usage(5000.0, 0.0), 10.0);
        let branch = vec![message_entry(
            "a",
            AgentMessage::assistant(assistant.clone()),
        )];
        let evidence = CompactionEvidence {
            message: &assistant,
            message_model: None,
            selected_model: Some(&model(200_000.0, 100.0)),
            projection: &branch,
            branch: &branch,
            message_entry_id: Some("a"),
            recovery_attempted: false,
            settings: settings(),
            skip_aborted_check: true,
        };
        // Error usage is ignored and the estimate is tiny, so nothing compacts.
        assert_eq!(plan(&evidence), CompactionCase::None);
    }

    #[test]
    fn a_completed_response_that_exceeded_the_window_compacts_without_retrying() {
        let assistant = assistant(StopReason::Stop, usage(5000.0, 10.0), 10.0);
        let branch = vec![message_entry(
            "a",
            AgentMessage::assistant(assistant.clone()),
        )];
        let evidence = CompactionEvidence {
            message: &assistant,
            message_model: Some(&model(1000.0, 100.0)),
            selected_model: None,
            projection: &branch,
            branch: &branch,
            message_entry_id: Some("a"),
            recovery_attempted: false,
            settings: settings(),
            skip_aborted_check: true,
        };
        assert_eq!(plan(&evidence), CompactionCase::OverflowNoRetry);
    }

    #[test]
    fn an_explicit_overflow_error_compacts_and_retries() {
        let mut assistant = assistant(StopReason::Error, usage(10.0, 0.0), 10.0);
        assistant.error_message = Some("prompt is too long: 2000 tokens".to_owned());
        let branch = vec![message_entry(
            "a",
            AgentMessage::assistant(assistant.clone()),
        )];
        let evidence = CompactionEvidence {
            message: &assistant,
            message_model: Some(&model(1000.0, 100.0)),
            selected_model: None,
            projection: &branch,
            branch: &branch,
            message_entry_id: Some("a"),
            recovery_attempted: false,
            settings: settings(),
            skip_aborted_check: true,
        };
        assert_eq!(
            plan(&evidence),
            CompactionCase::OverflowWithRetry { explicit: true }
        );
    }

    #[test]
    fn a_cut_off_response_with_budget_left_is_recoverable() {
        assert!(is_recoverable_length(
            &assistant(StopReason::Length, usage(10.0, 50.0), 1.0),
            100.0
        ));
        assert!(!is_recoverable_length(
            &assistant(StopReason::Length, usage(10.0, 100.0), 1.0),
            100.0
        ));
        assert!(!is_recoverable_length(
            &assistant(StopReason::Stop, usage(10.0, 10.0), 1.0),
            100.0
        ));
        // No budget known is not recoverable: there is nothing to compare against.
        assert!(!is_recoverable_length(
            &assistant(StopReason::Length, usage(10.0, 0.0), 1.0),
            0.0
        ));
    }

    #[test]
    fn a_threshold_crossing_compacts() {
        let assistant = assistant(StopReason::Stop, usage(500.0, 10.0), 10.0);
        let branch = vec![message_entry(
            "a",
            AgentMessage::assistant(assistant.clone()),
        )];
        let evidence = CompactionEvidence {
            message: &assistant,
            message_model: Some(&model(1000.0, 100.0)),
            selected_model: None,
            projection: &branch,
            branch: &branch,
            message_entry_id: Some("a"),
            recovery_attempted: false,
            // A reserve that makes 510 tokens exceed the window.
            settings: CompactionSettings {
                enabled: true,
                reserve_tokens: 600.0,
                keep_recent_tokens: 100.0,
            },
            skip_aborted_check: true,
        };
        assert_eq!(plan(&evidence), CompactionCase::Threshold);
    }

    #[test]
    fn the_total_wins_over_the_parts() {
        let mut value = usage(10.0, 20.0);
        value.total_tokens = JsNumber::new(99.0);
        assert_eq!(calculate_context_tokens(&value), 99.0);
        assert_eq!(calculate_context_tokens(&usage(10.0, 20.0)), 30.0);
    }
}
