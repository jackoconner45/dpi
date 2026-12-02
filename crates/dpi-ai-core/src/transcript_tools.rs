// Splitting tool declarations between the request field and in-place transcript changes.
//
// `resolveTranscriptTools` and its two types from `utils/transcript.ts`. Not every transport can
// express a tool set changing mid-conversation, and the three answers differ in where the current
// set lives:
//
//   * `none`: only the top-level field exists, so it always carries the current set and every
//     system message's tool changes are already folded into it.
//   * `additions`: a tool may be added at a later message, but not removed or redefined. A
//     top-level list cannot be replaced, so the top-level list becomes the state *after* the last
//     removal or redefinition and later additions stay in place. The prefix stays cacheable and is
//     invalidated once per removal instead of on every later addition.
//   * `changes`: every tool, including the initial ones, is declared in place by its own system
//     message, so the top-level list is empty and nothing is folded.

use crate::message::Message;
use crate::tool::Tool;
use crate::transcript::{
    get_current_tools, get_initial_system_message, last_non_additive_tool_change,
};

/// How a transport can express tool changes after the first request, `TranscriptToolSupport`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptToolSupport {
    /// Only the top-level tool list exists; it always holds the current tools.
    None,
    /// Tools can be added at a later message, but not removed or redefined.
    Additions,
    /// Every tool is declared in place, and a later declaration replaces the earlier one.
    Changes,
}

/// Where a transcript's tool declarations go, `TranscriptTools`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptTools {
    /// Tools sent in the top-level request field.
    #[serde(default)]
    pub request_tools: Vec<Tool>,
    /// Number of leading system messages whose tool changes `request_tools` already holds.
    ///
    /// A later system message carries its own tool changes in place, so a caller that walks the
    /// transcript starts applying them after this many system messages.
    pub folded_system_messages: usize,
}

/// Splits tool declarations between the top-level request field and in-place changes,
/// `resolveTranscriptTools`.
///
/// `folded_system_messages` is a count, which is why [`last_non_additive_tool_change`] is index-based.
///
/// [`last_non_additive_tool_change`]: crate::transcript::last_non_additive_tool_change
#[must_use]
pub fn resolve_transcript_tools(
    messages: &[Message],
    support: TranscriptToolSupport,
) -> TranscriptTools {
    let system_message_count = messages
        .iter()
        .filter(|message| matches!(message, Message::System(_)))
        .count();
    match support {
        TranscriptToolSupport::None => TranscriptTools {
            request_tools: get_current_tools(messages),
            folded_system_messages: system_message_count,
        },
        TranscriptToolSupport::Changes => TranscriptTools {
            request_tools: Vec::new(),
            folded_system_messages: 0,
        },
        TranscriptToolSupport::Additions => {
            // A leading system message is always folded, even when it carries no tool change, so
            // the first message stays anchored to the top-level list rather than being re-declared.
            let leading = usize::from(get_initial_system_message(messages).is_some());
            // The index is over system messages, so `+ 1` counts through the offending one; no such
            // change leaves nothing to count through.
            let last_change = last_non_additive_tool_change(messages).map_or(0, |index| index + 1);
            let folded = leading.max(last_change);
            // `slice(0, folded)` over the *system* messages, which is what `getCurrentTools` walks;
            // the transcript's non-system entries contribute nothing to it.
            let folded_messages: Vec<Message> = messages
                .iter()
                .filter(|message| matches!(message, Message::System(_)))
                .take(folded)
                .cloned()
                .collect();
            TranscriptTools {
                request_tools: get_current_tools(&folded_messages),
                folded_system_messages: folded,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JsNumber, ToolReference};

    fn tool(name: &str) -> Tool {
        Tool::new(
            name,
            "d",
            crate::JsonObject::from_iter([("type", crate::JsonValue::from("object"))]),
        )
    }

    fn change(added: &[Tool], removed: &[(&str, ())], timestamp: f64) -> Message {
        let removed: Vec<ToolReference> = removed
            .iter()
            .map(|(name, ())| ToolReference {
                name: (*name).to_string(),
                extra: crate::Extra::new(),
            })
            .collect();
        Message::System(crate::transcript::tool_change_message(
            added,
            &removed,
            JsNumber::new(timestamp),
        ))
    }

    fn user() -> Message {
        Message::User(crate::UserMessage {
            role: crate::message::UserRole::User,
            content: crate::message::UserContent::Text("hi".to_string()),
            timestamp: JsNumber::new(1.0),
            extra: crate::Extra::new(),
        })
    }

    #[test]
    fn none_folds_every_system_message() {
        let messages = vec![
            change(&[tool("a")], &[], 0.0),
            user(),
            change(&[tool("b")], &[], 2.0),
        ];
        let tools = resolve_transcript_tools(&messages, TranscriptToolSupport::None);
        assert_eq!(tools.request_tools.len(), 2);
        assert_eq!(tools.folded_system_messages, 2);
    }

    #[test]
    fn changes_folds_nothing() {
        let messages = vec![change(&[tool("a")], &[], 0.0)];
        let tools = resolve_transcript_tools(&messages, TranscriptToolSupport::Changes);
        assert!(tools.request_tools.is_empty());
        assert_eq!(tools.folded_system_messages, 0);
    }

    #[test]
    fn additions_anchor_after_the_last_removal() {
        let messages = vec![
            change(&[tool("a"), tool("b")], &[], 0.0),
            user(),
            change(&[], &[("a", ())], 2.0),
            change(&[tool("c")], &[], 3.0),
        ];
        let tools = resolve_transcript_tools(&messages, TranscriptToolSupport::Additions);
        let names: Vec<&str> = tools
            .request_tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        // The removal is at system index 1, so the top-level list holds the state through it; the
        // later addition of `c` stays in place.
        assert_eq!(names, vec!["b"]);
        assert_eq!(tools.folded_system_messages, 2);
    }

    #[test]
    fn additions_fold_only_the_leading_message_without_changes() {
        let messages = vec![
            change(&[tool("a")], &[], 0.0),
            user(),
            change(&[tool("b")], &[], 2.0),
        ];
        let tools = resolve_transcript_tools(&messages, TranscriptToolSupport::Additions);
        assert_eq!(tools.request_tools.len(), 1);
        assert_eq!(tools.folded_system_messages, 1);
    }
}
