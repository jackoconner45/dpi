// Request option types: `ProviderRequestOptions`, `StreamOptions`, `SimpleStreamOptions`,
// `DeferredFetchOptions`, and the behaviour that rides alongside them.
//
// `types.ts` mixes two kinds of member in one interface:
//
//   * **Data**: `apiKey`, `env`, `headers`, `timeoutMs`, `temperature`, `metadata`, … These reach
//     provider request bodies and `models.json`, so they keep their exact wire names and
//     optionality and round-trip through JSON.
//   * **Behaviour**: `signal`, `telemetry`, `fetch`, `onPayload`, `onResponse`,
//     `onProviderStreamEvent`. These are JavaScript functions and live objects with no JSON form.
//     They are [`RequestHooks`], a separate, non-serialisable struct a caller passes alongside the
//     options, so no data struct carries a field it would have to skip.
//
// The split is the one real structural difference from the original and it is forced: an
// `AbortSignal`, a `fetch`, and a callback have no data representation, so one struct cannot hold
// both and stay a faithful wire type. Every data member keeps its name, type and optionality.
//
// ## Why the inherited members are written out
//
// `StreamOptions extends ProviderRequestOptions` and `SimpleStreamOptions extends StreamOptions`,
// but at runtime each is *one* flat object. The structs here repeat the inherited members instead of
// nesting them behind `#[serde(flatten)]`, for two reasons:
//
//   * `serde`'s `flatten` reorders members (a flattened struct's fields are buffered and written
//     before the outer struct's own), so a nested layout cannot reproduce a recorded object's byte
//     order.
//   * `flatten` accepts only one catch-all per struct tree; one per level duplicates every unknown
//     member. `crate::extra::Extra` therefore appears exactly once, at the end of each struct.
//
// Repeating the members keeps declaration order equal to the original's declaration order, which is
// the order an object literal for these types has.

use serde::{Deserialize, Serialize};

use crate::Result;
use crate::extra::Extra;
use crate::identity::ClientIdentity;
use crate::js_number::JsNumber;
use crate::json::JsonObject;
use crate::model::{CacheRetention, ThinkingLevel};
use crate::stream::CancelToken;

/// `Transport`: the preferred transport for providers that support several.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    /// Server-sent events.
    Sse,
    /// A WebSocket.
    Websocket,
    /// A WebSocket whose connection is cached across requests.
    #[serde(rename = "websocket-cached")]
    WebsocketCached,
    /// Let the provider choose.
    Auto,
}

/// `ProviderEnv`: provider-scoped environment overrides, taking precedence over `process.env`.
pub type ProviderEnv = crate::json::OrderedMap<String>;

/// `ProviderHeaders`: request headers, where a `null` value suppresses a provider default.
///
/// `Record<string, string | null>`: the inner `Option` is the null case, a decision to drop the
/// default header, not a missing value.
pub type ProviderHeaders = crate::json::OrderedMap<Option<String>>;

/// `ProviderResponse`: what an `onResponse` observer is shown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderResponse {
    /// The HTTP status.
    pub status: JsNumber,
    /// The response headers.
    pub headers: crate::json::OrderedMap<String>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ToolChoice`: provider-neutral tool selection for simple requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolChoice {
    /// The model decides.
    Auto,
    /// No tools.
    None,
}

/// `Deferred.window`: how long a provider may hold a deferred response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeferredWindow {
    /// `"15m"`.
    #[serde(rename = "15m")]
    Minutes15,
    /// `"1h"`.
    #[serde(rename = "1h")]
    Hours1,
    /// `"24h"`.
    #[serde(rename = "24h")]
    Hours24,
}

/// `SimpleStreamOptions.deferred`: `boolean | { window? }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeferredRequest {
    /// Ask for, or decline, a durable handle.
    Enabled(bool),
    /// Ask, with a maximum provider-side window.
    Window {
        /// The window.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window: Option<DeferredWindow>,
        /// Fields this crate does not name, retained for round-tripping.
        #[serde(flatten)]
        extra: Extra,
    },
}

/// `ThinkingBudgets`: custom token budgets per thinking level.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThinkingBudgets {
    /// Budget for `minimal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimal: Option<JsNumber>,
    /// Budget for `low`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<JsNumber>,
    /// Budget for `medium`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub medium: Option<JsNumber>,
    /// Budget for `high`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ProviderRequestOptions`: authentication and HTTP transport data shared by requests.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRequestOptions {
    /// The API key, when the caller supplies one explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values, taking precedence over the process environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<ProviderEnv>,
    /// Custom request headers, merged with the provider's defaults. `null` removes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ProviderHeaders>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay. `0` disables the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `StreamOptions`: the request data plus generation parameters.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamOptions {
    /// The API key, when the caller supplies one explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values, taking precedence over the process environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<ProviderEnv>,
    /// Custom request headers, merged with the provider's defaults. `null` removes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ProviderHeaders>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay. `0` disables the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters merged into the request body after the named fields, so keys
    /// here win. Merged over `Model.samplingParams` per key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    /// Prompt cache retention preference. Default: `short`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    /// A session identifier, for providers with session-based caching or routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state for this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds, covering the handshake only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Metadata for providers that read it; unknown members are theirs to ignore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `SimpleStreamOptions`: `StreamOptions` plus provider-neutral reasoning and tool selection.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimpleStreamOptions {
    /// The API key, when the caller supplies one explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values, taking precedence over the process environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<ProviderEnv>,
    /// Custom request headers, merged with the provider's defaults. `null` removes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ProviderHeaders>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay. `0` disables the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<JsNumber>,
    /// Arbitrary sampling parameters merged into the request body after the named fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_params: Option<JsonObject>,
    /// The output token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<JsNumber>,
    /// The preferred transport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<Transport>,
    /// Prompt cache retention preference. Default: `short`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_retention: Option<CacheRetention>,
    /// A session identifier, for providers with session-based caching or routing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Do not use or record server-side continuation state for this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable_continuation: Option<bool>,
    /// WebSocket connect timeout in milliseconds, covering the handshake only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_connect_timeout_ms: Option<JsNumber>,
    /// Metadata for providers that read it; unknown members are theirs to ignore.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<JsonObject>,
    /// Provider-neutral tool selection. When omitted, adapters use their own behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// The reasoning level to ask for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ThinkingLevel>,
    /// Ask a capable provider to return a durable handle and continue asynchronously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<DeferredRequest>,
    /// Custom token budgets per thinking level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_budgets: Option<ThinkingBudgets>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `DeferredFetchOptions`: request data plus a long-poll limit.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeferredFetchOptions {
    /// The API key, when the caller supplies one explicitly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Provider-scoped environment values, taking precedence over the process environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<ProviderEnv>,
    /// Custom request headers, merged with the provider's defaults. `null` removes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ProviderHeaders>,
    /// How the request identifies the calling app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ClientIdentity>,
    /// HTTP request timeout in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<JsNumber>,
    /// Maximum client-side retry attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<JsNumber>,
    /// Cap in milliseconds on a server-requested retry delay. `0` disables the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retry_delay_ms: Option<JsNumber>,
    /// Maximum long-poll duration in milliseconds. Default `0`, one status check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<JsNumber>,
    /// Fields this crate does not name, retained for round-tripping.
    #[serde(flatten)]
    pub extra: Extra,
}

/// `DeferredCancelOptions`: just the request data.
///
/// `ProviderStreamOptions` (`StreamOptions & Record<string, unknown>`) has no separate type here:
/// [`StreamOptions`] already has the catch-all, so the intersection is `StreamOptions`.
pub type DeferredCancelOptions = ProviderRequestOptions;

/// The behaviour that rides alongside the option data.
///
/// Nothing here has a JSON form, so nothing here is a wire field. A caller that only builds requests
/// leaves the default and gets the original's defaults: no cancellation, the process environment,
/// and the process's own fetch.
#[derive(Clone, Default)]
pub struct RequestHooks {
    /// Cancellation, polled by a provider implementation between chunks.
    pub cancel: Option<CancelToken>,
    /// An optional fetch implementation for provider HTTP requests.
    ///
    /// `typeof globalThis.fetch` in the original. This crate has no HTTP client, so the override is
    /// an opaque handle whose meaning belongs to whichever crate performs requests.
    pub fetch: Option<FetchOverride>,
    /// Observer for each parsed provider stream event, before normalisation. Adapter-owned data.
    pub on_provider_stream_event: Option<ProviderStreamEventObserver>,
    /// Inspector that may replace a provider payload before it is sent.
    pub on_payload: Option<PayloadInspector>,
    /// Observer for each HTTP response received, including error responses.
    pub on_response: Option<ResponseObserver>,
}

impl RequestHooks {
    /// A handle to the cancellation token, when the caller supplied one.
    #[must_use]
    pub fn cancel_token(&self) -> Option<&CancelToken> {
        self.cancel.as_ref()
    }

    /// Reports a payload to the `onPayload` inspector and returns a replacement, if one was given.
    ///
    /// The original calls it with `(payload, model)` and treats `undefined` as "keep the payload".
    /// A caller that has no inspector gets `Err` from [`crate::Error::NoHook`] rather than an
    /// invented payload, so a request path cannot silently skip the hook it was asked to run.
    pub fn inspect_payload(&self, payload: &JsonObject) -> Result<Option<JsonObject>> {
        match &self.on_payload {
            Some(inspect) => Ok(inspect(payload)),
            None => Err(crate::Error::NoHook("onPayload")),
        }
    }

    /// Reports a response to the `onResponse` observer.
    pub fn observe_response(&self, response: &ProviderResponse) -> Result<()> {
        match &self.on_response {
            Some(observe) => {
                observe(response);
                Ok(())
            }
            None => Err(crate::Error::NoHook("onResponse")),
        }
    }

    /// Reports one parsed provider stream event to its observer.
    pub fn observe_provider_stream_event(&self, data: &JsonObject) -> Result<()> {
        match &self.on_provider_stream_event {
            Some(observe) => {
                observe(data);
                Ok(())
            }
            None => Err(crate::Error::NoHook("onProviderStreamEvent")),
        }
    }
}

impl std::fmt::Debug for RequestHooks {
    /// Hook closures have no printable form, so the debug output names which hooks are set.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RequestHooks")
            .field("cancel", &self.cancel)
            .field("fetch", &self.fetch.is_some())
            .field(
                "on_provider_stream_event",
                &self.on_provider_stream_event.is_some(),
            )
            .field("on_payload", &self.on_payload.is_some())
            .field("on_response", &self.on_response.is_some())
            .finish()
    }
}

/// A fetch override, as an opaque handle a request crate defines the meaning of.
///
/// A boxed value rather than a typed client, because naming an HTTP client here would make this
/// crate depend on one.
pub type FetchOverride = std::sync::Arc<dyn std::any::Any + Send + Sync>;

/// `onProviderStreamEvent`: adapter-owned event data, before normalisation.
pub type ProviderStreamEventObserver = std::sync::Arc<dyn Fn(&JsonObject) + Send + Sync>;

/// `onPayload`: return `Some` to replace the payload, `None` to keep it.
pub type PayloadInspector = std::sync::Arc<dyn Fn(&JsonObject) -> Option<JsonObject> + Send + Sync>;

/// `onResponse`: called after each HTTP response.
pub type ResponseObserver = std::sync::Arc<dyn Fn(&ProviderResponse) + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_options_are_flat_on_the_wire() {
        let options = StreamOptions {
            api_key: Some("k".to_string()),
            timeout_ms: Some(JsNumber::new(30000.0)),
            temperature: Some(JsNumber::new(0.7)),
            max_tokens: Some(JsNumber::new(1024.0)),
            ..StreamOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"apiKey":"k","timeoutMs":30000,"temperature":0.7,"maxTokens":1024}"#
        );
    }

    #[test]
    fn simple_stream_options_add_the_neutral_fields_in_declaration_order() {
        let options = SimpleStreamOptions {
            temperature: Some(JsNumber::new(0.2)),
            tool_choice: Some(ToolChoice::None),
            reasoning: Some(ThinkingLevel::High),
            deferred: Some(DeferredRequest::Window {
                window: Some(DeferredWindow::Hours1),
                extra: Extra::new(),
            }),
            ..SimpleStreamOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"temperature":0.2,"toolChoice":"none","reasoning":"high","deferred":{"window":"1h"}}"#
        );
    }

    #[test]
    fn a_false_deferred_and_a_zero_retry_cap_are_kept() {
        let options = SimpleStreamOptions {
            max_retries: Some(JsNumber::new(0.0)),
            deferred: Some(DeferredRequest::Enabled(false)),
            ..SimpleStreamOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"maxRetries":0,"deferred":false}"#
        );
    }

    #[test]
    fn a_null_header_is_kept_as_a_suppression() {
        let mut headers = ProviderHeaders::new();
        headers.insert("x-api-key", None);
        headers.insert("accept", Some("application/json".to_string()));
        let options = ProviderRequestOptions {
            headers: Some(headers),
            ..ProviderRequestOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"headers":{"x-api-key":null,"accept":"application/json"}}"#
        );
    }

    #[test]
    fn deferred_fetch_options_keep_wait_after_the_shared_members() {
        let options = DeferredFetchOptions {
            api_key: Some("k".to_string()),
            wait: Some(JsNumber::new(1000.0)),
            ..DeferredFetchOptions::default()
        };
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"apiKey":"k","wait":1000}"#
        );
    }

    #[test]
    fn unknown_members_survive_at_the_end() {
        let options: StreamOptions =
            serde_json::from_str(r#"{"temperature":1,"somethingNew":{"a":1e-7}}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&options).unwrap(),
            r#"{"temperature":1,"somethingNew":{"a":1e-7}}"#
        );
        assert_eq!(options.extra.len(), 1);
    }
}
