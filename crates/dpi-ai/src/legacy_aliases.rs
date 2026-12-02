// Deprecated per-api stream aliases: `legacy-api-aliases.ts`.
//
// The old global API exported one `streamX`/`streamSimpleX` pair per chat api. Each is a thin
// lookup through the compat registry: resolve the implementation registered for the api id and
// dispatch, or report `No API provider registered for api: <api>` as a terminal error event.
//
// Every alias is deprecated in the original ("Use `stream` from ... or `xxxApi().stream`"), and
// they are here for the same reason: existing callers keep compiling while they migrate.

use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::{Model, TranscriptContext};

use crate::apply_auth::ComposedRequest;
use crate::compat_registry::{get_api_provider, no_api_provider_message};

/// `streamAnthropic` / `streamSimpleAnthropic`.
pub fn stream_anthropic(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("anthropic-messages", model, context, composed, simple)
}

/// `streamAzureOpenAIResponses` / `streamSimpleAzureOpenAIResponses`.
pub fn stream_azure_openai_responses(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("azure-openai-responses", model, context, composed, simple)
}

/// `streamGoogle` / `streamSimpleGoogle`.
pub fn stream_google(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("google-generative-ai", model, context, composed, simple)
}

/// `streamGoogleVertex` / `streamSimpleGoogleVertex`.
pub fn stream_google_vertex(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("google-vertex", model, context, composed, simple)
}

/// `streamMistral` / `streamSimpleMistral`.
pub fn stream_mistral(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("mistral-conversations", model, context, composed, simple)
}

/// `streamOpenAICodexResponses` / `streamSimpleOpenAICodexResponses`.
pub fn stream_openai_codex_responses(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("openai-codex-responses", model, context, composed, simple)
}

/// `streamOpenAICompletions` / `streamSimpleOpenAICompletions`.
pub fn stream_openai_completions(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("openai-completions", model, context, composed, simple)
}

/// `streamOpenAIResponses` / `streamSimpleOpenAIResponses`.
pub fn stream_openai_responses(
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    dispatch("openai-responses", model, context, composed, simple)
}

fn dispatch(
    api: &str,
    model: &Model,
    context: &TranscriptContext,
    composed: ComposedRequest,
    simple: bool,
) -> AssistantMessageEventStream {
    let Some(entry) = get_api_provider(api) else {
        return missing(model, context, no_api_provider_message(api));
    };
    let member = if simple {
        std::sync::Arc::clone(&entry.streams.stream_simple)
    } else {
        std::sync::Arc::clone(&entry.streams.stream)
    };
    member(model, context, composed)
}

fn missing(
    model: &Model,
    context: &TranscriptContext,
    message: String,
) -> AssistantMessageEventStream {
    let _ = context;
    crate::compat_registry::mismatch_stream_for(model, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_unregistered_api_reports_no_provider() {
        // A unique api id no other test registers, so no clearing is needed.
        let text = r#"{"id":"m","name":"m","api":"legacy-unregistered-api","provider":"p","baseUrl":"https://x/v1",
            "input":["text"],"reasoning":false,
            "cost":{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0},
            "contextWindow":8000,"maxTokens":1000}"#;
        let model: Model = serde_json::from_str(text).expect("model parses");
        let context = TranscriptContext {
            messages: Vec::new(),
            extra: Default::default(),
        };
        let composed = ComposedRequest {
            model: dpi_ai_core::AnyModel::Chat(model.clone()),
            api_key: None,
            headers: None,
            env: None,
            identity: None,
            provider_options: None,
        };
        // Dispatch through a unique api id no other test registers, so the outcome does not
        // depend on what the registry holds.
        let stream = dispatch("legacy-unregistered-api", &model, &context, composed, false);
        let mut message = None;
        for _ in 0..1000 {
            if let Some(result) = stream.result() {
                message = Some(result);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert_eq!(
            message.expect("terminal").error_message.as_deref(),
            Some("No API provider registered for api: legacy-unregistered-api")
        );
    }
}
