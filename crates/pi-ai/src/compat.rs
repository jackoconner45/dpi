// The compat entry points: `compat.ts`'s `stream`/`streamSimple`/`complete`/`completeSimple`,
// `withEnvApiKey` and `registerFauxProvider`, on top of [`crate::compat_registry`].
//
// The old global API dispatches by `model.api`: it looks the implementation up in the compat
// registry and calls it with the caller's options. Two pieces sit around that lookup:
//
//   * `withEnvApiKey` injects an environment key when the caller supplied none. The ambient
//     `<authenticated>` marker is never injected as a literal key, and an explicit key wins.
//   * A model whose api has no registered implementation reports `No API provider registered for
//     api: <api>`. The original throws it; here it is a terminal error event, because a Rust caller
//     already holds a stream by then.
//
// `registerFauxProvider` registers the scripted provider under a generated api id, so a caller can
// unregister exactly what it added without touching the builtins.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pi_ai_core::context::Context;
use pi_ai_core::stream::{AssistantMessageEventStream, StreamTiming};
use pi_ai_core::transcript::normalize_context;
use pi_ai_core::{AnyModel, JsNumber, Model, SimpleStreamOptions};

use crate::apply_auth::{CallerOptions, ComposedRequest};
use crate::compat_registry;
use crate::env_api_keys::{AMBIENT_AUTH_MARKER, get_env_api_key};
use crate::faux::{FauxCore, FauxProvider, FauxResponseStep, RegisterFauxProviderOptions};
use crate::lazy::ThrownValue;
use crate::lazy_stream::lazy_stream;
use crate::provider_registry::{ProviderStreams, StreamMember};

/// `withEnvApiKey`: inject the provider's environment key unless the caller supplied one.
#[must_use]
pub fn with_env_api_key(model: &Model, mut options: CallerOptions) -> CallerOptions {
    if options
        .api_key
        .as_deref()
        .is_some_and(|key| !key.trim().is_empty())
    {
        return options;
    }
    let api_key = get_env_api_key(model.provider.as_str(), options.env.as_ref());
    if let Some(api_key) = api_key.filter(|key| key != AMBIENT_AUTH_MARKER) {
        options.api_key = Some(api_key);
    }
    options
}

/// The request options the compat entry points hand the registered implementation.
fn composed(model: &Model, options: CallerOptions) -> ComposedRequest {
    ComposedRequest {
        model: AnyModel::Chat(model.clone()),
        api_key: options.api_key,
        headers: options.headers,
        env: options.env,
        identity: options.identity,
        provider_options: options.provider_options,
    }
}

/// `No API provider registered for api: <api>` as a terminal error event.
fn missing_api_stream(model: &Model, api: &str) -> AssistantMessageEventStream {
    let message = compat_registry::no_api_provider_message(api);
    let model = model.clone();
    lazy_stream(
        &model,
        move || async move { Err(ThrownValue::Message(message)) },
        None,
        None,
        now_millis,
    )
}

/// `compat.stream`: dispatch through the api registry, with an env key when none was supplied.
pub fn stream(
    model: &Model,
    context: &Context,
    options: CallerOptions,
) -> AssistantMessageEventStream {
    let transcript = normalize_context(context.clone());
    let model = model.clone();
    let options = with_env_api_key(&model, options);
    let Some(entry) = compat_registry::get_api_provider(model.api.as_str()) else {
        return missing_api_stream(&model, model.api.as_str());
    };
    let composed = composed(&model, options);
    (entry.streams.stream)(&model, &transcript, composed)
}

/// `compat.streamSimple`.
pub fn stream_simple(
    model: &Model,
    context: &Context,
    options: CallerOptions,
) -> AssistantMessageEventStream {
    let transcript = normalize_context(context.clone());
    let model = model.clone();
    let options = with_env_api_key(&model, options);
    let Some(entry) = compat_registry::get_api_provider(model.api.as_str()) else {
        return missing_api_stream(&model, model.api.as_str());
    };
    let composed = composed(&model, options);
    (entry.streams.stream_simple)(&model, &transcript, composed)
}

/// `compat.complete`: `stream(...).result()`.
pub async fn complete(
    model: &Model,
    context: &Context,
    options: CallerOptions,
) -> pi_ai_core::message::AssistantMessage {
    let stream = stream(model, context, options);
    finished_result(&stream, model).await
}

/// `compat.completeSimple`.
pub async fn complete_simple(
    model: &Model,
    context: &Context,
    options: CallerOptions,
) -> pi_ai_core::message::AssistantMessage {
    let stream = stream_simple(model, context, options);
    finished_result(&stream, model).await
}

async fn finished_result(
    stream: &AssistantMessageEventStream,
    model: &Model,
) -> pi_ai_core::message::AssistantMessage {
    crate::stream::collect_events(stream).await;
    stream.result().unwrap_or_else(|| {
        pi_ai_core::message::AssistantMessage::pending(
            model.api.clone(),
            model.provider.clone(),
            model.id.clone(),
            JsNumber::new(now_millis()),
        )
    })
}

/// `FauxProviderRegistration`: what `registerFauxProvider` returns.
pub struct FauxProviderRegistration {
    /// The generated api id the models serve.
    pub api: String,
    /// The scripted catalog.
    pub models: Vec<Model>,
    /// The scripted core, for `setResponses` and the call counters.
    pub core: Arc<FauxCore>,
    source_id: String,
}

impl FauxProviderRegistration {
    /// `getModel`: a catalog model by id.
    #[must_use]
    pub fn get_model(&self, id: &str) -> Option<&Model> {
        self.core.get_model(id)
    }

    /// `setResponses`.
    pub fn set_responses(&self, responses: Vec<FauxResponseStep>) {
        self.core.set_responses(responses);
    }

    /// `appendResponses`.
    pub fn append_responses(&self, responses: Vec<FauxResponseStep>) {
        self.core.append_responses(responses);
    }

    /// `getPendingResponseCount`.
    #[must_use]
    pub fn pending_response_count(&self) -> usize {
        self.core.pending_response_count()
    }

    /// `unregister`.
    pub fn unregister(&self) {
        compat_registry::unregister_api_providers(&self.source_id);
    }
}

/// The cache-retention name, matching the option's wire spelling.
fn cache_retention_name(retention: pi_ai_core::CacheRetention) -> String {
    match retention {
        pi_ai_core::CacheRetention::None => "none",
        pi_ai_core::CacheRetention::Short => "short",
        pi_ai_core::CacheRetention::Long => "long",
    }
    .to_string()
}

/// `registerFauxProvider`: the scripted provider in the compat api registry, under a fresh source id.
pub fn register_faux_provider(options: RegisterFauxProviderOptions) -> FauxProviderRegistration {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let source_id = format!("faux-provider-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let provider = Arc::new(FauxProvider::new(options));
    let core = Arc::clone(&provider.core);
    let api = core.api.clone();

    let full = Arc::clone(&provider);
    let simple = Arc::clone(&provider);
    let stream: StreamMember = Arc::new(move |model, transcript, composed| {
        let options = composed.simple_options();
        faux_stream(&full, model, transcript.messages.clone(), &options)
    });
    let stream_simple: StreamMember = Arc::new(move |model, transcript, composed| {
        let options = composed.simple_options();
        faux_stream(&simple, model, transcript.messages.clone(), &options)
    });
    let streams = Arc::new(ProviderStreams {
        stream,
        stream_simple,
    });
    compat_registry::register_api_provider(&api, streams, Some(source_id.clone()));
    FauxProviderRegistration {
        api,
        models: core.models.clone(),
        core,
        source_id,
    }
}

/// One faux request: the transcript, the session id and the cache retention preference.
fn faux_stream(
    provider: &FauxProvider,
    model: &Model,
    messages: Vec<pi_ai_core::Message>,
    options: &SimpleStreamOptions,
) -> AssistantMessageEventStream {
    provider.stream(
        model,
        messages,
        options.session_id.clone(),
        options.cache_retention.map(cache_retention_name),
        false,
    )
}

/// The wall clock in milliseconds, matching `Date.now()`.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// A stream that is already finished and carried nothing.
#[allow(dead_code)]
fn finished_stream() -> AssistantMessageEventStream {
    let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::frozen());
    sender.end(None);
    stream
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::faux::FauxContent;
    use pi_ai_core::json::JsonValue;

    fn model(provider: &str, api: &str) -> Model {
        let text = format!(
            r#"{{"id":"m","name":"m","api":"{api}","provider":"{provider}",
                "baseUrl":"https://x/v1","input":["text"],"reasoning":false,
                "cost":{{"input":1,"output":2,"cacheRead":0.1,"cacheWrite":0}},
                "contextWindow":8000,"maxTokens":1000}}"#
        );
        serde_json::from_str(&text).expect("model parses")
    }

    fn context() -> Context {
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"hi","timestamp":1}]}"#)
            .expect("context parses")
    }

    #[test]
    fn an_explicit_key_wins_over_the_environment() {
        let mut env = pi_ai_core::ProviderEnv::default();
        env.insert("OPENROUTER_API_KEY", "env-key".to_string());
        let options = with_env_api_key(
            &model("openrouter", "openai-completions"),
            CallerOptions {
                api_key: Some("explicit".to_string()),
                env: Some(env),
                ..Default::default()
            },
        );
        assert_eq!(options.api_key.as_deref(), Some("explicit"));
    }

    #[test]
    fn an_ambient_marker_is_not_injected() {
        let mut env = pi_ai_core::ProviderEnv::default();
        env.insert("AWS_PROFILE", "default".to_string());
        let options = with_env_api_key(
            &model("amazon-bedrock", "bedrock-converse-stream"),
            CallerOptions {
                env: Some(env),
                ..Default::default()
            },
        );
        assert!(options.api_key.is_none());
    }

    /// The compat registry is process-global, so a test that clears or registers in it must not
    /// overlap another one: `clear_for_test` in one test emptied the faux provider another had just
    /// registered, and the suite failed only when the two ran on different threads.
    fn registry_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[tokio::test]
    async fn an_unregistered_api_reports_its_name() {
        let _guard = registry_lock();
        compat_registry::clear_for_test();
        let stream = stream(&model("p", "nope"), &context(), CallerOptions::default());
        let events = crate::stream::collect_events(&stream).await;
        assert!(matches!(
            events.last(),
            Some(pi_ai_core::AssistantMessageEvent::Error { .. })
        ));
        let result = stream.result().expect("a result");
        assert_eq!(
            result.error_message.as_deref(),
            Some("No API provider registered for api: nope")
        );
    }

    #[tokio::test]
    async fn the_faux_provider_serves_its_queued_response_and_unregisters() {
        let _guard = registry_lock();
        compat_registry::clear_for_test();
        let registration = register_faux_provider(RegisterFauxProviderOptions::default());
        let faux_model = registration.models[0].clone();
        registration.set_responses(vec![crate::faux::fixed_response(
            crate::faux::faux_assistant_message(
                FauxContent::Text("scripted".to_string()),
                Default::default(),
            ),
        )]);
        let message = complete(&faux_model, &context(), CallerOptions::default()).await;
        assert_eq!(message.content.len(), 1);
        assert_eq!(registration.pending_response_count(), 0);
        registration.unregister();
        assert!(compat_registry::get_api_provider(&registration.api).is_none());
        let _ = JsonValue::Null;
    }
}
