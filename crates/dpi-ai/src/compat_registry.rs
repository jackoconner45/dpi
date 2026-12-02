// The compat api-provider registry: the `registerApiProvider` half of `compat.ts`.
//
// The old global dpi-ai API dispatches by api id: `stream(model, ...)` looks up the implementation
// registered for `model.api`. That registry is global because the original's is module-global: a map
// from api id to its stream functions, plus the `sourceId` that lets a test (`registerFauxProvider`)
// or an extension unregister exactly what it added without touching the builtins.
//
// Measured from the original:
//
//   * A stream called with a model whose api does not match the registered one throws
//     `Mismatched api: <model.api> expected <api>`. Here the refusal is a terminal error event
//     rather than a throw, because a Rust caller holding a stream cannot catch a construction-time
//     throw; the message is verbatim.
//   * `registerBuiltInApiProviders` does not clobber an existing entry: compat may load after a test
//     or an extension has already registered an override for a builtin api id.
//   * `resetApiProviders` clears everything and re-registers the builtins.
//
// The builtin set mirrors the original's `BUILTIN_APIS`: the ten chat apis, built from the same
// bridges `providers_all` uses. Every one of the ten has an implementation here, so
// `register_builtin_api_providers` installs all of them and `missing_builtin_api_ids` is empty.

use std::sync::{Arc, Mutex, OnceLock};

use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::{Model, TranscriptContext};

use crate::lazy_stream::lazy_stream;
use crate::provider_bridges::RequestParts;
use crate::provider_registry::ProviderStreams;

/// One registered api implementation, as `getApiProvider` returns it.
#[derive(Clone)]
pub struct ApiProviderEntry {
    /// The api id it serves.
    pub api: String,
    /// `stream`.
    pub streams: Arc<ProviderStreams>,
    /// Who registered it; absent for builtins.
    pub source_id: Option<String>,
}

impl std::fmt::Debug for ApiProviderEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiProviderEntry")
            .field("api", &self.api)
            .field("source_id", &self.source_id)
            .finish_non_exhaustive()
    }
}

fn registry() -> &'static Mutex<Vec<ApiProviderEntry>> {
    static REGISTRY: OnceLock<Mutex<Vec<ApiProviderEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

/// `Mismatched api: ... expected ...`, the refusal a mismatched call reports.
#[must_use]
pub fn mismatched_api_message(model_api: &str, expected: &str) -> String {
    format!("Mismatched api: {model_api} expected {expected}")
}

/// `registerApiProvider`: store the implementation for an api id, replacing any previous entry.
///
/// The stored implementation checks `model.api` first, mirroring the original's `wrapStream` guard.
pub fn register_api_provider(api: &str, streams: Arc<ProviderStreams>, source_id: Option<String>) {
    let wrapped = wrap_api(api, streams);
    let mut guard = registry()
        .lock()
        .expect("api provider registry is never poisoned");
    if let Some(existing) = guard.iter_mut().find(|entry| entry.api == api) {
        *existing = ApiProviderEntry {
            api: api.to_string(),
            streams: wrapped,
            source_id,
        };
        return;
    }
    guard.push(ApiProviderEntry {
        api: api.to_string(),
        streams: wrapped,
        source_id,
    });
}

fn wrap_api(api: &str, streams: Arc<ProviderStreams>) -> Arc<ProviderStreams> {
    let expected = api.to_string();
    let full = Arc::clone(&streams);
    let simple = Arc::clone(&streams);
    let check = move |model: &Model| {
        if model.api.as_str() != expected {
            Some(mismatched_api_message(model.api.as_str(), &expected))
        } else {
            None
        }
    };
    let check_full = check.clone();
    let stream: crate::provider_registry::StreamMember =
        Arc::new(move |model, context, composed| {
            if let Some(message) = check_full(model) {
                return mismatch_stream(model, context, message);
            }
            (full.stream)(model, context, composed)
        });
    let check_simple = check;
    let stream_simple: crate::provider_registry::StreamMember =
        Arc::new(move |model, context, composed| {
            if let Some(message) = check_simple(model) {
                return mismatch_stream(model, context, message);
            }
            (simple.stream_simple)(model, context, composed)
        });
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

fn mismatch_stream(
    model: &Model,
    _context: &TranscriptContext,
    message: String,
) -> AssistantMessageEventStream {
    mismatch_stream_for(model, message)
}

/// The terminal-error stream for a dispatch refusal, shared with the legacy aliases.
pub fn mismatch_stream_for(model: &Model, message: String) -> AssistantMessageEventStream {
    let model = model.clone();
    lazy_stream(
        &model,
        move || async move { Err(crate::lazy::ThrownValue::Message(message)) },
        None,
        None,
        now_millis,
    )
}

/// `getApiProvider`.
#[must_use]
pub fn get_api_provider(api: &str) -> Option<ApiProviderEntry> {
    registry()
        .lock()
        .expect("api provider registry is never poisoned")
        .iter()
        .find(|entry| entry.api == api)
        .cloned()
}

/// `getApiProviders`, in registration order.
#[must_use]
pub fn get_api_providers() -> Vec<ApiProviderEntry> {
    registry()
        .lock()
        .expect("api provider registry is never poisoned")
        .clone()
}

/// `unregisterApiProviders`: drop every entry registered under this source id.
pub fn unregister_api_providers(source_id: &str) {
    registry()
        .lock()
        .expect("api provider registry is never poisoned")
        .retain(|entry| entry.source_id.as_deref() != Some(source_id));
}

/// Clear the whole registry, including builtins.
///
/// Test-only in the original it is private; the legacy-alias tests need the empty-registry case.
pub fn clear_for_test() {
    clear_api_providers();
}

/// Clear the whole registry, including builtins.
///
/// Test-only in the original it is private; the legacy-alias tests need the empty-registry case.
pub fn clear_api_providers() {
    registry()
        .lock()
        .expect("api provider registry is never poisoned")
        .clear();
}

/// The ten builtin api ids of the original's `BUILTIN_APIS`, in order.
#[must_use]
pub fn builtin_api_ids() -> Vec<&'static str> {
    vec![
        "anthropic-messages",
        "openai-completions",
        "openai-responses",
        "openai-codex-responses",
        "azure-openai-responses",
        "google-generative-ai",
        "google-vertex",
        "mistral-conversations",
        "bedrock-converse-stream",
        "pi-messages",
    ]
}

/// `registerBuiltInApiProviders`: install the builtin implementations without clobbering an
/// existing entry. Returns the ids actually installed.
///
/// Bedrock, Codex and pi-messages have no `RequestParts` bridge in this crate, so they are skipped
/// and reported as missing rather than silently dropped: the caller sees the gap.
pub fn register_builtin_api_providers(parts: Arc<RequestParts>) -> Vec<String> {
    let mut installed = Vec::new();
    let mut install = |api: &str, streams: Arc<ProviderStreams>| {
        if get_api_provider(api).is_none() {
            register_api_provider(api, streams, None);
            installed.push(api.to_string());
        }
    };
    install(
        "anthropic-messages",
        crate::provider_bridges::anthropic_streams(Arc::clone(&parts)),
    );
    install(
        "openai-completions",
        crate::openai_completions_provider::openai_completions_streams(Arc::new(
            crate::openai_completions_provider::AdapterContext {
                http: Arc::clone(&parts.http),
                clock: parts.clock.clone(),
                hooks: parts.hooks.clone(),
                runtime: parts.runtime.clone(),
            },
        )),
    );
    install(
        "openai-responses",
        crate::provider_bridges::openai_responses_streams(Arc::clone(&parts)),
    );
    install(
        "azure-openai-responses",
        crate::provider_bridges::azure_openai_responses_streams(Arc::clone(&parts)),
    );
    install(
        "google-generative-ai",
        crate::provider_bridges::google_generative_ai_streams(Arc::clone(&parts)),
    );
    install(
        "google-vertex",
        crate::provider_bridges::google_vertex_streams(Arc::clone(&parts)),
    );
    install(
        "mistral-conversations",
        crate::provider_bridges::mistral_streams(Arc::clone(&parts)),
    );
    install(
        "openai-codex-responses",
        crate::codex::codex_streams(Arc::clone(&parts)),
    );
    install(
        "bedrock-converse-stream",
        crate::bedrock::bedrock_streams(Arc::clone(&parts)),
    );
    install(
        "pi-messages",
        crate::provider_bridges::dpi_messages_streams(Arc::clone(&parts)),
    );
    installed
}

/// The builtin api ids `register_builtin_api_providers` cannot install yet.
///
/// Every builtin wire now has a bridge, so this answers nothing. It stays as the one place that says
/// so: a wire added to `dpi-ai` without a bridge belongs here, where a caller can report it, rather
/// than being discovered as a runtime refusal.
#[must_use]
pub fn missing_builtin_api_ids() -> Vec<&'static str> {
    Vec::new()
}

/// `resetApiProviders`: clear everything and re-install the builtins.
pub fn reset_api_providers(parts: Arc<RequestParts>) -> Vec<String> {
    registry()
        .lock()
        .expect("api provider registry is never poisoned")
        .clear();
    register_builtin_api_providers(parts)
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// Dispatch `stream` through the registry: `No API provider registered for api: <api>` when absent.
#[must_use]
pub fn no_api_provider_message(api: &str) -> String {
    format!("No API provider registered for api: {api}")
}

/// The one lock every test that clears or registers in this process-global registry takes.
///
/// `compat.rs`'s tests share it: a module-local mutex in each module serialises that module's tests
/// against themselves and not against the other module's `clear`, which is how a `clear` in
/// `compat_registry`'s tests erased the faux provider `compat`'s test had just registered.
#[cfg(test)]
pub(crate) fn test_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::OnceLock;

    fn empty_streams() -> Arc<ProviderStreams> {
        let member: crate::provider_registry::StreamMember = Arc::new(|_, _, _| {
            let (sender, stream) =
                AssistantMessageEventStream::new(dpi_ai_core::stream::StreamTiming::frozen());
            sender.end(None);
            stream
        });
        Arc::new(ProviderStreams {
            stream: Arc::clone(&member),
            stream_simple: member,
        })
    }

    fn model(api: &str) -> Model {
        let text = format!(
            r#"{{"id":"m","name":"m","api":"{api}","provider":"p","baseUrl":"https://x/v1",
                "input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        serde_json::from_str(&text).expect("model parses")
    }

    #[test]
    fn registration_round_trips_and_unregister_removes_by_source() {
        let _guard = test_lock().lock().expect("test lock is never poisoned");
        clear_api_providers();
        register_api_provider(
            "anthropic-messages",
            empty_streams(),
            Some("test".to_string()),
        );
        assert!(get_api_provider("anthropic-messages").is_some());
        assert_eq!(get_api_providers().len(), 1);
        unregister_api_providers("other");
        assert!(get_api_provider("anthropic-messages").is_some());
        unregister_api_providers("test");
        assert!(get_api_provider("anthropic-messages").is_none());
        clear_api_providers();
    }

    #[tokio::test]
    async fn a_mismatched_model_gets_a_terminal_error_event() {
        let _guard = test_lock().lock().expect("test lock is never poisoned");
        clear_api_providers();
        register_api_provider("openai-responses", empty_streams(), None);
        let entry = get_api_provider("openai-responses").expect("registered");
        let model = model("anthropic-messages");
        let context = dpi_ai_core::TranscriptContext {
            messages: Vec::new(),
            extra: Default::default(),
        };
        let composed = crate::apply_auth::ComposedRequest {
            model: dpi_ai_core::AnyModel::Chat(model.clone()),
            api_key: None,
            headers: None,
            env: None,
            identity: None,
            provider_options: None,
        };
        let stream = (entry.streams.stream)(&model, &context, composed);
        let mut message = None;
        for _ in 0..1000 {
            if let Some(result) = stream.result() {
                message = Some(result);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let message = message.expect("terminal");
        assert_eq!(
            message.error_message.as_deref(),
            Some("Mismatched api: anthropic-messages expected openai-responses")
        );
        clear_api_providers();
    }
}
