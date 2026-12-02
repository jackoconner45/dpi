// Tree navigation: moving the conversation's leaf, optionally summarizing what is abandoned.
//
// Navigating to an earlier entry is how a user rewinds. It is not a rewrite of history: the session tree
// keeps every entry, and navigation only moves the *leaf*, so the abandoned branch is still in the file
// and can be navigated back to. What changes is which entries the next request is built from.
//
// ## The four refusals
//
// All four exist because a navigation between a request and its response would corrupt the transcript's
// ordering:
//
//   * while a run streams (the response would land on the new branch);
//   * while a prompt's preflight is in flight (its context is not yet reserved);
//   * while a compaction or another navigation runs (both rewrite the context);
//   * and, separately, summarization needs a model.
//
// ## Where the summary attaches
//
// The summary is written at the *target* position, not on the abandoned branch. The conversation then reads
// "…everything before the target, a summary of what was left, then the target", which is the shape that
// keeps the target's own answer meaningful.
//
// ## A summary is optional, and a removed user message is the point
//
// Navigating to a user message or a custom message *removes* it: the leaf moves to its parent and its text
// goes back to the editor. That is what "go back and edit that prompt" means. Navigating to anything else
// keeps the leaf on it.

use dpi_agent::CancelToken;

use crate::core::agent_session::SessionError;
use crate::core::agent_session::agent_session::SessionCore;
use crate::core::agent_session::checkpoints::{collect_entries_for_summary, leaf_move};
use crate::core::agent_session::config::{TreeNavigationOptions, TreeNavigationResult};
use crate::core::agent_session::events::{AgentSessionEvent, SummarizationSource};
use crate::core::agent_session::extensions::BeforeTreeResult;
use crate::core::agent_session::maintenance::SummarizationRetryCallbacks;
use crate::core::agent_session::seams::{BranchSummary, SessionEntry};

impl SessionCore {
    /// Navigates to `target_id`, `navigateTree`.
    ///
    /// # Errors
    ///
    /// [`SessionError::Busy`] for the three in-flight refusals, [`SessionError::NoModelForSummarization`]
    /// when a summary was asked for without a model, and [`SessionError::EntryNotFound`].
    pub async fn navigate_tree(
        &self,
        target_id: &str,
        options: TreeNavigationOptions,
    ) -> Result<TreeNavigationResult, SessionError> {
        if self.is_streaming() || self.shared.with(|state| state.prompt_preflight > 0) {
            return Err(SessionError::Busy {
                message:
                    "Wait for the current response to finish before navigating the session tree."
                        .to_owned(),
            });
        }
        if self.is_compacting() {
            return Err(SessionError::Busy {
                message: "Wait for the current compaction or tree navigation to finish before navigating the session tree."
                    .to_owned(),
            });
        }

        let old_leaf = self.deps.store.leaf_id();
        if old_leaf.as_deref() == Some(target_id) {
            return Ok(TreeNavigationResult {
                cancelled: false,
                ..TreeNavigationResult::default()
            });
        }
        if options.summarize && self.model().is_none() {
            return Err(SessionError::NoModelForSummarization);
        }
        if self.deps.store.entry(target_id).is_none() {
            return Err(SessionError::EntryNotFound {
                id: target_id.to_owned(),
            });
        }

        let collection =
            collect_entries_for_summary(self.deps.store.as_ref(), old_leaf.as_deref(), target_id);
        let mut custom_instructions = options.custom_instructions.clone();
        let mut replace_instructions = options.replace_instructions;
        let mut label = options.label.clone();

        let token = CancelToken::new();
        self.shared
            .with(|state| state.maintenance.branch_summary = Some(token.clone()));

        let result = self
            .run_navigation(
                target_id,
                old_leaf.as_deref(),
                &collection.entries,
                collection.common_ancestor_id.as_deref(),
                &options,
                &mut custom_instructions,
                &mut replace_instructions,
                &mut label,
                &token,
            )
            .await;

        // A navigation started from a `session_tree` handler owns the handle now, so it is cleared only
        // when this call still owns it.
        let still_ours = self.shared.with(|state| {
            state
                .maintenance
                .branch_summary
                .as_ref()
                .is_some_and(|held| !held.is_cancelled())
        }) && !token.is_cancelled();
        if still_ours {
            self.shared
                .with(|state| state.maintenance.branch_summary = None);
        }
        self.resolve_idle_wait();
        result
    }

    /// The navigation's middle: the handler, the summary, the leaf move.
    #[allow(clippy::too_many_arguments)]
    async fn run_navigation(
        &self,
        target_id: &str,
        old_leaf: Option<&str>,
        entries_to_summarize: &[SessionEntry],
        common_ancestor: Option<&str>,
        options: &TreeNavigationOptions,
        custom_instructions: &mut Option<String>,
        replace_instructions: &mut bool,
        label: &mut Option<String>,
        token: &CancelToken,
    ) -> Result<TreeNavigationResult, SessionError> {
        let mut extension_summary = None;
        let mut from_extension = false;

        if self.deps.extensions.has_handlers("session_before_tree") {
            let host = self.extension_host();
            let result: BeforeTreeResult = self
                .deps
                .extensions
                .emit_before_tree(
                    target_id,
                    old_leaf,
                    common_ancestor,
                    entries_to_summarize,
                    options.summarize,
                    &host,
                )
                .await;
            if result.cancel {
                return Ok(TreeNavigationResult {
                    cancelled: true,
                    ..TreeNavigationResult::default()
                });
            }
            if let Some(summary) = result.summary {
                if options.summarize {
                    extension_summary = Some(summary);
                    from_extension = true;
                }
            }
            if let Some(instructions) = result.custom_instructions {
                *custom_instructions = Some(instructions);
            }
            if let Some(replace) = result.replace_instructions {
                *replace_instructions = replace;
            }
            if let Some(result_label) = result.label {
                *label = Some(result_label);
            }
        }

        let mut summary_text = None;
        let mut summary_details = None;
        let mut summary_usage = None;
        if options.summarize && !entries_to_summarize.is_empty() && extension_summary.is_none() {
            let Some(model) = self.model() else {
                return Err(SessionError::NoModelForSummarization);
            };
            let auth = self.summarization_auth(&model, token).await;
            let callbacks = SummarizationRetryCallbacks::new(
                std::sync::Arc::clone(&self.listeners),
                SummarizationSource::BranchSummary,
            );
            match self
                .deps
                .summarizer
                .summarize(
                    entries_to_summarize,
                    &auth,
                    custom_instructions.as_deref(),
                    *replace_instructions,
                    Some(&callbacks),
                    token,
                )
                .await
            {
                Ok(BranchSummary {
                    summary,
                    usage,
                    read_files,
                    modified_files,
                }) => {
                    summary_text = Some(summary);
                    summary_usage = usage;
                    summary_details = Some(file_list_details(&read_files, &modified_files));
                }
                Err(failure) if failure.aborted => {
                    return Ok(TreeNavigationResult {
                        cancelled: true,
                        aborted: true,
                        ..TreeNavigationResult::default()
                    });
                }
                Err(failure) => {
                    return Err(SessionError::CompactionFailed {
                        message: failure.message,
                    });
                }
            }
        } else if let Some(summary) = extension_summary {
            summary_text = Some(summary.summary);
            summary_details = summary.details;
            summary_usage = summary.usage;
        }

        let Some(move_) = leaf_move(self.deps.store.as_ref(), target_id) else {
            return Err(SessionError::EntryNotFound {
                id: target_id.to_owned(),
            });
        };

        let mut summary_entry_id = None;
        if let Some(summary) = &summary_text {
            let id = self.deps.store.branch_with_summary(
                move_.new_leaf.as_deref(),
                summary,
                summary_details,
                from_extension,
                summary_usage,
            );
            summary_entry_id = Some(id.clone());
            if let Some(label) = label {
                self.deps.store.append_label_change(&id, label);
            }
        } else if move_.new_leaf.is_none() {
            self.deps.store.reset_leaf();
        } else if let Some(new_leaf) = &move_.new_leaf {
            self.deps.store.branch_to(new_leaf);
        }

        if let Some(label) = label {
            if summary_text.is_none() {
                self.deps.store.append_label_change(target_id, label);
            }
        }

        self.refresh_finalized_context();
        self.restore_tools_from_transcript(&self.deps.default_tool_modifiers);

        // The selected context is installed, so a `session_tree` handler may prompt or navigate again.
        self.shared
            .with(|state| state.maintenance.branch_summary = None);
        self.dispatch_extension(crate::extensions::ExtensionEvent::SessionTree {
            entry_id: self.deps.store.leaf_id(),
        })
        .await;

        Ok(TreeNavigationResult {
            editor_text: move_.editor_text,
            cancelled: false,
            aborted: false,
            summary_entry_id,
        })
    }

    /// The user messages usable as fork points, `getUserMessagesForForking`.
    #[must_use]
    pub fn user_messages_for_forking(&self) -> Vec<ForkPoint> {
        self.deps
            .store
            .entries()
            .into_iter()
            .filter_map(|entry| match entry {
                SessionEntry::Message { id, message } if message.role() == "user" => {
                    let text = user_text(&message);
                    (!text.is_empty()).then_some(ForkPoint { entry_id: id, text })
                }
                _ => None,
            })
            .collect()
    }

    /// Invalidates every captured extension context, for a session replacement.
    pub fn invalidate_extension_contexts(&self, reason: &str) {
        self.deps.extensions.invalidate(reason);
    }
}

/// A user message a fork can start from, `getUserMessagesForForking`'s entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForkPoint {
    /// The entry's id.
    pub entry_id: String,
    /// Its text.
    pub text: String,
}

/// The text of a user message.
fn user_text(message: &dpi_agent::AgentMessage) -> String {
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

/// The details a branch summary records about the files it touched.
fn file_list_details(read: &[String], modified: &[String]) -> dpi_ai_core::JsonValue {
    let mut object = dpi_ai_core::JsonObject::new();
    object.insert(
        "readFiles",
        dpi_ai_core::JsonValue::Array(
            read.iter()
                .map(|path| dpi_ai_core::JsonValue::String(path.clone()))
                .collect(),
        ),
    );
    object.insert(
        "modifiedFiles",
        dpi_ai_core::JsonValue::Array(
            modified
                .iter()
                .map(|path| dpi_ai_core::JsonValue::String(path.clone()))
                .collect(),
        ),
    );
    dpi_ai_core::JsonValue::Object(object)
}

/// The event a navigation publishes, so a mode can redraw the tree.
#[must_use]
pub fn navigation_event(entry_id: Option<String>) -> AgentSessionEvent {
    AgentSessionEvent::SessionInfoChanged { name: entry_id }
}
