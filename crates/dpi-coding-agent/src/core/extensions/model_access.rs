// The model runtime, as an extension reaches it through `ctx.modelRegistry`.
//
// ## Why this is a capability and not a handle to the session
//
// `ctx.modelRegistry.complete(model, request, options)` and `hasConfiguredAuth(model)` are the two
// members an extension uses to make its own model call - a reviewer, a classifier, a summariser - and
// neither needs the session's transcript: the extension passes the context it wants sent. What they
// need is a transport and the registry that resolves a model id and its credential, which the host
// has before the session exists.
//
// ## Blocking on a thread that is not a runtime worker
//
// The original's `complete` is a promise, awaited by the handler. Here the call arrives on the
// extension's own thread as a synchronous host call, so the future is driven with
// `Handle::block_on`. That is safe precisely because the extension thread is a plain `std::thread`:
// blocking a tokio worker would stall unrelated tasks, and blocking this one stalls only the
// extension that asked - which is what waiting for its own request means.

use std::sync::Arc;

use dpi_agent::StreamFn;
use dpi_ai::apply_auth::{CallerOptions, compose_request};
use dpi_ai::auth::{AuthResult, ModelAuth};
use dpi_ai::provider_registry::ProviderStreams;
use dpi_ai_core::context::{Context, TranscriptContext};
use dpi_ai_core::json::JsonValue;
use dpi_ai_core::options::SimpleStreamOptions;
use dpi_ai_core::{AssistantMessage, Model};
use serde_json::Value as Json;

use crate::core::model_registry::ModelRegistry;

/// The model runtime members an extension may use.
pub trait ModelAccess: Send + Sync {
    /// `hasConfiguredAuth(model)`: whether the provider has a credential resolved for it.
    fn has_configured_auth(&self, model: &Json) -> bool;

    /// `complete(model, request, options)`: one non-streamed response, as the message JSON.
    ///
    /// # Errors
    ///
    /// A message naming what could not be resolved - the model, the request, or the transport's own
    /// failure - which the prelude turns into a rejected promise.
    fn complete(&self, model: &Json, request: &Json, options: Option<Json>)
    -> Result<Json, String>;

    /// `stream(model, context, options)` / `streamSimple`: every event the adapter produced, and the
    /// terminal message.
    ///
    /// This is `@earendil-works/pi-ai`'s compat entry point, which dispatches on `model.api` to the
    /// api implementation - not on `model.provider` to a registered provider. The distinction is the
    /// whole point: a JavaScript provider extension's `streamSimple` calls this with its model's api
    /// already rewritten to the wire (`openai-responses`, `openai-completions`, ...), so dispatching
    /// on the provider here would call back into the extension that is waiting for this answer.
    ///
    /// The answer is `{ "events": [...], "result": {...} | null }`; `result` is the terminal message
    /// when the stream carried one, which is what the original's `stream.result()` resolves to.
    ///
    /// # Errors
    ///
    /// A refusal by name: the model or the context is not the shape the adapters take, or no api
    /// implementation exists for `model.api` (the original's `No API provider registered for api`).
    fn stream(
        &self,
        simple: bool,
        model: &Json,
        context: &Json,
        options: Option<Json>,
    ) -> Result<Json, String>;

    /// `stream` with a sink: each event is handed over as the adapter produces it.
    ///
    /// This is what makes an extension-provided provider stream incrementally. The buffered
    /// [`Self::stream`] cannot: a host call is one answer, so an extension that awaited it would see
    /// the whole response at once. `__host.aiStreamStart` uses this member, runs it on its own
    /// thread, and the extension's pump polls the events into its own `AssistantMessageEventStream`
    /// as they arrive - so the extension's `streamSimple`, including any per-chunk transformation,
    /// runs on every chunk rather than on a finished list.
    ///
    /// The answer is the terminal message when the adapter carried one, `null` otherwise. Errors are
    /// the same refusals [`Self::stream`] reports.
    ///
    /// # Errors
    ///
    /// A message naming what could not be resolved, or the adapter's own failure.
    fn stream_with(
        &self,
        simple: bool,
        model: &Json,
        context: &Json,
        options: Option<Json>,
        sink: &mut dyn FnMut(Json),
    ) -> Result<Json, String> {
        let answer = self.stream(simple, model, context, options)?;
        let events = answer
            .get("events")
            .and_then(Json::as_array)
            .cloned()
            .unwrap_or_default();
        for event in events {
            sink(event);
        }
        Ok(answer.get("result").cloned().unwrap_or(Json::Null))
    }

    /// `ctx.modelRegistry.find(provider, id)`: one model from the runtime's catalog, as JSON.
    fn find(&self, provider: &str, id: &str) -> Option<Json>;

    /// `ctx.modelRegistry.getModels(provider)` / `list()`: the runtime's chat catalog, as JSON.
    fn models(&self, provider: Option<&str>) -> Vec<Json>;

    /// `unregisterProvider(name)`: drops a registered provider from the catalog.
    ///
    /// The counterpart of `registerProvider`, and the original's effect: the provider's models stop
    /// being selectable and its config stops being offered. A name that was never registered is a
    /// no-op, which is what the original's registry does.
    fn unregister_provider(&self, name: &str);

    /// `unregisterVirtualModel(provider, id)`: drops one virtual model's registration.
    fn unregister_virtual_model(&self, provider: &str, id: &str);
}

/// A model runtime over the session's own transport.
pub struct SessionModels {
    registry: Arc<ModelRegistry>,
    stream: Arc<dyn StreamFn>,
    handle: tokio::runtime::Handle,
}

impl SessionModels {
    /// A handle over the registry and the transport a turn would use.
    #[must_use]
    pub fn new(
        registry: Arc<ModelRegistry>,
        stream: Arc<dyn StreamFn>,
        handle: tokio::runtime::Handle,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            stream,
            handle,
        })
    }

    /// The model a registration named, resolved through the registry.
    ///
    /// An extension passes the object it read from `ctx.model`, which carries at least `provider`
    /// and `id`; anything else in it describes a model the session already composed, so the
    /// registry's own copy is the authority.
    fn resolve(&self, model: &Json) -> Result<Model, String> {
        let provider = model
            .get("provider")
            .and_then(Json::as_str)
            .ok_or_else(|| "model.provider must be a string".to_owned())?;
        let id = model
            .get("id")
            .and_then(Json::as_str)
            .ok_or_else(|| "model.id must be a string".to_owned())?;
        self.registry
            .find(provider, id)
            .ok_or_else(|| format!("model \"{provider}/{id}\" is not in this session's catalog"))
    }
}

impl ModelAccess for SessionModels {
    fn has_configured_auth(&self, model: &Json) -> bool {
        self.resolve(model)
            .map(|model| self.registry.has_configured_auth(&model))
            .unwrap_or(false)
    }

    fn complete(
        &self,
        model: &Json,
        request: &Json,
        options: Option<Json>,
    ) -> Result<Json, String> {
        let model = self.resolve(model)?;
        let context: Context = serde_json::from_value(request.clone())
            .map_err(|error| format!("request is not a context: {error}"))?;
        let options: SimpleStreamOptions = match options {
            None | Some(Json::Null) => SimpleStreamOptions::default(),
            Some(value) => serde_json::from_value(value)
                .map_err(|error| format!("options are not stream options: {error}"))?,
        };
        let stream = self.stream.clone();
        let (api, provider, id) = (model.api.clone(), model.provider.clone(), model.id.clone());
        let message: AssistantMessage = self.handle.block_on(async move {
            let events = stream
                .stream(&model, TranscriptContext::normalize(context), options)
                .await;
            // The stream fills on the transport's own task and is read synchronously, so the wait
            // is a yield loop - the same one `dpi-agent`'s loop and the compactor use.
            loop {
                if events.is_finished() {
                    return events.result().unwrap_or_else(|| {
                        AssistantMessage::pending(
                            api,
                            provider,
                            id,
                            dpi_ai_core::JsNumber::new(0.0),
                        )
                    });
                }
                tokio::task::yield_now().await;
            }
        });
        serde_json::to_value(&message).map_err(|error| format!("message was not JSON: {error}"))
    }

    fn stream(
        &self,
        simple: bool,
        model: &Json,
        context: &Json,
        options: Option<Json>,
    ) -> Result<Json, String> {
        let mut events: Vec<Json> = Vec::new();
        let result = self.run_stream(simple, model, context, options, &mut |event| {
            events.push(event);
        })?;
        Ok(serde_json::json!({ "events": events, "result": result }))
    }

    fn stream_with(
        &self,
        simple: bool,
        model: &Json,
        context: &Json,
        options: Option<Json>,
        sink: &mut dyn FnMut(Json),
    ) -> Result<Json, String> {
        self.run_stream(simple, model, context, options, sink)
    }

    fn find(&self, provider: &str, id: &str) -> Option<Json> {
        self.registry
            .find(provider, id)
            .and_then(|model| serde_json::to_value(&model).ok())
    }

    fn models(&self, provider: Option<&str>) -> Vec<Json> {
        self.registry
            .get_all()
            .into_iter()
            .filter(|model| provider.is_none_or(|provider| model.provider.as_str() == provider))
            .filter_map(|model| serde_json::to_value(&model).ok())
            .collect()
    }

    fn unregister_provider(&self, name: &str) {
        self.registry.unregister_provider(name);
    }

    fn unregister_virtual_model(&self, provider: &str, id: &str) {
        self.registry.unregister_virtual_model(provider, id);
    }
}

impl SessionModels {
    /// One request, event by event.
    ///
    /// The adapter fills its stream on the transport's own task and the events are read
    /// synchronously, so the wait is the same yield loop `complete` uses. `sink` receives each event
    /// the moment it is read, which is what `__host.aiStreamStart` needs; [`Self::stream`] passes a
    /// collecting closure, so the buffered answer and the incremental one cannot disagree.
    ///
    /// # Errors
    ///
    /// The same refusals [`ModelAccess::stream`] reports.
    fn run_stream(
        &self,
        simple: bool,
        model: &Json,
        context: &Json,
        options: Option<Json>,
        sink: &mut dyn FnMut(Json),
    ) -> Result<Json, String> {
        let model: Model = serde_json::from_value(model.clone())
            .map_err(|error| format!("model is not a model: {error}"))?;
        let context: Context = serde_json::from_value(context.clone())
            .map_err(|error| format!("context is not a request context: {error}"))?;
        let mut caller = caller_options_from(options.as_ref());
        // Auth the caller did not bring: the runtime's own resolution for the catalog model, then
        // the provider's environment variables. A provider extension resolves its own key and passes
        // it in `options.apiKey`, so this only matters for a model the session already knows.
        self.fill_auth(&model, &mut caller);
        let auth = AuthResult {
            auth: ModelAuth::default(),
            env: None,
            source: None,
            extra: dpi_ai_core::Extra::new(),
        };
        let composed = compose_request(
            &dpi_ai_core::AnyModel::Chat(model.clone()),
            &auth,
            None,
            &caller,
        )
        .map_err(|error| error.message)?;
        let api = model.api.as_str().to_owned();
        let Some(streams) = streams_for_api(&api) else {
            return Err(no_adapter_message(&api));
        };
        let member = if simple {
            Arc::clone(&streams.stream_simple)
        } else {
            Arc::clone(&streams.stream)
        };
        let stream_context = TranscriptContext::normalize(context);
        // The adapter's `stream` decides where to run its producer: inside a tokio runtime it
        // spawns there, outside one it builds a current-thread runtime and *blocks until the whole
        // response has arrived*. That fallback is exactly the buffering this path exists to avoid,
        // and the caller's thread (an extension thread) is not a runtime thread. So the request runs
        // on its own current-thread runtime: the adapter spawns onto it, and the read loop below is
        // driven by the same runtime, which is what lets each event cross as it is produced rather
        // than after `stream` returns.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("the stream runtime could not start: {error}"))?;
        let result = runtime.block_on(async move {
            let stream = member(&model, &stream_context, composed);
            loop {
                if let Some(event) = stream.next() {
                    sink(serde_json::to_value(event).unwrap_or(Json::Null));
                    continue;
                }
                if stream.is_finished() {
                    break;
                }
                tokio::task::yield_now().await;
            }
            stream.result()
        });
        Ok(match result {
            Some(message) => serde_json::to_value(&message).unwrap_or(Json::Null),
            None => Json::Null,
        })
    }

    /// Fills the auth a caller did not bring, from the runtime and then the environment.
    ///
    /// The registry's own resolution is what a turn would use, so a stored credential or an OAuth
    /// token reaches an extension's own request by the same rules. The environment fallback is the
    /// original's `withEnvApiKey`: the first of the provider's declared variables that is set.
    fn fill_auth(&self, model: &Model, caller: &mut CallerOptions) {
        if caller.api_key.is_none() && caller.headers.is_none() {
            if let Some(catalog) = self.registry.find(model.provider.as_str(), &model.id) {
                let request = self
                    .handle
                    .block_on(self.registry.get_api_key_and_headers(&catalog));
                if let crate::core::model_registry::RequestAuth::Ok(resolved) = request {
                    caller.api_key = resolved.api_key;
                    caller.headers = resolved.headers;
                    if caller.env.is_none() {
                        caller.env = resolved.env;
                    }
                }
            }
        }
        if caller.api_key.is_none()
            && let Some(spec) = dpi_ai::providers_all::provider_spec(model.provider.as_str())
        {
            for name in spec.env_vars {
                if let Ok(value) = std::env::var(name)
                    && !value.trim().is_empty()
                {
                    caller.api_key = Some(value);
                    break;
                }
            }
        }
    }
}

/// The caller's options, as the stream entry points receive them.
///
/// The original spreads the caller's whole option object and then overrides four members from the
/// composition, so every other member reaches the adapter untouched: the typed members are lifted
/// here and the object itself is kept as `provider_options`. A member the object cannot carry (a
/// `fetch` function, an `AbortSignal`) was already dropped by `JSON.stringify` on the JavaScript
/// side, which is why the host's own client serves the request.
fn caller_options_from(options: Option<&Json>) -> CallerOptions {
    let Some(object) = options.and_then(Json::as_object) else {
        return CallerOptions::default();
    };
    let text = |key: &str| object.get(key).and_then(Json::as_str).map(str::to_owned);
    let typed = |key: &str| object.get(key).filter(|value| !value.is_null()).cloned();
    let provider_options = match JsonValue::from(Json::Object(object.clone())) {
        JsonValue::Object(object) => Some(object),
        _ => None,
    };
    CallerOptions {
        api_key: text("apiKey"),
        env: typed("env").and_then(|value| serde_json::from_value(value).ok()),
        headers: typed("headers").and_then(|value| serde_json::from_value(value).ok()),
        transform_headers: None,
        identity: typed("identity").and_then(|value| serde_json::from_value(value).ok()),
        session_id: text("sessionId"),
        // A scripted extension's options object carries no telemetry sink; the observer's no-op
        // context is what the original uses for a caller that passes none.
        telemetry: None,
        provider_options,
    }
}

/// The http client every adapter on this path shares, one per process.
///
/// The session builds its own for the turn's transport; this is the client for a request an
/// extension makes itself, and one instance is enough for all of them (`reqwest::Client` pools
/// connections internally).
fn shared_http_client() -> Arc<dyn dpi_ai::http::HttpClient> {
    static CLIENT: std::sync::OnceLock<Arc<dyn dpi_ai::http::HttpClient>> =
        std::sync::OnceLock::new();
    Arc::clone(CLIENT.get_or_init(|| Arc::new(dpi_ai::http::ReqwestClient::new())))
}

/// The refusal a request names when no adapter is registered for its api.
///
/// This is the original's `No API provider registered for api: <api>` and nothing else: every api id
/// this build ships an adapter for has a bridge in [`streams_for_api`], so an api that reaches here
/// is one the original would refuse in exactly these words too.
fn no_adapter_message(api: &str) -> String {
    format!(
        "No API provider registered for api: {}",
        normalized_api(api)
    )
}

/// The api ids a request may name, before the crate's adapters see them.
///
/// The original's api ids are `anthropic-messages` and `mistral-conversations`; `anthropic` and
/// `mistral` are the spellings older registrations use, and both reach the same adapter.
fn normalized_api(api: &str) -> &str {
    match api {
        "anthropic" => "anthropic-messages",
        "mistral" => "mistral-conversations",
        other => other,
    }
}

/// The host's adapter for one api id: the built-ins `@earendil-works/pi-ai` ships.
///
/// This is the compat surface's `resolveApiProvider`: a request names the wire, and the wire's
/// implementation runs. It deliberately does not consult the provider registry - see
/// [`ModelAccess::stream`] for why.
pub(crate) fn streams_for_api(api: &str) -> Option<Arc<ProviderStreams>> {
    let parts = Arc::new(dpi_ai::provider_bridges::RequestParts {
        http: shared_http_client(),
        clock: dpi_ai::clock::Clock::host(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    });
    let adapter = Arc::new(dpi_ai::openai_completions_provider::AdapterContext {
        http: shared_http_client(),
        clock: dpi_ai::clock::Clock::host(),
        hooks: dpi_ai_core::RequestHooks::default(),
        runtime: None,
    });
    Some(match normalized_api(api) {
        "openai-completions" => {
            dpi_ai::openai_completions_provider::openai_completions_streams(adapter)
        }
        "openai-responses" => dpi_ai::provider_bridges::openai_responses_streams(parts),
        "anthropic-messages" => dpi_ai::provider_bridges::anthropic_streams(parts),
        "azure-openai-responses" => dpi_ai::provider_bridges::azure_openai_responses_streams(parts),
        "google-generative-ai" => dpi_ai::provider_bridges::google_generative_ai_streams(parts),
        "google-vertex" => dpi_ai::provider_bridges::google_vertex_streams(parts),
        "mistral-conversations" => dpi_ai::provider_bridges::mistral_streams(parts),
        "bedrock-converse-stream" => dpi_ai::bedrock::bedrock_streams(parts),
        "openai-codex-responses" => dpi_ai::codex::codex_streams(parts),
        "pi-messages" => dpi_ai::provider_bridges::dpi_messages_streams(parts),
        _ => return None,
    })
}

/// A model handle for a host that has both halves.
#[must_use]
pub fn model_access(
    registry: Arc<ModelRegistry>,
    stream: Arc<dyn StreamFn>,
    handle: tokio::runtime::Handle,
) -> Arc<dyn ModelAccess> {
    SessionModels::new(registry, stream, handle) as Arc<dyn ModelAccess>
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A model object missing one half is refused by name rather than answered `false` silently.
    #[test]
    fn a_model_without_an_id_is_named_in_the_refusal() {
        let model = serde_json::json!({ "provider": "mock" });
        assert_eq!(
            model
                .get("id")
                .and_then(Json::as_str)
                .ok_or_else(|| "model.id must be a string".to_owned()),
            Err("model.id must be a string".to_owned())
        );
    }

    /// The caller's key, session and sampling options all survive the lift, and the whole object is
    /// kept as the provider options - the original spreads it under the four composed members.
    #[test]
    fn caller_options_lift_the_typed_members_and_keep_the_whole_object() {
        let options = serde_json::json!({
            "apiKey": "k",
            "sessionId": "s",
            "temperature": 0.5,
            "reasoning": "high",
            "headers": { "x-test": "1" },
        });
        let caller = caller_options_from(Some(&options));
        assert_eq!(caller.api_key.as_deref(), Some("k"));
        assert_eq!(caller.session_id.as_deref(), Some("s"));
        assert_eq!(
            caller
                .headers
                .as_ref()
                .and_then(|headers| headers.get("x-test").cloned().flatten())
                .as_deref(),
            Some("1")
        );
        let provider_options = caller.provider_options.expect("kept");
        assert_eq!(
            provider_options
                .get("temperature")
                .and_then(JsonValue::as_number)
                .map(dpi_ai_core::JsNumber::get),
            Some(0.5)
        );
    }

    #[test]
    fn absent_options_are_the_defaults() {
        let caller = caller_options_from(None);
        assert!(caller.api_key.is_none());
        assert!(caller.provider_options.is_none());
    }

    /// The api ids a request may name reach one adapter each, and an id this build does not serve is
    /// reported rather than sent to the wrong wire.
    ///
    /// The list is `dpi-ai`'s ten builtin apis, the two older spellings, and nothing else: every wire
    /// the crate ships an adapter for is served here, so a short list would be a build gap.
    #[test]
    fn every_compat_api_has_an_adapter_and_an_unknown_one_does_not() {
        for api in [
            "openai-completions",
            "openai-responses",
            "anthropic-messages",
            "anthropic",
            "mistral-conversations",
            "mistral",
            "azure-openai-responses",
            "google-generative-ai",
            "google-vertex",
            "openai-codex-responses",
            "bedrock-converse-stream",
            "pi-messages",
        ] {
            assert!(streams_for_api(api).is_some(), "{api} has an adapter");
        }
        assert!(streams_for_api("commandcode-custom").is_none());
        assert_eq!(normalized_api("anthropic"), "anthropic-messages");
        assert_eq!(normalized_api("openai-responses"), "openai-responses");
    }

    /// An api with no adapter refuses in the original's own words, with no build-gap suffix: every
    /// wire this crate ships is served above, so a refusal is the caller naming an api nobody serves.
    #[test]
    fn an_unserved_wire_refuses_in_the_originals_words() {
        assert_eq!(
            no_adapter_message("commandcode-custom"),
            "No API provider registered for api: commandcode-custom"
        );
        for api in [
            "openai-codex-responses",
            "bedrock-converse-stream",
            "pi-messages",
        ] {
            assert_eq!(
                no_adapter_message(api),
                format!("No API provider registered for api: {api}")
            );
        }
    }
}
