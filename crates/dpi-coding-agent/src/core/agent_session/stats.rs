// Session statistics and context usage: the numbers `/session` and the footer show.
//
// Both aggregate over the *whole session file*, not the current projection, because the question they
// answer is "what did this session cost", not "what is in context now". A compaction removes messages
// from the projection but not from the bill, so a total read from the projection would drop every
// token the user paid for before the boundary.
//
// ## Why context usage is a tri-state
//
// After a compaction the last assistant usage describes the *pre-compaction* context, so it must not be
// used. When no assistant has responded since the boundary, the token count is genuinely unknown, and
// the honest answer is `None` rather than a guess: the original reports `{ tokens: null, percent: null }`
// and the footer shows the window without a fraction, which is different from showing `0%`.

use crate::core::agent_session::compaction::{calculate_context_tokens, estimate_projected};
use crate::core::agent_session::config::{ContextUsage, SessionStats, TokenTotals};
use crate::core::agent_session::seams::{SessionEntry, SessionStore};

/// Aggregates a session's totals, `getSessionStats`.
///
/// Every entry counts: a compaction's usage and a branch summary's usage were billed too, and a
/// `usage` entry records what a cache warmer cost. Tool calls are counted from the assistant messages,
/// which is the only place they exist.
#[must_use]
pub fn session_stats(
    store: &dyn SessionStore,
    context_usage: Option<ContextUsage>,
) -> SessionStats {
    let mut totals = TokenTotals::default();
    let mut user_messages = 0u64;
    let mut assistant_messages = 0u64;
    let mut tool_calls = 0u64;
    let mut tool_results = 0u64;
    let mut total_messages = 0u64;

    for entry in store.entries() {
        match &entry {
            SessionEntry::Usage { usage, .. } => totals.add(usage),
            SessionEntry::Compaction { .. } | SessionEntry::BranchSummary { .. } => {}
            SessionEntry::Message { message, .. } => {
                total_messages += 1;
                match message.as_message() {
                    Some(dpi_ai_core::Message::User(_)) => user_messages += 1,
                    Some(dpi_ai_core::Message::Assistant(assistant)) => {
                        assistant_messages += 1;
                        tool_calls += assistant
                            .content
                            .iter()
                            .filter(|block| {
                                matches!(block, dpi_ai_core::content::AssistantContent::ToolCall(_))
                            })
                            .count() as u64;
                        totals.add(&assistant.usage);
                    }
                    Some(dpi_ai_core::Message::ToolResult(result)) => {
                        tool_results += 1;
                        if let Some(usage) = &result.usage {
                            totals.add(usage);
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    SessionStats {
        session_file: store.session_file(),
        session_id: store.session_id(),
        user_messages,
        assistant_messages,
        tool_calls,
        tool_results,
        total_messages,
        tokens: totals,
        cost: totals.cost,
        context_usage,
    }
}

/// How much context the conversation occupies now, `getContextUsage`.
///
/// `None` when there is no model or the model reports no window: without a denominator a percentage is
/// meaningless, and the original answers `undefined` for both. `Some` with `tokens: None` is the
/// post-compaction case.
#[must_use]
pub fn context_usage(
    store: &dyn SessionStore,
    model: Option<&dpi_ai_core::Model>,
) -> Option<ContextUsage> {
    let context_window = model?.context_window.get();
    if context_window <= 0.0 {
        return None;
    }
    let branch = store.branch();

    // Usage is trustworthy only when an assistant responded after the latest boundary.
    if let Some(SessionEntry::Compaction { id, .. }) =
        crate::core::agent_session::compaction::latest_compaction(&branch)
    {
        let projection = store.projection();
        let trusted_entries: Vec<&str> = projection
            .entries
            .iter()
            .filter(|entry| {
                entry.messages.iter().any(|message| {
                    message.as_assistant().is_some_and(|assistant| {
                        assistant.stop_reason != dpi_ai_core::StopReason::Aborted
                            && assistant.stop_reason != dpi_ai_core::StopReason::Error
                            && calculate_context_tokens(&assistant.usage) > 0.0
                    })
                })
            })
            .map(|entry| entry.source_entry_id.as_str())
            .collect();
        let boundary_index = branch.iter().position(|entry| entry.id() == id);
        let has_post_boundary_usage = boundary_index.is_some_and(|index| {
            branch[index + 1..]
                .iter()
                .any(|entry| trusted_entries.contains(&entry.id()))
        });
        if !has_post_boundary_usage {
            return Some(ContextUsage {
                tokens: None,
                context_window,
                percent: None,
            });
        }
    }

    let estimate = estimate_projected(&branch, &branch);
    let percent = (estimate.tokens / context_window) * 100.0;
    Some(ContextUsage {
        tokens: Some(estimate.tokens),
        context_window,
        percent: Some(percent),
    })
}

/// The text of the last assistant reply, `getLastAssistantText`.
///
/// A reply that ended normally stays the last reply even without text, so `/copy` on an empty answer
/// copies nothing rather than reaching further back for an older one. A reply that did *not* end
/// normally is skipped unless it has non-blank text: an aborted or failed turn carrying partial prose is
/// worth copying, but an aborted turn with only a tool call is not.
#[must_use]
pub fn last_assistant_text(messages: &[dpi_agent::AgentMessage]) -> Option<String> {
    let last = messages.iter().rev().find_map(|message| {
        let assistant = message.as_assistant()?;
        if assistant.stop_reason != dpi_ai_core::StopReason::Stop {
            let has_text = assistant.content.iter().any(|block| match block {
                dpi_ai_core::content::AssistantContent::Text(text) => !text.text.trim().is_empty(),
                _ => false,
            });
            if !has_text {
                return None;
            }
        }
        Some(assistant)
    })?;
    let text: String = last
        .content
        .iter()
        .filter_map(|block| match block {
            dpi_ai_core::content::AssistantContent::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect();
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{Api, JsNumber, ProviderId, StopReason};

    fn assistant(text: &str, stop: StopReason) -> dpi_ai_core::AssistantMessage {
        let mut message = dpi_ai_core::AssistantMessage::pending(
            Api::from("openai-completions"),
            ProviderId::from("openai"),
            "m",
            JsNumber::new(1.0),
        );
        if !text.is_empty() {
            message
                .content
                .push(dpi_ai_core::TextContent::new(text).into());
        }
        message.stop_reason = stop;
        message
    }

    #[test]
    fn a_normal_reply_without_text_is_still_the_last_reply() {
        let messages = vec![
            dpi_agent::AgentMessage::assistant(assistant("earlier", StopReason::Stop)),
            dpi_agent::AgentMessage::assistant(assistant("", StopReason::Stop)),
        ];
        assert_eq!(last_assistant_text(&messages), None);
    }

    #[test]
    fn an_aborted_reply_needs_text_to_count() {
        let empty = vec![dpi_agent::AgentMessage::assistant(assistant(
            "",
            StopReason::Aborted,
        ))];
        assert_eq!(last_assistant_text(&empty), None);

        let partial = vec![dpi_agent::AgentMessage::assistant(assistant(
            "half a sentence",
            StopReason::Aborted,
        ))];
        assert_eq!(
            last_assistant_text(&partial),
            Some("half a sentence".to_owned())
        );
    }

    #[test]
    fn text_blocks_are_concatenated_and_trimmed() {
        let mut message = assistant("first ", StopReason::Stop);
        message
            .content
            .push(dpi_ai_core::TextContent::new("second").into());
        let messages = vec![dpi_agent::AgentMessage::assistant(message)];
        assert_eq!(
            last_assistant_text(&messages),
            Some("first second".to_owned())
        );
    }

    #[test]
    fn no_window_means_no_usage() {
        struct Empty;
        impl SessionStore for Empty {
            fn session_id(&self) -> String {
                String::new()
            }
            fn session_file(&self) -> Option<String> {
                None
            }
            fn session_name(&self) -> Option<String> {
                None
            }
            fn cwd(&self) -> String {
                String::new()
            }
            fn branch(&self) -> Vec<SessionEntry> {
                Vec::new()
            }
            fn branch_entries(&self) -> Vec<crate::session_manager::SessionEntry> {
                Vec::new()
            }
            fn entries(&self) -> Vec<SessionEntry> {
                Vec::new()
            }
            fn entry(&self, _id: &str) -> Option<SessionEntry> {
                None
            }
            fn leaf_id(&self) -> Option<String> {
                None
            }
            fn projection(&self) -> crate::core::agent_session::seams::SessionProjection {
                Default::default()
            }
            fn append_message(&self, _message: dpi_agent::AgentMessage) -> String {
                String::new()
            }
            fn append_custom_message(
                &self,
                _custom_type: &str,
                _content: crate::messages::MessageContent,
                _display: bool,
                _details: Option<dpi_ai_core::JsonValue>,
            ) -> String {
                String::new()
            }
            fn append_custom_entry(
                &self,
                _custom_type: &str,
                _data: Option<dpi_ai_core::JsonValue>,
            ) -> String {
                String::new()
            }
            fn append_context_edit(
                &self,
                _target_id: &str,
                _replacement: Option<dpi_ai_core::JsonValue>,
            ) -> String {
                String::new()
            }
            fn append_compaction(
                &self,
                _summary: &str,
                _first_kept_entry_id: &str,
                _tokens_before: f64,
                _details: Option<dpi_ai_core::JsonValue>,
                _from_extension: bool,
                _usage: Option<dpi_ai_core::Usage>,
            ) -> String {
                String::new()
            }
            fn append_model_change(&self, _provider: &str, _model_id: &str) -> String {
                String::new()
            }
            fn append_thinking_level_change(
                &self,
                _level: dpi_ai_core::ModelThinkingLevel,
            ) -> String {
                String::new()
            }
            fn append_session_info(&self, _name: &str) -> String {
                String::new()
            }
            fn append_label_change(&self, _entry_id: &str, _label: &str) -> String {
                String::new()
            }
            fn branch_with_summary(
                &self,
                _new_leaf: Option<&str>,
                _summary: &str,
                _details: Option<dpi_ai_core::JsonValue>,
                _from_extension: bool,
                _usage: Option<dpi_ai_core::Usage>,
            ) -> String {
                String::new()
            }
            fn branch_to(&self, _entry_id: &str) {}
            fn reset_leaf(&self) {}
            fn fork_for_preview(&self) -> Option<Box<dyn SessionStore>> {
                None
            }
        }
        assert_eq!(context_usage(&Empty, None), None);
        // A zero window is "no window", which is what the first assertion is about.
        let model = dpi_ai_core::Model {
            context_window: JsNumber::new(0.0),
            ..dpi_ai_core::Model::default()
        };
        assert_eq!(context_usage(&Empty, Some(&model)), None);
        let model = dpi_ai_core::Model {
            context_window: JsNumber::new(1000.0),
            ..model
        };
        let usage = context_usage(&Empty, Some(&model)).expect("a window is enough");
        assert_eq!(usage.tokens, Some(0.0));
        assert_eq!(usage.percent, Some(0.0));
    }
}
