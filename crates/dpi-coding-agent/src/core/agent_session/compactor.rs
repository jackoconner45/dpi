// The compactor and branch summarizer a host installs: the ported preparation, the session's own
// transport, and the entries a summary becomes.
//
// `docs/REMAINING.md` 4.1 and 4.2 describe the gap this module closes. Until it existed every host
// installed a `NoCompactor`/`NoSummarizer` that refused, so the decision logic ran and nothing was
// ever summarized. The pieces were already ported and oracle-tested; what was missing was the join
// between them:
//
// ```text
// store.branch_entries()                      the store's own entries, root first
//   -> prepare_compaction(entries, settings)  the cut, the split turn, the tokens before, file ops
//     -> compact(...) / generate_branch_summary(...)   one request, retried under settings.retry
//       -> the summary text a compaction entry carries
// ```
//
// ## Why it holds a store and a transport
//
// The original's `compact()` is a free function the session calls with `this.sessionManager` and
// `this.agent.streamFunction`. A `Compactor` here is built by the host *before* the session exists, so
// it is given the same two things instead: the store it prepares over, and the stream function the
// session's own `AgentOptions` is configured with. Passing the identical `Arc<dyn StreamFn>` to both
// is what keeps a summary on the session's transport - provider auth, proxy base URLs, attribution
// headers - rather than on a second path that could drift.
//
// ## Why `branch_entries` and not the session's entry view
//
// Compaction reads what the view drops: a boundary's `firstKeptEntryId` (where the projection
// truncates), its `details` and `fromHook` (the file tracking a later summary continues), parent links
// (what a path walk follows), and a custom message's body. A summary built from the view would
// re-summarize history an earlier compaction already replaced, which is the one thing a second
// compaction must not do.

use std::collections::BTreeSet;
use std::sync::Arc;

use dpi_agent::{Clock, StreamFn};
use dpi_ai::RetryPolicy;
use dpi_ai::retry::Sleeper;
use dpi_ai_core::{CancelToken, ModelThinkingLevel, ProviderEnv, ProviderHeaders, ThinkingLevel};

use crate::core::agent_session::hooks::thinking_level_option;
use crate::core::agent_session::seams::{
    BranchSummarizer, BranchSummary, CompactionFailure, CompactionPreparation,
    CompactionSettings as SessionCompactionSettings, CompactionSummary, Compactor, SessionEntry,
    SessionStore, SettingsStore, SummarizationAuth,
};
use crate::core::compaction::branch_summarization::{
    GenerateBranchSummaryOptions, generate_branch_summary,
};
use crate::core::compaction::compaction::{
    CompactionInput, CompactionSettings, compact, prepare_compaction,
};
use crate::core::compaction::summarize::SummarizationRequest;

/// The compactor and summarizer a host installs over a store and a transport.
pub struct ModelCompactor {
    store: Arc<dyn SessionStore>,
    settings: Arc<dyn SettingsStore>,
    stream: Arc<dyn StreamFn>,
    clock: Arc<dyn Clock>,
    sleeper: Arc<dyn Sleeper>,
}

impl ModelCompactor {
    /// A compactor over `store`, summarizing through `stream`.
    ///
    /// `settings` supplies the retry policy and the branch-summary budget, both read per call because
    /// a reload must be visible without rebuilding the session.
    #[must_use]
    pub fn new(
        store: Arc<dyn SessionStore>,
        settings: Arc<dyn SettingsStore>,
        stream: Arc<dyn StreamFn>,
        clock: Arc<dyn Clock>,
        sleeper: Arc<dyn Sleeper>,
    ) -> Self {
        Self {
            store,
            settings,
            stream,
            clock,
            sleeper,
        }
    }

    /// The request a summarization call is made with, from the resolved auth.
    fn request<'a>(
        &self,
        auth: &'a SummarizationAuth,
        callbacks: Option<&'a dyn dpi_ai::RetryCallbacks>,
        signal: &'a CancelToken,
    ) -> SummarizationRequest<'a> {
        SummarizationRequest {
            model: &auth.model,
            api_key: auth.api_key.clone(),
            headers: headers_of(auth.headers.as_deref()),
            env: env_of(auth.env.as_deref()),
            reasoning: reasoning_of(&auth.model, auth.thinking_level),
            session_id: None,
            signal,
            retry: Some(self.retry_policy()),
            callbacks,
        }
    }

    /// `settings.retry` in the transport's shape.
    fn retry_policy(&self) -> RetryPolicy {
        let settings = self.settings.retry_settings();
        RetryPolicy {
            enabled: settings.enabled,
            max_retries: f64::from(settings.max_retries),
            base_delay_ms: settings.base_delay_ms,
            max_agent_delay_ms: Some(settings.max_agent_delay_ms),
        }
    }
}

#[async_trait::async_trait]
impl Compactor for ModelCompactor {
    fn prepare(&self, settings: SessionCompactionSettings) -> Option<CompactionPreparation> {
        let entries = self.store.branch_entries();
        let preparation = prepare_compaction(&entries, compaction_settings(settings))?;
        Some(CompactionPreparation {
            first_kept_entry_id: preparation.first_kept_entry_id,
            messages_to_summarize: preparation.messages_to_summarize,
            turn_prefix_messages: preparation.turn_prefix_messages,
            is_split_turn: preparation.is_split_turn,
            tokens_before: preparation.tokens_before,
            previous_summary: preparation.previous_summary,
            file_ops: preparation.file_ops,
        })
    }

    async fn summarize(
        &self,
        preparation: &CompactionPreparation,
        auth: &SummarizationAuth,
        custom_instructions: Option<&str>,
        callbacks: Option<&dyn dpi_ai::RetryCallbacks>,
        signal: &CancelToken,
    ) -> Result<CompactionSummary, CompactionFailure> {
        if signal.is_cancelled() {
            return Err(CompactionFailure::aborted());
        }
        let request = self.request(auth, callbacks, signal);
        let input = CompactionInput {
            messages_to_summarize: &preparation.messages_to_summarize,
            turn_prefix_messages: &preparation.turn_prefix_messages,
            is_split_turn: preparation.is_split_turn,
            previous_summary: preparation.previous_summary.as_deref(),
            file_ops: &preparation.file_ops,
        };
        let result = compact(
            &input,
            custom_instructions,
            &request,
            self.stream.as_ref(),
            self.sleeper.as_ref(),
            self.clock.as_ref(),
        )
        .await;
        match result {
            Ok(compacted) => Ok(CompactionSummary {
                summary: compacted.summary,
                usage: compacted.usage,
                details: serde_json::to_value(&compacted.details)
                    .ok()
                    .map(Into::into),
            }),
            // A cancellation is reported as one, whichever request noticed it: the provider's answer
            // and the caller's token can both say so, and they mean the same thing to a session.
            Err(_) if signal.is_cancelled() => Err(CompactionFailure::aborted()),
            Err(message) => Err(CompactionFailure::new(message)),
        }
    }
}

#[async_trait::async_trait]
impl BranchSummarizer for ModelCompactor {
    async fn summarize(
        &self,
        entries: &[SessionEntry],
        auth: &SummarizationAuth,
        custom_instructions: Option<&str>,
        replace_instructions: bool,
        callbacks: Option<&dyn dpi_ai::RetryCallbacks>,
        signal: &CancelToken,
    ) -> Result<BranchSummary, CompactionFailure> {
        if signal.is_cancelled() {
            return Err(CompactionFailure::aborted());
        }
        // The abandoned entries, in the store's own shape: they are the leaf's ancestry up to the
        // common ancestor, so selecting them by id from the branch keeps them chronological.
        let abandoned: BTreeSet<&str> = entries.iter().map(SessionEntry::id).collect();
        let selected: Vec<crate::session_manager::SessionEntry> = self
            .store
            .branch_entries()
            .into_iter()
            .filter(|entry| abandoned.contains(entry.id()))
            .collect();

        let options = GenerateBranchSummaryOptions {
            custom_instructions: custom_instructions.map(str::to_owned),
            replace_instructions,
            reserve_tokens: Some(self.settings.branch_summary_settings().reserve_tokens),
            ..GenerateBranchSummaryOptions::default()
        };
        let request = self.request(auth, callbacks, signal);
        let result = generate_branch_summary(
            &selected,
            &options,
            &request,
            self.stream.as_ref(),
            self.sleeper.as_ref(),
            self.clock.as_ref(),
        )
        .await;

        if result.aborted || signal.is_cancelled() {
            return Err(CompactionFailure::aborted());
        }
        if let Some(error) = result.error {
            return Err(CompactionFailure::new(error));
        }
        Ok(BranchSummary {
            summary: result
                .summary
                .unwrap_or_else(|| "No summary generated".to_owned()),
            usage: result.usage,
            read_files: result.read_files.unwrap_or_default(),
            modified_files: result.modified_files.unwrap_or_default(),
        })
    }
}

/// The session's settings in the compaction module's shape.
///
/// The original has one `CompactionSettings`; this port has two, because the session's is read from
/// settings JSON (a `number`) and the ported arithmetic was verified against integers. The settings
/// schema admits only non-negative safe integers, so the narrowing is exact.
fn compaction_settings(settings: SessionCompactionSettings) -> CompactionSettings {
    CompactionSettings {
        enabled: settings.enabled,
        reserve_tokens: settings.reserve_tokens as i64,
        keep_recent_tokens: settings.keep_recent_tokens as i64,
    }
}

/// The auth's headers as the request type's map, with deleted ones already gone.
fn headers_of(headers: Option<&[(String, String)]>) -> Option<ProviderHeaders> {
    let headers = headers?;
    let mut map = ProviderHeaders::new();
    for (name, value) in headers {
        map.insert(name.clone(), Some(value.clone()));
    }
    Some(map)
}

/// The auth's environment values as the request type's map.
fn env_of(env: Option<&[(String, String)]>) -> Option<ProviderEnv> {
    let env = env?;
    let mut map = ProviderEnv::new();
    for (name, value) in env {
        map.insert(name.clone(), value.clone());
    }
    Some(map)
}

/// `model.reasoning && thinkingLevel && thinkingLevel !== "off"`, as a request level.
fn reasoning_of(model: &dpi_ai_core::Model, level: ModelThinkingLevel) -> Option<ThinkingLevel> {
    if model.reasoning {
        thinking_level_option(level)
    } else {
        None
    }
}
