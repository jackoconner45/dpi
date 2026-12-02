// The one model call a summary is made of: the request, the retry policy, and the answer.
// `core/compaction/compaction.ts`'s `createSummarizationOptions`, `completeSummarization` and
// `generateSummaryWithUsage` (plus its turn-prefix twin).
//
// Three layers sit around a single provider request, and each exists for a reason:
//
//   * **The request is a request of its own.** The context is the summarization system prompt plus
//     one user message carrying the transcript, built by [`build_summarization_context`]; the
//     session's prompt and tools are not in it, because a model given the coding prompt answers the
//     conversation instead of summarizing it.
//   * **The call retries, but only on a retryable failure.** `retryAssistantCall` restarts a dropped
//     stream under `settings.retry`, the same budget an agent turn uses; a deterministic error and a
//     cancellation end it at once. `cacheRetention: "none"` keeps a one-off summary from writing a
//     prompt cache, and a fresh routing id is used when the caller has none.
//   * **The answer is checked before it becomes a checkpoint.** An error stop fails the summary, and
//     so does a `length` stop - the text is a fragment the provider cut off - and a response that
//     tried to call a tool, which is not a summary at all.
//
// ## What the transport cannot do here
//
// The original hands an `AbortSignal` to the provider, so a stream stops mid-flight. This crate's
// transport carries no per-request signal: the token is checked before an attempt and again when the
// stream has drained, and a cancellation that lands during the stream is observed at its end. The
// outcome is the same - an aborted response the caller maps to a cancellation - but the request is
// not cut short.

use dpi_agent::{AgentMessage, StreamFn};
use dpi_ai::assistant_retry::{RetryCallbacks, RetryPolicy, retry_assistant_call};
use dpi_ai::retry::Sleeper;
use dpi_ai_core::text::{ContentBlock, content_text};
use dpi_ai_core::{
    AssistantMessage, AssistantMessageEventStream, CacheRetention, CancelToken, JsNumber, Model,
    ProviderEnv, ProviderHeaders, SimpleStreamOptions, ThinkingLevel, TranscriptContext, Usage,
};

use crate::core::compaction::compaction::{
    build_summarization_context, get_summarization_failure, summarization_prompt_text,
    turn_prefix_prompt_text,
};

/// Everything a summarization request needs besides the prompt: `SummarizationRequest` in the
/// original, which spreads it into `SimpleStreamOptions`.
#[derive(Clone)]
pub struct SummarizationRequest<'a> {
    /// The model to summarize with, already routed.
    pub model: &'a Model,
    /// The API key the routed auth resolved, when it resolved one.
    pub api_key: Option<String>,
    /// Extra request headers.
    pub headers: Option<ProviderHeaders>,
    /// Provider-scoped environment values.
    pub env: Option<ProviderEnv>,
    /// The reasoning level, already gated on the model's `reasoning` flag.
    pub reasoning: Option<ThinkingLevel>,
    /// A routing id to reuse. `None` asks for a fresh one.
    pub session_id: Option<String>,
    /// Cancels the call between attempts and after a stream drains.
    pub signal: &'a CancelToken,
    /// The retry policy, `settings.retry`.
    pub retry: Option<RetryPolicy>,
    /// The retry observer, when the caller reports retries as events.
    pub callbacks: Option<&'a dyn RetryCallbacks>,
}

impl SummarizationRequest<'_> {
    /// `createSummarizationOptions` plus `completeSummarization`'s two overrides.
    fn options(&self) -> SimpleStreamOptions {
        SimpleStreamOptions {
            api_key: self.api_key.clone(),
            headers: self.headers.clone(),
            env: self.env.clone(),
            reasoning: self.reasoning,
            cache_retention: Some(CacheRetention::None),
            session_id: Some(self.session_id.clone().unwrap_or_else(fresh_session_id)),
            ..SimpleStreamOptions::default()
        }
    }
}

/// A routing id for a call that has none: `uuidv7()`, or nothing when the clock refuses.
///
/// The original always produces one. This port's generator can report a clock before the epoch, and
/// a request without a routing id is still a valid request, so the failure is not surfaced as one.
fn fresh_session_id() -> String {
    dpi_ai::uuid::uuidv7().unwrap_or_default()
}

/// `completeSummarization`: one summarization request, retried under the caller's policy.
///
/// The transport cannot fail - a provider error is encoded in the returned message - so the result
/// is a message in every case, including a stream that ended without one, which is reported as an
/// error message rather than an absent answer.
pub async fn complete_summarization(
    stream: &dyn StreamFn,
    context: TranscriptContext,
    request: &SummarizationRequest<'_>,
    sleeper: &dyn Sleeper,
) -> AssistantMessage {
    let options = request.options();
    let produced = retry_assistant_call(
        || {
            let options = options.clone();
            let context = context.clone();
            async move {
                let stream = stream.stream(request.model, context, options).await;
                Ok::<AssistantMessage, std::convert::Infallible>(drain(&stream).await)
            }
        },
        request.retry.as_ref(),
        Some(request.signal),
        request.callbacks,
        sleeper,
    )
    .await;
    produced.unwrap_or_else(|never| match never {})
}

/// Waits for a stream to end and returns its message.
///
/// The stream is filled by the transport's own task, and it can only be read synchronously, so the
/// wait is a yield loop - the same one `dpi-agent`'s loop uses to consume a provider stream.
async fn drain(stream: &AssistantMessageEventStream) -> AssistantMessage {
    loop {
        if stream.is_finished() {
            return stream.result().unwrap_or_else(empty_response);
        }
        tokio::task::yield_now().await;
    }
}

/// The message a stream that produced nothing is reported as.
///
/// A stream always ends with a message in practice; when it does not, an `error` message with a text
/// is what the caller's failure mapping can report, which is better than a panic inside a
/// compaction.
fn empty_response() -> AssistantMessage {
    let mut message = AssistantMessage::pending(
        dpi_ai_core::Api::from("unknown"),
        dpi_ai_core::ProviderId::from("unknown"),
        "unknown",
        JsNumber::new(0.0),
    );
    message.stop_reason = dpi_ai_core::StopReason::Error;
    message.error_message = Some("the provider returned no message".to_owned());
    message
}

/// What one summary request produced: the text and the usage it cost.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedSummary {
    /// The summary text, as the model wrote it.
    pub text: String,
    /// The request's usage.
    pub usage: Option<Usage>,
}

/// `generateSummaryWithUsage`: the history summary, checked before it can be persisted.
///
/// # Errors
///
/// The text of the failure: an error stop, a length stop, or a response that called a tool.
pub async fn generate_summary(
    current_messages: &[AgentMessage],
    previous_summary: Option<&str>,
    custom_instructions: Option<&str>,
    request: &SummarizationRequest<'_>,
    stream: &dyn StreamFn,
    sleeper: &dyn Sleeper,
    now_ms: f64,
) -> Result<GeneratedSummary, String> {
    let prompt = summarization_prompt_text(current_messages, previous_summary, custom_instructions);
    generate_from_prompt(&prompt, "Summarization", request, stream, sleeper, now_ms).await
}

/// `generateTurnPrefixSummary`: the summary of the part of a turn before the cut.
///
/// # Errors
///
/// As [`generate_summary`], with the turn prefix's own label.
pub async fn generate_turn_prefix_summary(
    messages: &[AgentMessage],
    custom_instructions: Option<&str>,
    request: &SummarizationRequest<'_>,
    stream: &dyn StreamFn,
    sleeper: &dyn Sleeper,
    now_ms: f64,
) -> Result<GeneratedSummary, String> {
    let prompt = turn_prefix_prompt_text(messages, custom_instructions);
    generate_from_prompt(
        &prompt,
        "Turn prefix summarization",
        request,
        stream,
        sleeper,
        now_ms,
    )
    .await
}

/// One request from a ready prompt, with the original's three refusals.
async fn generate_from_prompt(
    prompt: &str,
    label: &str,
    request: &SummarizationRequest<'_>,
    stream: &dyn StreamFn,
    sleeper: &dyn Sleeper,
    now_ms: f64,
) -> Result<GeneratedSummary, String> {
    let response = complete_summarization(
        stream,
        build_summarization_context(prompt, now_ms),
        request,
        sleeper,
    )
    .await;
    if let Some(failure) = get_summarization_failure(&response, label) {
        return Err(failure);
    }
    if response
        .content
        .iter()
        .any(|block| matches!(block, dpi_ai_core::content::AssistantContent::ToolCall(_)))
    {
        return Err(format!("{label} attempted to call a tool"));
    }
    Ok(GeneratedSummary {
        text: assistant_text(&response),
        usage: Some(response.usage.clone()),
    })
}

/// `contentText(response.content)`: the assistant's text blocks, joined with a newline.
fn assistant_text(response: &AssistantMessage) -> String {
    let blocks: Vec<ContentBlock> = response
        .content
        .iter()
        .map(|block| match block {
            dpi_ai_core::content::AssistantContent::Text(text) => {
                ContentBlock::Text(text.text.clone())
            }
            _ => ContentBlock::Other,
        })
        .collect();
    content_text(&blocks)
}
