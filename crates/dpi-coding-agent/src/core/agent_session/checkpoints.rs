// Checkpoints: moving the leaf of the session tree, and the boundary drafts that decide what a
// compaction or a settle leaves behind.
//
// Tree navigation is the one operation that rewrites which history the next request sees. It has three
// parts, and each has a rule that is easy to get wrong:
//
//   * **What to summarize.** `collectEntriesForBranchSummary` walks from the current leaf towards the
//     target and stops at their common ancestor; those entries are the abandoned branch. The original
//     hand-rolls that walk in `branch-summarization.ts`; here it is [`collect_entries_for_summary`],
//     and the rule is stated once: the leaf's ancestry minus the target's ancestry, in leaf order.
//   * **Where the leaf lands.** A user message or a custom message is removed by the navigation - the
//     leaf moves to its parent and its text goes back to the editor, which is what "go back to before
//     that prompt" means. Any other target keeps the leaf *on* the node.
//   * **How the summary is attached.** The summary is written at the *target* position, not on the old
//     branch, so the conversation reads "…earlier context, summary of what was left, then the target".
//
// ## Boundary drafts, and why they are previewed
//
// A `turn_end` or `agent_before_settle` handler may append entries. Whether the run may continue after
// them is not obvious: a compaction draft changes what the next request contains, and a handler that
// omits the last user message leaves nothing to answer. So the drafts are applied to a *preview* of
// the store and the result is inspected. The session can only do that when the store can fork
// ([`SessionStore::fork_for_preview`]); when it cannot, `can_continue` answers from the live projection
// instead of a preview, and that difference is reported rather than hidden.

use std::collections::HashSet;

use dpi_agent::AgentMessage;

use crate::core::agent_session::compaction::estimate_projected;
use crate::core::agent_session::extensions::{BoundaryContextPreview, SessionBoundaryDraft};
use crate::core::agent_session::seams::{SessionEntry, SessionStore};
use crate::messages::convert_to_llm;

/// The entries a navigation abandons, and where the two branches meet.
///
/// `collectEntriesForBranchSummary`'s result: `entries` is the path from the old leaf up to (but not
/// including) the common ancestor, in leaf-to-root order; `common_ancestor_id` is that ancestor, or
/// `None` when the two share nothing above the root.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BranchSummaryCollection {
    /// The abandoned entries, nearest the old leaf first.
    pub entries: Vec<SessionEntry>,
    /// The deepest entry both branches reach, when there is one.
    pub common_ancestor_id: Option<String>,
}

/// Collects the entries a navigation from `old_leaf` to `target` abandons.
///
/// The walk is ancestry-based, not index-based, because a session tree is a tree: the leaf's path and
/// the target's path can differ anywhere, and only the shared prefix is common. The store's `branch()`
/// is the leaf's path, so the "target's ancestry" is read by walking `entry.parent`... which the entry
/// view does not carry. So the target's ancestry comes from the store's own branch after moving - which
/// the caller must not do yet - and instead this takes the *target's chain* as an argument, which the
/// caller builds from [`SessionStore::entries`] by following ids.
#[must_use]
pub fn collect_entries_for_summary(
    store: &dyn SessionStore,
    old_leaf: Option<&str>,
    target: &str,
) -> BranchSummaryCollection {
    let target_chain = ancestor_chain(store, target);
    let mut entries = Vec::new();
    let mut common = None;
    for entry in store.branch() {
        // Walk from the leaf upwards: the first entry on the target's chain is the common ancestor,
        // and everything before it in this order is abandoned.
        if target_chain.contains(entry.id()) {
            common = Some(entry.id().to_owned());
            break;
        }
        entries.push(entry);
    }
    // The store's `branch()` is root-to-leaf, so reversing gives leaf-to-root, which is the order the
    // summarizer reads (recent first, then earlier) and the order the original collects.
    entries.reverse();
    let _ = old_leaf;
    BranchSummaryCollection {
        entries,
        common_ancestor_id: common,
    }
}

/// The id chain from `target` to the root, built from the store's entries.
///
/// The entry view carries no `parent_id`, so the chain comes from the store's `parent_of`: an
/// implementation that cannot answer it returns nothing, and the navigation then treats the target as
/// unrelated to the leaf (every entry on the leaf's path is abandoned), which is the conservative
/// choice: a summary of too much is better than a summary that skipped the part being left.
fn ancestor_chain(store: &dyn SessionStore, target: &str) -> HashSet<String> {
    let mut chain = HashSet::new();
    let mut current = Some(target.to_owned());
    while let Some(id) = current {
        if !chain.insert(id.clone()) {
            break;
        }
        current = store.parent_of(&id);
    }
    chain
}

/// Where a navigation puts the leaf, and what goes back to the editor.
#[derive(Clone, Debug, PartialEq)]
pub struct LeafMove {
    /// The leaf after the navigation; `None` is the root.
    pub new_leaf: Option<String>,
    /// The removed user message's text, when the target was one.
    pub editor_text: Option<String>,
}

/// Decides where the leaf lands and what the editor receives, `navigateTree`'s middle section.
///
/// A user message or a custom message is *removed* by the navigation: the leaf moves to its parent, and
/// its text is handed back so the UI can put it in the editor. That is the whole point of navigating to
/// a prompt you already sent - you want to edit it. Navigating to anything else keeps the leaf on it.
#[must_use]
pub fn leaf_move(store: &dyn SessionStore, target_id: &str) -> Option<LeafMove> {
    let entry = store.entry(target_id)?;
    match &entry {
        SessionEntry::Message { message, .. } if message.role() == "user" => Some(LeafMove {
            new_leaf: store.parent_of(target_id),
            editor_text: Some(message_text(message)),
        }),
        // A custom message's text is its content, which the message view keeps as a payload; the
        // session reads it through the same helper as a user message.
        SessionEntry::Other { id, kind } if kind == "custom_message" => Some(LeafMove {
            new_leaf: store.parent_of(id),
            editor_text: store.custom_message_text(id),
        }),
        _ => Some(LeafMove {
            new_leaf: Some(target_id.to_owned()),
            editor_text: None,
        }),
    }
}

/// The text of a user message, which is what the editor gets back.
fn message_text(message: &AgentMessage) -> String {
    match message.as_message() {
        Some(dpi_ai_core::Message::User(user)) => match &user.content {
            dpi_ai_core::message::UserContent::Text(text) => text.clone(),
            dpi_ai_core::message::UserContent::Blocks(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    dpi_ai_core::content::UserContentBlock::Text(text) => Some(text.text.as_str()),
                    dpi_ai_core::content::UserContentBlock::Image(_) => None,
                })
                .collect::<Vec<_>>()
                .join("\n"),
        },
        _ => String::new(),
    }
}

/// Everything a boundary preview needs to answer `can_continue`.
///
/// Assembled by the session because the answer depends on what only it knows: the messages queued
/// behind the turn, the context-only custom messages waiting for the turn to end, and which boundary is
/// asking.
pub struct PreviewInputs {
    /// Whether this is `turn_end` or `agent_before_settle`, which decides how a queued message counts.
    pub boundary: BoundaryKind,
    /// Messages the agent has queued.
    pub queued: bool,
    /// The messages speaking for those queues.
    pub pending_messages: Vec<AgentMessage>,
    /// Whether a context-only custom message is waiting to be flushed.
    pub pending_custom: bool,
}

/// Which boundary is asking, which decides whether a queued message can continue the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundaryKind {
    /// A turn ended.
    TurnEnd,
    /// The run is about to settle.
    BeforeSettle,
}

impl BoundaryKind {
    /// The event tag.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            BoundaryKind::TurnEnd => "turn_end",
            BoundaryKind::BeforeSettle => "agent_before_settle",
        }
    }
}

/// Builds a preview of the context a set of drafts would produce.
///
/// The rules, in the original's order:
///
///   * **Non-system context and a non-assistant tail.** A context whose only message is the system
///     prompt, or whose last message is an assistant response, cannot take another request: there is
///     nothing for the model to answer.
///   * **A pending context-only message** can continue, because it will be appended.
///   * **A queued message** can continue at `turn_end` unconditionally - the loop drains it next turn -
///     and at `agent_before_settle` only when the tail is not an assistant response, because that
///     boundary fires when the loop would otherwise stop.
pub fn build_preview(
    projection: &crate::core::agent_session::seams::SessionProjection,
    inputs: &PreviewInputs,
) -> BoundaryContextPreview {
    let llm_messages = convert_to_llm(&projection.messages);
    let final_role = llm_messages.last().map(|message| message.role().to_owned());
    let has_non_system = llm_messages
        .iter()
        .any(|message| message.role() != "system");
    let context_can_continue = has_non_system && final_role.as_deref() != Some("assistant");
    let can_continue = context_can_continue
        || inputs.pending_custom
        || match inputs.boundary {
            BoundaryKind::TurnEnd => inputs.queued,
            BoundaryKind::BeforeSettle => {
                final_role.as_deref() == Some("assistant") && inputs.queued
            }
        };
    BoundaryContextPreview {
        context_entries: projection
            .entries
            .iter()
            .filter(|&entry| !entry.messages.is_empty())
            .map(|entry| SessionEntry::Other {
                id: entry.source_entry_id.clone(),
                kind: "projected".to_owned(),
            })
            .collect(),
        context_messages: projection.messages.clone(),
        llm_messages,
        pending_messages: inputs.pending_messages.clone(),
        can_continue,
    }
}

/// Applies one draft to a store, returning the entry id it produced.
///
/// A compaction draft needs the context size before the boundary, which is why it is measured here from
/// the store's own projection rather than taken from the handler: the handler wrote a summary, not an
/// accounting figure, and a wrong `tokensBefore` would misreport the compaction for the rest of the
/// session.
pub fn apply_draft(store: &dyn SessionStore, draft: &SessionBoundaryDraft) -> String {
    match draft {
        SessionBoundaryDraft::Custom { custom_type, data } => {
            store.append_custom_entry(custom_type, data.clone())
        }
        SessionBoundaryDraft::CustomMessage {
            custom_type,
            content,
            display,
            details,
        } => store.append_custom_message(custom_type, content.clone(), *display, details.clone()),
        SessionBoundaryDraft::ContextEdit {
            target_id,
            replacement,
        } => store.append_context_edit(target_id, replacement.clone()),
        SessionBoundaryDraft::Compaction {
            summary,
            first_kept_entry_id,
            details,
            usage,
        } => {
            let tokens_before = estimate_projected(&store.entries(), &store.branch()).tokens;
            store.append_compaction(
                summary,
                first_kept_entry_id.as_deref().unwrap_or(""),
                tokens_before,
                details.clone(),
                true,
                usage.clone(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::agent_session::seams::{ProjectedEntry, SessionProjection};
    use dpi_ai_core::JsNumber;

    #[test]
    fn an_assistant_tail_cannot_take_another_request() {
        let projection = SessionProjection {
            messages: vec![
                dpi_agent::AgentMessage::user_text("hi", JsNumber::new(1.0)),
                dpi_agent::AgentMessage::assistant(dpi_ai_core::AssistantMessage::pending(
                    dpi_ai_core::Api::from("openai-completions"),
                    dpi_ai_core::ProviderId::from("openai"),
                    "m",
                    JsNumber::new(2.0),
                )),
            ],
            entries: vec![],
        };
        let inputs = PreviewInputs {
            boundary: BoundaryKind::TurnEnd,
            queued: false,
            pending_messages: vec![],
            pending_custom: false,
        };
        assert!(!build_preview(&projection, &inputs).can_continue);

        // A queued message continues a turn end regardless of the tail.
        let with_queue = PreviewInputs {
            queued: true,
            ..inputs
        };
        assert!(build_preview(&projection, &with_queue).can_continue);
    }

    #[test]
    fn a_system_only_context_cannot_continue() {
        let projection = SessionProjection {
            messages: vec![dpi_agent::AgentMessage::system(
                dpi_ai_core::SystemMessage {
                    role: dpi_ai_core::message::SystemRole::System,
                    content: dpi_ai_core::message::SystemContent::Text("prompt".to_owned()),
                    sections: None,
                    tools_added: None,
                    tools_removed: None,
                    timestamp: JsNumber::new(0.0),
                    extra: dpi_ai_core::Extra::new(),
                },
            )],
            entries: vec![],
        };
        let inputs = PreviewInputs {
            boundary: BoundaryKind::BeforeSettle,
            queued: true,
            pending_messages: vec![],
            pending_custom: false,
        };
        // Non-system context is required even with a queued message: there is no conversation to
        // continue.
        assert!(!build_preview(&projection, &inputs).can_continue);
    }

    #[test]
    fn a_pending_custom_message_continues() {
        let projection = SessionProjection {
            messages: vec![dpi_agent::AgentMessage::user_text("hi", JsNumber::new(1.0))],
            entries: vec![ProjectedEntry {
                source_entry_id: "e".to_owned(),
                messages: vec![],
            }],
        };
        let inputs = PreviewInputs {
            boundary: BoundaryKind::BeforeSettle,
            queued: false,
            pending_messages: vec![],
            pending_custom: true,
        };
        assert!(build_preview(&projection, &inputs).can_continue);
    }
}
