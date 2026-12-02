// The callable-handle bridge: a JavaScript provider registration becomes real `dpi-ai` members.
//
// A registration is a JavaScript object whose members may be functions (`streamSimple`,
// `refreshModels`, an OAuth flow's callbacks). `JSON.stringify` drops functions, and a function is a
// VM value this crate cannot store in a `Provider`. So the registration crosses twice:
//
//   * **As data**, with every function replaced by `{ "$function": "<member path>" }` - the marker
//     [`is_function_marker`] reads and the composer uses to tell a declared function from a data
//     member.
//   * **As a handle**, one per function member, registered in [`members`] under
//     `(provider id, member path)`. A handle sends a call to the extension's thread and blocks for the
//     JSON answer, which is the same shape as `JsExtension::call_tool`: a request down a channel, an
//     answer on a oneshot.
//
// The handle is the seam. A host that already runs an extension's VM (the engine) registers handles
// that post to *its* thread; [`ProviderExtension`] is a standalone VM that loads a provider
// extension, installs the same handles, and answers them itself. Both produce the identical registry,
// so everything below - the stream translation, the OAuth adapter, the image dispatch - works for
// either without knowing which is behind the handle.
//
// ## What is translated
//
//   * `streamSimple` (and an optional `stream`) become a [`StreamMember`]: the JavaScript answer is a
//     list of assistant-message events, translated into `dpi-ai-core`'s protocol. The JavaScript side
//     may send the original's full events, or the smaller `{ type, delta }` forms, in which case the
//     translator keeps the running partial message, exactly as an adapter does.
//   * `oauth.login` / `oauth.refreshToken` / `oauth.getApiKey` become an [`OAuthAuth`].
//   * `images.<api>` becomes an [`ImagesDispatch`].
//   * `classifiers.<api>` and `refreshModels` stay callable JSON, because this crate's `Provider` has
//     no member that would carry them; [`call`] and [`refresh_models`] are the routes a runtime uses.
//
// ## Deviations
//
//   * **A call is synchronous on the caller's thread.** A provider member is a short function; the
//     engine's thread answers while the caller waits, which is what `call_tool` already does. A stream
//     is therefore produced in one call rather than incrementally - the events are pushed into the
//     port's queue as they are translated, so a consumer still sees the original's sequence.
//   * **An OAuth flow's interactive prompts are not answered.** The shim supplies an empty answer
//     list, so a flow that needs a prompt fails with a message saying so rather than hanging. The
//     shipped examples' device-code flow needs a callback server as well, which is a host feature
//     rather than a bridge one.
//   * **A second VM.** [`ProviderExtension`] exists because the engine's thread is parent-owned code
//     whose request channel is private; the smallest seam available here is a provider-only VM with
//     the same prelude contract. The note in `notes-provider-bridge.md` records the one-function
//     change that would let the engine host both.

use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use dpi_ai::apply_auth::ComposedRequest;
use dpi_ai::auth::{
    AuthInteraction, LoginOptions, ModelsError, ModelsErrorCode, OAuthAuth, OAuthToken,
};
use dpi_ai::images::ImagesRequest;
use dpi_ai::images::options::ImagesOptions;
use dpi_ai::models_facade::ImagesDispatch;
use dpi_ai::provider_registry::{
    ClassifierImplementations, ClassifyMember, ProviderStreams, StreamMember,
};
use dpi_ai_core::content::{AssistantContent, TextKind, ThinkingKind, ToolCallKind};
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::stream::{
    AssistantMessageEvent, AssistantMessageEventStream, DoneReason, ErrorReason, StopReason,
    StreamSender, StreamTiming,
};
use dpi_ai_core::{
    AssistantImages, AssistantMessage, Extra, ImageModel, ImagesContext, ImagesStopReason,
    JsNumber, Model, ProviderId, TranscriptContext,
};

/// The member a registration's streaming function is registered under.
pub const STREAM_SIMPLE: &str = "streamSimple";

/// The optional full-options streaming function.
pub const STREAM: &str = "stream";

/// The member a registration's model refresh function is registered under.
pub const REFRESH_MODELS: &str = "refreshModels";

/// The three OAuth members, in the original's shape.
pub const OAUTH_LOGIN: &str = "oauth.login";
/// `ExtensionOAuthConfig.refreshToken`.
pub const OAUTH_REFRESH: &str = "oauth.refreshToken";
/// `ExtensionOAuthConfig.getApiKey`.
pub const OAUTH_GET_API_KEY: &str = "oauth.getApiKey";

/// The `images` member for one api id.
#[must_use]
pub fn images_member(api: &str) -> String {
    format!("images.{api}")
}

/// The `classifiers` member for one api id.
#[must_use]
pub fn classifiers_member(api: &str) -> String {
    format!("classifiers.{api}")
}

/// One callable JavaScript provider member.
///
/// A boxed closure rather than a trait: a handle captures a channel sender and nothing else, and a
/// closure is what the engine's thread and [`ProviderExtension`] both produce.
pub type ProviderMember = Arc<dyn Fn(&JsonValue) -> Result<JsonValue, String> + Send + Sync>;

/// One streaming JavaScript provider member.
///
/// The difference from [`ProviderMember`] is when the answer exists. A stream member's events are
/// produced over time, so the closure hands each one to `on_event` as it crosses and returns when
/// the member's stream ends. This is what makes an extension-provided provider stream
/// incrementally: the host's stream is filled while the JavaScript call is still running, rather
/// than after it answers with a finished list.
pub type ProviderStreamer =
    Arc<dyn Fn(&JsonValue, &mut dyn FnMut(JsonValue)) -> Result<(), String> + Send + Sync>;

/// A registered member: the handle, and the extension that registered it.
#[derive(Clone)]
struct Registration {
    /// The extension's path, for diagnostics and removal.
    extension: String,
    /// The callable member.
    handle: ProviderMember,
}

/// How a handle reaches the VM that owns the function.
///
/// One call's three parts - the provider, the member path and the arguments as JSON - and the
/// member's answer as JSON text. The transport is the caller's because the two hosts have different
/// threads behind it: a provider-only VM sends its own `Call`, and the extension engine sends a
/// request down the channel it already owns. Everything above the transport (the parsing, the
/// extension's path in the failure) is shared, which is what keeps one bridge rather than two.
pub type MemberTransport = Arc<dyn Fn(&str, &str, &str) -> Result<String, String> + Send + Sync>;

/// One handle over a transport: the closure a `Provider` member is built from.
///
/// Parses the transport's JSON answer, which is the only interpretation it does; the translation
/// into an assistant-message stream, an OAuth token or an image result belongs to the callers below.
#[must_use]
pub fn handle_for(
    extension: String,
    provider: String,
    member: String,
    transport: MemberTransport,
) -> ProviderMember {
    Arc::new(move |arguments: &JsonValue| {
        let text = transport(&provider, &member, &arguments.to_json_text())?;
        JsonValue::parse(&text).map_err(|error| {
            format!(
                "a provider member of the extension at {extension} answered something that was not JSON: {error}"
            )
        })
    })
}

/// Where a provider's function members live.
///
/// Keyed by `(provider id, member path)`. A provider id is unique in one runtime - two extensions
/// registering the same id is already an error - so the provider id identifies the owner the composer
/// has; the extension path is carried for [`remove_extension`] and for a diagnostic that names the
/// file.
type Registry = Mutex<std::collections::BTreeMap<(String, String), Registration>>;

fn registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

/// Registers one member handle for `provider`.
pub fn register_member(extension: &str, provider: &str, member: &str, handle: ProviderMember) {
    registry()
        .lock()
        .expect("the provider bridge registry is never poisoned")
        .insert(
            (provider.to_owned(), member.to_owned()),
            Registration {
                extension: extension.to_owned(),
                handle,
            },
        );
}

/// The handle for `(provider, member)`, when one was registered.
#[must_use]
pub fn member(provider: &str, member: &str) -> Option<ProviderMember> {
    registry()
        .lock()
        .expect("the provider bridge registry is never poisoned")
        .get(&(provider.to_owned(), member.to_owned()))
        .map(|registration| Arc::clone(&registration.handle))
}

/// Whether a JavaScript implementation exists for `(provider, member)`.
#[must_use]
pub fn has_member(provider: &str, member_path: &str) -> bool {
    member(provider, member_path).is_some()
}

/// Where a streaming member's incremental route lives, keyed like [`registry`].
type Streamers = Mutex<std::collections::BTreeMap<(String, String), (String, ProviderStreamer)>>;

fn streamers() -> &'static Streamers {
    static STREAMERS: OnceLock<Streamers> = OnceLock::new();
    STREAMERS.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

/// Registers the incremental route for one stream member.
///
/// Kept beside [`register_member`] and cleared with it. A stream member with no streamer still
/// works through its buffered handle: that is the fallback for a host that cannot consume a stream
/// incrementally, not a refusal.
pub fn register_streamer(
    extension: &str,
    provider: &str,
    member: &str,
    streamer: ProviderStreamer,
) {
    streamers()
        .lock()
        .expect("the provider streamer registry is never poisoned")
        .insert(
            (provider.to_owned(), member.to_owned()),
            (extension.to_owned(), streamer),
        );
}

/// The streaming route for `(provider, member)`, when one was registered.
#[must_use]
pub fn streamer(provider: &str, member_path: &str) -> Option<ProviderStreamer> {
    streamers()
        .lock()
        .expect("the provider streamer registry is never poisoned")
        .get(&(provider.to_owned(), member_path.to_owned()))
        .map(|(_, streamer)| Arc::clone(streamer))
}

/// Every member path registered for `provider`, sorted.
#[must_use]
pub fn members(provider: &str) -> Vec<String> {
    registry()
        .lock()
        .expect("the provider bridge registry is never poisoned")
        .keys()
        .filter(|(owner, _)| owner == provider)
        .map(|(_, member)| member.clone())
        .collect()
}

/// The extension that registered `(provider, member)`, when one did.
#[must_use]
pub fn owner(provider: &str, member_path: &str) -> Option<String> {
    registry()
        .lock()
        .expect("the provider bridge registry is never poisoned")
        .get(&(provider.to_owned(), member_path.to_owned()))
        .map(|registration| registration.extension.clone())
}

/// Drops every member an extension registered, which a reload does before it registers again.
pub fn remove_extension(extension: &str) {
    registry()
        .lock()
        .expect("the provider bridge registry is never poisoned")
        .retain(|_, registration| registration.extension != extension);
    streamers()
        .lock()
        .expect("the provider streamer registry is never poisoned")
        .retain(|_, (owner, _)| owner != extension);
}

/// Calls one registered member with `arguments`, a JSON array.
///
/// # Errors
///
/// Returns the message the member reported, or one naming the absent member.
pub fn call(provider: &str, member_path: &str, arguments: &JsonValue) -> Result<JsonValue, String> {
    let handle = member(provider, member_path)
        .ok_or_else(|| format!("provider {provider} has no JavaScript {member_path}"))?;
    handle(arguments)
}

/// `{ "$function": "<path>" }`, the marker a serialised registration carries in place of a function.
#[must_use]
pub fn is_function_marker(value: &JsonValue) -> bool {
    value
        .as_object()
        .and_then(|object| object.get("$function"))
        .and_then(JsonValue::as_str)
        .is_some()
}

/// Whether a registration declares `member`, at its top level or as a marker.
#[must_use]
pub fn declares(config: &JsonValue, member_path: &str) -> bool {
    let mut current = config;
    for part in member_path.split('.') {
        let Some(object) = current.as_object() else {
            return false;
        };
        let Some(next) = object.get(part) else {
            return false;
        };
        current = next;
    }
    is_function_marker(current) || !current.is_null() && !is_function_marker(current)
}

/// Every `$function` path a serialised registration carries, sorted.
///
/// The composer uses it to decide which refusals still apply: a declared member with a handle is
/// bridged, and one without is refused by name as before.
#[must_use]
pub fn declared_functions(config: &JsonValue) -> Vec<String> {
    fn walk(value: &JsonValue, path: &mut Vec<String>, out: &mut Vec<String>) {
        if let Some(marker) = value
            .as_object()
            .and_then(|object| object.get("$function"))
            .and_then(JsonValue::as_str)
        {
            out.push(if path.is_empty() {
                marker.to_owned()
            } else {
                path.join(".")
            });
            return;
        }
        match value {
            JsonValue::Object(object) => {
                for (key, nested) in object.iter() {
                    path.push(key.to_string());
                    walk(nested, path, out);
                    path.pop();
                }
            }
            JsonValue::Array(items) => {
                for item in items {
                    walk(item, path, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(config, &mut Vec::new(), &mut out);
    out.sort();
    out.dedup();
    out
}

/// The stream members a JavaScript provider serves, for one api id.
///
/// The original routes both `stream` and `streamSimple` to the registration's `streamSimple` when the
/// model's api is the registration's; an explicit `stream` wins for the full member. The flag telling
/// the script which entry point was used is `options.simple`, so a provider that cares can tell.
#[must_use]
pub fn streams_for(provider: &str, api: &str) -> Option<Arc<ProviderStreams>> {
    let simple = member(provider, STREAM_SIMPLE)?;
    let full = member(provider, STREAM).unwrap_or_else(|| Arc::clone(&simple));
    let simple_streamer = streamer(provider, STREAM_SIMPLE);
    let full_streamer = streamer(provider, STREAM).or_else(|| simple_streamer.clone());
    Some(Arc::new(ProviderStreams {
        stream: js_stream(full, full_streamer, api, false),
        stream_simple: js_stream(simple, simple_streamer, api, true),
    }))
}

/// One stream member over a JavaScript call.
///
/// The member runs on its own thread so the caller gets a live stream at once. With a
/// [`ProviderStreamer`] each event is translated as the JavaScript stream yields it; without one
/// (a standalone VM that registered no incremental route) the buffered handle is awaited and its
/// event list replayed, which is the same sequence and the same translation.
fn js_stream(
    handle: ProviderMember,
    streamer: Option<ProviderStreamer>,
    api: &str,
    simple: bool,
) -> StreamMember {
    let api = api.to_owned();
    Arc::new(
        move |model: &Model, context: &TranscriptContext, composed: ComposedRequest| {
            let (sender, stream) = AssistantMessageEventStream::new(StreamTiming::host());
            let arguments = stream_arguments(model, context, &composed, simple);
            let model = model.clone();
            let api = api.clone();
            let handle = Arc::clone(&handle);
            let streamer = streamer.clone();
            let thread_model = model.clone();
            let thread_sender = sender.clone();
            let started = thread::Builder::new()
                .name("dpi-provider-stream".to_owned())
                .spawn(move || {
                    run_stream(
                        &thread_model,
                        &api,
                        &handle,
                        streamer,
                        &arguments,
                        &thread_sender,
                    );
                });
            if let Err(error) = started {
                sender.end(Some(error_message(
                    &model,
                    &format!(
                        "{} {}: the stream thread could not start: {error}",
                        model.provider.as_str(),
                        model.id
                    ),
                )));
            }
            stream
        },
    )
}

/// Runs one JavaScript stream member, translating each event as it crosses.
fn run_stream(
    model: &Model,
    api: &str,
    handle: &ProviderMember,
    streamer: Option<ProviderStreamer>,
    arguments: &JsonValue,
    sender: &StreamSender,
) {
    let mut partial = AssistantMessage::pending(
        dpi_ai_core::Api::from(api),
        ProviderId::from(model.provider.as_str()),
        model.id.clone(),
        JsNumber::new(now_millis()),
    );
    let mut failure: Option<String> = None;
    let outcome = match streamer {
        Some(streamer) => streamer(arguments, &mut |event| {
            if failure.is_some() {
                return;
            }
            match apply_event(model, api, &mut partial, &event, sender) {
                Ok(_) => {}
                Err(message) => failure = Some(message),
            }
        }),
        None => handle(arguments).and_then(|value| translate(model, api, &value, sender)),
    };
    // A JavaScript failure has no adapter to name it: the provider and the model are prefixed
    // because a message like "a handler threw" alone does not say whose request failed.
    let message = match (outcome, failure) {
        (Err(message), _) => Some(message),
        (Ok(()), Some(message)) => Some(message),
        (Ok(()), None) => None,
    };
    if let Some(message) = message {
        sender.end(Some(error_message(
            model,
            &format!("{} {}: {message}", model.provider.as_str(), model.id),
        )));
        return;
    }
    if !sender.is_finished() {
        partial.stop_reason = StopReason::Stop;
        sender.push(AssistantMessageEvent::Done {
            reason: DoneReason::Stop,
            message: partial,
            extra: Extra::new(),
        });
    }
}

/// A terminal error event's message, in the port's shape.
fn error_message(model: &Model, message: &str) -> AssistantMessage {
    dpi_ai::lazy::setup_error_message(
        model.api.clone(),
        model.provider.clone(),
        model.id.clone(),
        StopReason::Error,
        message.to_owned(),
        now_millis(),
    )
}

/// Translates a JavaScript stream answer into the assistant-message event protocol.
///
/// Accepted shapes, in order of preference:
///
///   * `{ "events": [ ... ] }` - the original's events, full or minimal.
///   * `{ "message": { ... } }` - a finished message, expanded to `start`/`text`/`done`.
///   * a bare array of events.
///
/// A minimal event is the four members an adapter actually needs - `type`, `contentIndex`, `delta` or
/// `content` - and the translator keeps the running partial message for it. A `partial` or `message`
/// the script does send is merged over the running one, so an adapter can be as explicit as it likes.
fn translate(
    model: &Model,
    api: &str,
    value: &JsonValue,
    sender: &StreamSender,
) -> Result<(), String> {
    let mut partial = AssistantMessage::pending(
        dpi_ai_core::Api::from(api),
        ProviderId::from(model.provider.as_str()),
        model.id.clone(),
        JsNumber::new(now_millis()),
    );
    for event in stream_events(value) {
        if apply_event(model, api, &mut partial, event, sender)? {
            return Ok(());
        }
    }
    // A script that ends its list without a terminal event still produced a message.
    if !sender.is_finished() {
        partial.stop_reason = StopReason::Stop;
        sender.push(AssistantMessageEvent::Done {
            reason: DoneReason::Stop,
            message: partial,
            extra: Extra::new(),
        });
    }
    Ok(())
}

/// Applies one JavaScript event to the running partial message, answering whether it was terminal.
///
/// This is the translation both routes share: the buffered [`translate`] loops it over a finished
/// list, and [`run_stream`] calls it once per event as the JavaScript stream yields them, so the
/// two cannot disagree about what an event means.
fn apply_event(
    model: &Model,
    api: &str,
    partial: &mut AssistantMessage,
    event: &JsonValue,
    sender: &StreamSender,
) -> Result<bool, String> {
    let _ = api;
    let kind = event
        .get("type")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "a stream event has no \"type\"".to_owned())?;
    match kind {
        "start" => {
            merge_message(partial, event.get("partial"));
            sender.push(AssistantMessageEvent::Start {
                partial: partial.clone(),
                extra: Extra::new(),
            });
        }
        "text_start" => {
            let index = content_index(event, partial, BlockKind::Text);
            sender.push(AssistantMessageEvent::TextStart {
                content_index: JsNumber::new(index as f64),
                partial: partial.clone(),
                extra: Extra::new(),
            });
        }
        "text_delta" => {
            let index = content_index(event, partial, BlockKind::Text);
            let delta = text_of(event, "delta");
            append_text(partial, index, &delta);
            sender.push(AssistantMessageEvent::TextDelta {
                content_index: JsNumber::new(index as f64),
                delta,
                partial: partial.clone(),
                extra: Extra::new(),
            });
        }
        "text_end" => {
            let index = content_index(event, partial, BlockKind::Text);
            let content = event
                .get("content")
                .and_then(JsonValue::as_str)
                .map_or_else(|| text_at(partial, index), str::to_owned);
            set_text(partial, index, &content);
            sender.push(AssistantMessageEvent::TextEnd {
                content_index: JsNumber::new(index as f64),
                content,
                partial: partial.clone(),
                extra: Extra::new(),
            });
        }
        "thinking_start" | "thinking_delta" | "thinking_end" => {
            translate_thinking(kind, event, partial, sender)?;
        }
        "toolcall_start" | "toolcall_delta" => {
            let index = content_index(event, partial, BlockKind::ToolCall);
            if kind == "toolcall_delta" {
                let delta = text_of(event, "delta");
                append_tool_arguments(partial, index, &delta);
                sender.push(AssistantMessageEvent::ToolCallDelta {
                    content_index: JsNumber::new(index as f64),
                    delta,
                    partial: partial.clone(),
                    extra: Extra::new(),
                });
            } else {
                sender.push(AssistantMessageEvent::ToolCallStart {
                    content_index: JsNumber::new(index as f64),
                    partial: partial.clone(),
                    extra: Extra::new(),
                });
            }
        }
        "toolcall_end" => {
            let index = content_index(event, partial, BlockKind::ToolCall);
            let tool_call = event
                .get("toolCall")
                .and_then(|value| {
                    serde_json::from_value::<dpi_ai_core::ToolCall>(
                        serde_json::to_value(value).ok()?,
                    )
                    .ok()
                })
                .ok_or_else(|| "a toolcall_end event has no \"toolCall\"".to_owned())?;
            set_tool_call(partial, index, tool_call.clone());
            sender.push(AssistantMessageEvent::ToolCallEnd {
                content_index: JsNumber::new(index as f64),
                tool_call,
                partial: partial.clone(),
                extra: Extra::new(),
            });
        }
        "done" | "error" => {
            merge_message(partial, event.get("message").or_else(|| event.get("error")));
            // A provider's own error text is kept verbatim - the shipped adapters already say
            // "commandcode API error (402)" - but one that names no provider is prefixed, because a
            // message like "No API provider registered for api: x" otherwise leaves the user
            // unable to tell whose request failed.
            if kind == "error"
                && let Some(message) = partial.error_message.clone()
                && !message.contains(model.provider.as_str())
            {
                partial.error_message = Some(format!(
                    "{} {}: {message}",
                    model.provider.as_str(),
                    model.id
                ));
            }
            let aborted = kind == "error"
                && event.get("reason").and_then(JsonValue::as_str) == Some("aborted");
            if kind == "done" {
                let reason = event
                    .get("reason")
                    .and_then(JsonValue::as_str)
                    .and_then(done_reason)
                    .unwrap_or(DoneReason::Stop);
                partial.stop_reason = reason.to_stop_reason();
                sender.push(AssistantMessageEvent::Done {
                    reason,
                    message: partial.clone(),
                    extra: Extra::new(),
                });
            } else {
                partial.stop_reason = if aborted {
                    StopReason::Aborted
                } else {
                    StopReason::Error
                };
                sender.push(AssistantMessageEvent::Error {
                    reason: if aborted {
                        ErrorReason::Aborted
                    } else {
                        ErrorReason::Error
                    },
                    error: partial.clone(),
                    extra: Extra::new(),
                });
            }
            return Ok(true);
        }
        other => return Err(format!("unknown stream event \"{other}\"")),
    }
    Ok(false)
}

/// The three arguments the original's `streamSimple(model, context, options)` takes.
fn stream_arguments(
    model: &Model,
    context: &TranscriptContext,
    composed: &ComposedRequest,
    simple: bool,
) -> JsonValue {
    let mut options = JsonObject::new();
    options.insert("simple", JsonValue::Bool(simple));
    options.insert("apiKey", optional_text(composed.api_key.as_deref()));
    options.insert("headers", string_map(composed.headers.as_ref()));
    options.insert(
        "env",
        composed.env.as_ref().map_or(JsonValue::Null, |env| {
            let mut object = JsonObject::new();
            for (name, value) in env.iter() {
                object.insert(name, JsonValue::from(value.clone()));
            }
            JsonValue::Object(object)
        }),
    );
    for (key, value) in composed
        .provider_options
        .iter()
        .flat_map(|options| options.iter())
    {
        options.insert(key, value.clone());
    }
    JsonValue::Array(vec![
        to_json(model),
        to_json(context),
        JsonValue::Object(options),
    ])
}

fn optional_text(value: Option<&str>) -> JsonValue {
    value.map_or(JsonValue::Null, JsonValue::from)
}

fn string_map(headers: Option<&dpi_ai_core::ProviderHeaders>) -> JsonValue {
    let Some(headers) = headers else {
        return JsonValue::Null;
    };
    let mut object = JsonObject::new();
    for (name, value) in headers.iter() {
        if let Some(value) = value {
            object.insert(name, JsonValue::from(value.clone()));
        }
    }
    JsonValue::Object(object)
}

fn to_json<T: serde::Serialize>(value: &T) -> JsonValue {
    serde_json::to_value(value)
        .ok()
        .map(JsonValue::from)
        .unwrap_or(JsonValue::Null)
}

/// The events a JavaScript answer carries.
fn stream_events(value: &JsonValue) -> Vec<&JsonValue> {
    if let Some(events) = value.get("events").and_then(JsonValue::as_array) {
        return events.iter().collect();
    }
    if let Some(items) = value.as_array() {
        return items.iter().collect();
    }
    Vec::new()
}

fn done_reason(name: &str) -> Option<DoneReason> {
    match name {
        "stop" => Some(DoneReason::Stop),
        "length" => Some(DoneReason::Length),
        "toolUse" | "tool_use" => Some(DoneReason::ToolUse),
        "deferred" => Some(DoneReason::Deferred),
        _ => None,
    }
}

/// Which block a `contentIndex` addresses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockKind {
    Text,
    Thinking,
    ToolCall,
}

/// The block index an event names, adding an empty block at the end when the index is one past it.
fn content_index(event: &JsonValue, partial: &mut AssistantMessage, kind: BlockKind) -> usize {
    let requested = event
        .get("contentIndex")
        .and_then(|value| match value {
            JsonValue::Number(number) => Some(number.get()),
            _ => value.as_str().and_then(|text| text.parse::<f64>().ok()),
        })
        .unwrap_or(partial.content.len() as f64)
        .max(0.0) as usize;
    while partial.content.len() <= requested {
        partial.content.push(match kind {
            BlockKind::Text => AssistantContent::Text(dpi_ai_core::TextContent {
                kind: TextKind::Text,
                text: String::new(),
                text_signature: None,
                extra: Extra::new(),
            }),
            BlockKind::Thinking => AssistantContent::Thinking(dpi_ai_core::ThinkingContent {
                kind: ThinkingKind::Thinking,
                thinking: String::new(),
                thinking_signature: None,
                redacted: None,
                extra: Extra::new(),
            }),
            BlockKind::ToolCall => AssistantContent::ToolCall(dpi_ai_core::ToolCall {
                kind: ToolCallKind::ToolCall,
                id: String::new(),
                name: String::new(),
                arguments: JsonObject::new(),
                thought_signature: None,
                namespace: None,
                arguments_error: None,
                extra: Extra::new(),
            }),
        });
    }
    requested
}

fn text_of(event: &JsonValue, member: &str) -> String {
    event
        .get(member)
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn text_at(partial: &AssistantMessage, index: usize) -> String {
    match partial.content.get(index) {
        Some(AssistantContent::Text(text)) => text.text.clone(),
        _ => String::new(),
    }
}

fn append_text(partial: &mut AssistantMessage, index: usize, delta: &str) {
    if let Some(AssistantContent::Text(text)) = partial.content.get_mut(index) {
        text.text.push_str(delta);
    }
}

fn set_text(partial: &mut AssistantMessage, index: usize, content: &str) {
    if let Some(AssistantContent::Text(text)) = partial.content.get_mut(index) {
        text.text = content.to_owned();
    }
}

fn append_tool_arguments(partial: &mut AssistantMessage, index: usize, delta: &str) {
    if let Some(AssistantContent::ToolCall(call)) = partial.content.get_mut(index) {
        // The arguments arrive as JSON text, one fragment at a time, so the accumulated text is what
        // is re-parsed after each delta - a partial object is not valid JSON until the last fragment.
        let mut text = JsonValue::Object(call.arguments.clone()).to_json_text();
        text.push_str(delta);
        if let Ok(JsonValue::Object(parsed)) = JsonValue::parse(&text) {
            call.arguments = parsed;
        }
    }
}

fn set_tool_call(partial: &mut AssistantMessage, index: usize, call: dpi_ai_core::ToolCall) {
    if let Some(slot) = partial.content.get_mut(index) {
        *slot = AssistantContent::ToolCall(call);
    }
}

fn translate_thinking(
    kind: &str,
    event: &JsonValue,
    partial: &mut AssistantMessage,
    sender: &StreamSender,
) -> Result<(), String> {
    let index = content_index(event, partial, BlockKind::Thinking);
    match kind {
        "thinking_start" => sender.push(AssistantMessageEvent::ThinkingStart {
            content_index: JsNumber::new(index as f64),
            partial: partial.clone(),
            extra: Extra::new(),
        }),
        "thinking_delta" => {
            let delta = text_of(event, "delta");
            if let Some(AssistantContent::Thinking(thinking)) = partial.content.get_mut(index) {
                thinking.thinking.push_str(&delta);
            }
            sender.push(AssistantMessageEvent::ThinkingDelta {
                content_index: JsNumber::new(index as f64),
                delta,
                partial: partial.clone(),
                extra: Extra::new(),
            });
        }
        _ => {
            let content = event
                .get("content")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| match partial.content.get(index) {
                    Some(AssistantContent::Thinking(thinking)) => thinking.thinking.clone(),
                    _ => String::new(),
                });
            if let Some(AssistantContent::Thinking(thinking)) = partial.content.get_mut(index) {
                thinking.thinking = content.clone();
            }
            sender.push(AssistantMessageEvent::ThinkingEnd {
                content_index: JsNumber::new(index as f64),
                content,
                partial: partial.clone(),
                extra: Extra::new(),
            });
        }
    }
    Ok(())
}

/// Merges a script-supplied message over the running partial one, member by member.
///
/// The translator owns the identity members (`api`, `provider`, `model`, `timestamp`), so a script
/// does not have to restate them; what it does send wins.
fn merge_message(partial: &mut AssistantMessage, provided: Option<&JsonValue>) {
    let Some(object) = provided.and_then(JsonValue::as_object) else {
        return;
    };
    if let Some(content) = object.get("content") {
        if let Ok(blocks) = serde_json::from_value::<Vec<AssistantContent>>(
            serde_json::to_value(content).unwrap_or(serde_json::Value::Null),
        ) {
            partial.content = blocks;
        }
    }
    if let Some(usage) = object.get("usage") {
        if let Ok(usage) = serde_json::from_value::<dpi_ai_core::Usage>(
            serde_json::to_value(usage).unwrap_or(serde_json::Value::Null),
        ) {
            partial.usage = usage;
        }
    }
    if let Some(reason) = object.get("stopReason").and_then(JsonValue::as_str) {
        if let Ok(reason) =
            serde_json::from_value::<StopReason>(serde_json::Value::String(reason.to_owned()))
        {
            partial.stop_reason = reason;
        }
    }
    if let Some(message) = object.get("errorMessage").and_then(JsonValue::as_str) {
        partial.error_message = Some(message.to_owned());
    }
    if let Some(model) = object.get("responseModel").and_then(JsonValue::as_str) {
        partial.response_model = Some(model.to_owned());
    }
}

/// `Date.now()`, for a stream that the host clock has not stamped.
fn now_millis() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as f64)
        .unwrap_or(0.0)
}

/// A JavaScript OAuth flow, as `dpi-ai`'s `OAuthAuth`.
pub struct JsOAuthAuth {
    provider: String,
    name: String,
    is_subscription: bool,
    login_label: Option<String>,
}

impl std::fmt::Debug for JsOAuthAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsOAuthAuth")
            .field("provider", &self.provider)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The OAuth flow a registration declares, when it declares one.
///
/// `name` and `isSubscription` are the config's data members; the three functions are handles. A
/// flow needs at least one of `login`/`refreshToken` to be usable, and `getApiKey` falls back to the
/// token's access token.
#[must_use]
pub fn oauth(provider: &str, config: Option<&JsonValue>) -> Option<Arc<dyn OAuthAuth>> {
    let oauth = config?.get("oauth")?;
    let has_any = has_member(provider, OAUTH_LOGIN)
        || has_member(provider, OAUTH_REFRESH)
        || has_member(provider, OAUTH_GET_API_KEY);
    if !has_any {
        return None;
    }
    let name = oauth
        .get("name")
        .and_then(JsonValue::as_str)
        .unwrap_or(provider)
        .to_owned();
    Some(Arc::new(JsOAuthAuth {
        provider: provider.to_owned(),
        name,
        is_subscription: oauth
            .get("isSubscription")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false),
        login_label: oauth
            .get("loginLabel")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
    }))
}

fn oauth_error(message: String) -> ModelsError {
    ModelsError::new(ModelsErrorCode::Oauth, message)
}

/// An `OAuthToken` as the JSON a JavaScript flow reads and returns.
fn token_json(token: &OAuthToken) -> JsonValue {
    let mut object = JsonObject::new();
    object.insert("type", JsonValue::from("oauth"));
    object.insert("refresh", JsonValue::from(token.refresh.clone()));
    object.insert("access", JsonValue::from(token.access.clone()));
    object.insert("expires", JsonValue::from(token.expires.get()));
    let mut extra = JsonObject::new();
    for (key, value) in token.extra.iter() {
        extra.insert(key, value.clone());
    }
    object.insert("extra", JsonValue::Object(extra));
    JsonValue::Object(object)
}

impl JsOAuthAuth {
    /// The token a script returned, with its `type` member ignored.
    fn token(value: &JsonValue) -> Result<OAuthToken, ModelsError> {
        let value = value.get("credentials").unwrap_or(value);
        let refresh = value
            .get("refresh")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let access = value
            .get("access")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let expires = value
            .get("expires")
            .and_then(|value| match value {
                JsonValue::Number(number) => Some(number.get()),
                _ => value.as_str().and_then(|text| text.parse::<f64>().ok()),
            })
            .unwrap_or(0.0);
        if access.is_empty() {
            return Err(oauth_error(format!(
                "the JavaScript oauth flow for {} returned no access token",
                "the provider"
            )));
        }
        Ok(OAuthToken {
            refresh,
            access,
            expires: JsNumber::new(expires),
            extra: {
                let mut extra = Extra::new();
                for (key, value) in value
                    .get("extra")
                    .and_then(JsonValue::as_object)
                    .into_iter()
                    .flat_map(|object| object.iter())
                {
                    extra.insert(key.to_string(), value.clone());
                }
                extra
            },
        })
    }
}

#[async_trait::async_trait]
impl OAuthAuth for JsOAuthAuth {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_subscription(&self) -> bool {
        self.is_subscription
    }

    fn login_label(&self) -> Option<&str> {
        self.login_label.as_deref()
    }

    async fn login(
        &self,
        interaction: &dyn AuthInteraction,
        options: Option<&LoginOptions>,
    ) -> Result<OAuthToken, ModelsError> {
        let _ = interaction;
        let mut arguments = JsonObject::new();
        arguments.insert(
            "deviceId",
            optional_text(options.and_then(|options| options.device_id.as_deref())),
        );
        arguments.insert(
            "agentName",
            optional_text(options.and_then(|options| options.agent_name.as_deref())),
        );
        // An empty answer list: the shim's `prompt` fails with a message rather than hanging, which is
        // this build's stated limitation for an interactive flow.
        arguments.insert("answers", JsonValue::Array(Vec::new()));
        let value = call(
            &self.provider,
            OAUTH_LOGIN,
            &JsonValue::Array(vec![JsonValue::Object(arguments)]),
        )
        .map_err(oauth_error)?;
        Self::token(&value)
    }

    async fn refresh(
        &self,
        token: &OAuthToken,
        _signal: &dpi_ai::auth::Signal,
    ) -> Result<OAuthToken, ModelsError> {
        let value = call(
            &self.provider,
            OAUTH_REFRESH,
            &JsonValue::Array(vec![token_json(token)]),
        )
        .map_err(oauth_error)?;
        Self::token(&value)
    }

    async fn to_auth(&self, token: &OAuthToken) -> Result<dpi_ai::auth::ModelAuth, ModelsError> {
        let api_key = if has_member(&self.provider, OAUTH_GET_API_KEY) {
            let value = call(
                &self.provider,
                OAUTH_GET_API_KEY,
                &JsonValue::Array(vec![token_json(token)]),
            )
            .map_err(oauth_error)?;
            value.as_str().map(str::to_owned)
        } else {
            None
        };
        Ok(dpi_ai::auth::ModelAuth {
            api_key: Some(api_key.unwrap_or_else(|| token.access.clone())),
            ..dpi_ai::auth::ModelAuth::default()
        })
    }
}

/// An image generator a JavaScript registration serves for one api id.
pub struct JsImages {
    provider: String,
    api: String,
}

impl std::fmt::Debug for JsImages {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("JsImages")
            .field("provider", &self.provider)
            .field("api", &self.api)
            .finish_non_exhaustive()
    }
}

/// The image implementations a registration declares, keyed by api id.
#[must_use]
pub fn images(provider: &str, config: Option<&JsonValue>) -> Vec<Arc<dyn ImagesDispatch>> {
    let Some(apis) = config
        .and_then(|config| config.get("images"))
        .and_then(JsonValue::as_object)
    else {
        return Vec::new();
    };
    apis.keys()
        .filter(|api| has_member(provider, &images_member(api)))
        .map(|api| {
            Arc::new(JsImages {
                provider: provider.to_owned(),
                api: api.to_string(),
            }) as Arc<dyn ImagesDispatch>
        })
        .collect()
}

/// The image implementation for one api id, when the registration has one.
#[must_use]
pub fn images_dispatch(provider: &str, api: &str) -> Option<Arc<dyn ImagesDispatch>> {
    has_member(provider, &images_member(api)).then(|| {
        Arc::new(JsImages {
            provider: provider.to_owned(),
            api: api.to_owned(),
        }) as Arc<dyn ImagesDispatch>
    })
}

#[async_trait::async_trait]
impl ImagesDispatch for JsImages {
    async fn generate_images(
        &self,
        model: &ImageModel,
        context: &ImagesContext,
        options: ImagesOptions,
        request: &ImagesRequest,
    ) -> AssistantImages {
        let mut options_object = JsonObject::new();
        if let Some(ratio) = &options.aspect_ratio {
            options_object.insert("aspectRatio", JsonValue::from(ratio.clone()));
        }
        if let Some(size) = &options.size {
            options_object.insert("size", JsonValue::from(size.clone()));
        }
        let arguments = JsonValue::Array(vec![
            to_json(model),
            to_json(context),
            JsonValue::Object(options_object),
            JsonValue::from(request.timestamp),
        ]);
        match call(&self.provider, &images_member(&self.api), &arguments) {
            Ok(value) => image_result(model, &value, request.timestamp, false),
            Err(message) => image_error(model, &message, request.timestamp),
        }
    }
}

/// One image result, with the identity members filled from the model.
fn image_result(
    model: &ImageModel,
    value: &JsonValue,
    timestamp: f64,
    aborted: bool,
) -> AssistantImages {
    let mut object = value.as_object().cloned().unwrap_or_default();
    object.insert("api", JsonValue::from(model.api.as_str()));
    object.insert("provider", JsonValue::from(model.provider.as_str()));
    object.insert("model", JsonValue::from(model.id.clone()));
    object.insert("timestamp", JsonValue::from(timestamp));
    if object.get("stopReason").is_none() {
        object.insert(
            "stopReason",
            JsonValue::from(if aborted { "aborted" } else { "stop" }),
        );
    }
    if object.get("output").is_none() {
        object.insert("output", JsonValue::Array(Vec::new()));
    }
    serde_json::from_value(serde_json::to_value(JsonValue::Object(object)).unwrap_or_default())
        .unwrap_or_else(|error| image_error(model, &error.to_string(), timestamp))
}

fn image_error(model: &ImageModel, message: &str, timestamp: f64) -> AssistantImages {
    AssistantImages {
        api: model.api.clone(),
        provider: model.provider.clone(),
        model: model.id.clone(),
        output: Vec::new(),
        response_id: None,
        usage: None,
        stop_reason: ImagesStopReason::Error,
        error_message: Some(message.to_owned()),
        timestamp: JsNumber::new(timestamp),
        extra: Extra::new(),
    }
}

/// The model refresh a registration declares, as a handle that answers the models list.
///
/// Returns `None` when the registration has no function. The answer is the original's
/// `ProviderModelConfig[]`, which the composer feeds through `apply_extension` so every definition
/// inherits the same defaults a static registration does.
#[must_use]
pub fn refresh_models(provider: &str) -> Option<ProviderMember> {
    member(provider, REFRESH_MODELS)
}

/// The member a virtual model's router is registered under.
///
/// A virtual model's `route` is a function like a provider's `streamSimple`: the definition crosses
/// as JSON with a marker and the function itself stays in the VM, reachable only through a handle.
/// The key is `(provider, model id)` because a virtual model's id is unique only within its provider.
pub const VIRTUAL_ROUTE: &str = "route";

/// Where a virtual model's router lives, with the extension that registered it.
type VirtualRoutes = Mutex<std::collections::BTreeMap<(String, String), (String, ProviderMember)>>;

fn virtual_routes() -> &'static VirtualRoutes {
    static ROUTES: OnceLock<VirtualRoutes> = OnceLock::new();
    ROUTES.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

/// Registers one virtual model's router handle.
pub fn register_virtual_route(extension: &str, provider: &str, id: &str, handle: ProviderMember) {
    virtual_routes()
        .lock()
        .expect("the virtual model bridge registry is never poisoned")
        .insert(
            (provider.to_owned(), id.to_owned()),
            (extension.to_owned(), handle),
        );
}

/// The router handle for `(provider, id)`, when the extension that registered it is still running.
#[must_use]
pub fn virtual_route(provider: &str, id: &str) -> Option<ProviderMember> {
    virtual_routes()
        .lock()
        .expect("the virtual model bridge registry is never poisoned")
        .get(&(provider.to_owned(), id.to_owned()))
        .map(|(_, handle)| Arc::clone(handle))
}

/// Drops every router an extension registered, on reload or shutdown.
pub fn clear_virtual_routes(extension: &str) {
    virtual_routes()
        .lock()
        .expect("the virtual model bridge registry is never poisoned")
        .retain(|_, (owner, _)| owner != extension);
}

/// Calls a registration's `classifiers.<api>` implementation.
///
/// # Errors
///
/// Returns the message the member reported, or one naming the absent member.
pub fn classify(provider: &str, api: &str, arguments: &JsonValue) -> Result<JsonValue, String> {
    call(provider, &classifiers_member(api), arguments)
}

/// The classifier implementations a registration declares, keyed by api id.
///
/// A classifier member answers dpi's `ClassifierResult` as JSON. Its failure is reported as
/// `classifier_error_result` rather than as a rejected call, because `Models.classify` never rejects
/// either: a classifier that throws is an error result, which is what the facade already reads.
#[must_use]
pub fn classifiers_for(provider: &str, config: Option<&JsonValue>) -> ClassifierImplementations {
    let Some(apis) = config
        .and_then(|config| config.get("classifiers"))
        .and_then(JsonValue::as_object)
    else {
        return ClassifierImplementations::empty();
    };
    let mut implementations = dpi_ai_core::json::OrderedMap::new();
    for api in apis.keys() {
        if !has_member(provider, &classifiers_member(api)) {
            continue;
        }
        let owner = provider.to_owned();
        let api_id = api.to_string();
        let member: ClassifyMember = Arc::new(move |model, context, options| {
            let arguments = JsonValue::Array(vec![
                to_json(model),
                to_json(context),
                options.map_or(JsonValue::Null, |options| to_json(&options)),
            ]);
            let owner = owner.clone();
            let api_id = api_id.clone();
            let model = model.clone();
            Box::pin(async move {
                match call(&owner, &classifiers_member(&api_id), &arguments) {
                    Ok(value) => {
                        serde_json::from_value(serde_json::to_value(value).unwrap_or_default())
                            .unwrap_or_else(|error| {
                                dpi_ai::dispatch::classifier_error_result(
                                    &model,
                                    &error.to_string(),
                                    false,
                                )
                            })
                    }
                    Err(message) => {
                        dpi_ai::dispatch::classifier_error_result(&model, &message, false)
                    }
                }
            })
        });
        implementations.insert(api.to_owned(), member);
    }
    ClassifierImplementations::by_api(implementations)
}

// ---------------------------------------------------------------------------------------------
// The standalone provider VM
// ---------------------------------------------------------------------------------------------

/// Why a provider extension could not be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderBridgeError {
    /// The file was empty or the VM refused it.
    Load(String),
    /// The extension's factory threw.
    Factory(String),
    /// The thread stopped before answering.
    Stopped(String),
}

impl std::fmt::Display for ProviderBridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Load(message) => write!(
                formatter,
                "the provider extension could not load: {message}"
            ),
            Self::Factory(message) => write!(
                formatter,
                "the provider extension's factory threw: {message}"
            ),
            Self::Stopped(message) => write!(
                formatter,
                "the provider extension's thread stopped: {message}"
            ),
        }
    }
}

impl std::error::Error for ProviderBridgeError {}

/// One provider a JavaScript extension registered, with its serialised config.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderRegistration {
    /// The provider's name.
    pub name: String,
    /// The config, every function member replaced by [`is_function_marker`]'s marker.
    pub config: JsonValue,
}

/// A provider extension loaded in its own QuickJS thread.
///
/// This is the host-side half of the bridge. [`Self::load`] evaluates the extension, calls its
/// factory with the same `api` surface the engine installs (a stub for everything a provider-only
/// extension does not need), reads every registration's shape, and registers one handle per function
/// member. A handle then calls `__callProvider` on this thread and blocks for the JSON answer.
pub struct ProviderExtension {
    name: String,
    path: String,
    registrations: Vec<ProviderRegistration>,
    requests: std::sync::mpsc::Sender<Call>,
    thread: Option<thread::JoinHandle<()>>,
}

/// One call into the VM.
enum Call {
    Member {
        provider: String,
        member: String,
        arguments: String,
        reply: std::sync::mpsc::Sender<Result<String, String>>,
    },
    Shutdown,
}

impl ProviderExtension {
    /// Loads `source` as a provider extension named `name`, from `path`.
    ///
    /// # Errors
    ///
    /// [`ProviderBridgeError`] when the VM, the module, the factory or the registration shape fails.
    pub fn load(
        name: impl Into<String>,
        path: impl Into<String>,
        source: &str,
    ) -> Result<Self, ProviderBridgeError> {
        let name = name.into();
        let path = path.into();
        let (requests, incoming) = std::sync::mpsc::channel();
        let (ready, loaded) = std::sync::mpsc::channel();
        let thread_name = name.clone();
        let thread_path = path.clone();
        let thread_source = source.to_owned();
        let thread = thread::Builder::new()
            .name(format!("dpi-provider-{name}"))
            .stack_size(4 * 1024 * 1024)
            .spawn(move || run_vm(thread_name, thread_path, thread_source, incoming, ready))
            .map_err(|error| ProviderBridgeError::Load(error.to_string()))?;
        let shapes = match loaded.recv() {
            Ok(Ok(shapes)) => shapes,
            Ok(Err(error)) => {
                let _ = thread.join();
                return Err(error);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(ProviderBridgeError::Stopped(
                    "the thread exited while loading".to_owned(),
                ));
            }
        };
        let registrations: Vec<ProviderRegistration> = shapes
            .into_iter()
            .map(|(provider, config)| ProviderRegistration {
                name: provider,
                config,
            })
            .collect();
        for registration in &registrations {
            let sender = requests.clone();
            let extension = path.clone();
            let transport: MemberTransport =
                Arc::new(move |provider: &str, member: &str, arguments: &str| {
                    let (reply, answer) = std::sync::mpsc::channel();
                    sender
                        .send(Call::Member {
                            provider: provider.to_owned(),
                            member: member.to_owned(),
                            arguments: arguments.to_owned(),
                            reply,
                        })
                        .map_err(|_| {
                            format!("the provider extension at {extension} is no longer running")
                        })?;
                    answer.recv().map_err(|_| {
                        format!("the provider extension at {extension} exited before answering")
                    })?
                });
            for member_path in declared_functions(&registration.config) {
                let handle = handle_for(
                    path.clone(),
                    registration.name.clone(),
                    member_path.clone(),
                    Arc::clone(&transport),
                );
                register_member(&path, &registration.name, &member_path, handle);
            }
        }
        Ok(Self {
            name,
            path,
            registrations,
            requests,
            thread: Some(thread),
        })
    }

    /// The extension's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The file it was loaded from.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The providers it registered, with their shapes.
    #[must_use]
    pub fn registrations(&self) -> &[ProviderRegistration] {
        &self.registrations
    }

    /// The config of the provider registered as `provider`, when it registered one.
    #[must_use]
    pub fn provider(&self, provider: &str) -> Option<&JsonValue> {
        self.registrations
            .iter()
            .find(|registration| registration.name == provider)
            .map(|registration| &registration.config)
    }

    /// Stops the thread and drops every member it registered.
    pub fn stop(&mut self) {
        let _ = self.requests.send(Call::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        remove_extension(&self.path);
    }
}

impl Drop for ProviderExtension {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for ProviderExtension {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProviderExtension")
            .field("name", &self.name)
            .field("path", &self.path)
            .field("registrations", &self.registrations.len())
            .finish_non_exhaustive()
    }
}

/// The thread body: build the VM, load the module, report the shapes, answer member calls.
fn run_vm(
    _name: String,
    _path: String,
    source: String,
    incoming: std::sync::mpsc::Receiver<Call>,
    ready: std::sync::mpsc::Sender<Result<Vec<(String, JsonValue)>, ProviderBridgeError>>,
) {
    let runtime = match rquickjs::Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(ProviderBridgeError::Load(error.to_string())));
            return;
        }
    };
    runtime.set_memory_limit(256 * 1024 * 1024);
    runtime.set_max_stack_size(2 * 1024 * 1024);
    let context = match rquickjs::Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => {
            let _ = ready.send(Err(ProviderBridgeError::Load(error.to_string())));
            return;
        }
    };
    let shapes = context.with(|ctx| bootstrap(&ctx, &source));
    match shapes {
        Ok(shapes) => {
            let _ = ready.send(Ok(shapes));
        }
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    }
    while let Ok(call) = incoming.recv() {
        match call {
            Call::Member {
                provider,
                member,
                arguments,
                reply,
            } => {
                let answer = context.with(|ctx| call_member(&ctx, &provider, &member, &arguments));
                let _ = reply.send(answer);
            }
            Call::Shutdown => break,
        }
    }
}

/// Installs the shim, evaluates the module, calls the factory, and reports every registration.
fn bootstrap(
    ctx: &rquickjs::Ctx<'_>,
    source: &str,
) -> Result<Vec<(String, JsonValue)>, ProviderBridgeError> {
    use rquickjs::context::EvalOptions;

    ctx.eval_with_options::<(), _>(PROVIDER_SHIM, EvalOptions::default())
        .map_err(|error| ProviderBridgeError::Load(describe(ctx, error)))?;
    let common_js =
        crate::extensions::js::modules::to_common_js(source).map_err(ProviderBridgeError::Load)?;
    let wrapped = format!(
        "(function (module, exports, require) {{\n{common_js}\n}})(__module, __module.exports, __requireStub);"
    );
    ctx.eval_with_options::<(), _>(wrapped, EvalOptions::default())
        .map_err(|error| ProviderBridgeError::Load(describe(ctx, error)))?;
    let exports: rquickjs::Value<'_> = ctx
        .globals()
        .get::<_, rquickjs::Object<'_>>("__module")
        .and_then(|module| module.get("exports"))
        .map_err(|error| ProviderBridgeError::Load(describe(ctx, error)))?;
    let factory = exports
        .clone()
        .into_function()
        .or_else(|| {
            exports
                .into_object()
                .and_then(|object| object.get::<_, rquickjs::Value<'_>>("default").ok())
                .and_then(|value| value.into_function())
        })
        .ok_or_else(|| {
            ProviderBridgeError::Load(
                "the provider extension has no default-exported factory".to_owned(),
            )
        })?;
    let api: rquickjs::Value<'_> = ctx
        .globals()
        .get("__pi")
        .map_err(|error| ProviderBridgeError::Load(describe(ctx, error)))?;
    factory
        .call::<_, rquickjs::Value<'_>>((api,))
        .map_err(|error| ProviderBridgeError::Factory(describe(ctx, error)))?;
    let shape: rquickjs::Function<'_> = ctx
        .globals()
        .get("__providerShape")
        .map_err(|error| ProviderBridgeError::Load(describe(ctx, error)))?;
    let text: String = shape
        .call(())
        .map_err(|error| ProviderBridgeError::Load(describe(ctx, error)))?;
    let entries: Vec<ShapeEntry> = serde_json::from_str(&text).map_err(|error| {
        ProviderBridgeError::Load(format!("the provider shape was not JSON: {error}"))
    })?;
    Ok(entries
        .into_iter()
        .map(|entry| (entry.name, entry.config))
        .collect())
}

/// One registration as the shim reports it.
#[derive(serde::Deserialize)]
struct ShapeEntry {
    name: String,
    config: JsonValue,
}

/// Calls `__callProvider(provider, member, argumentsJson)` and unwraps its envelope.
fn call_member(
    ctx: &rquickjs::Ctx<'_>,
    provider: &str,
    member: &str,
    arguments: &str,
) -> Result<String, String> {
    let call: rquickjs::Function<'_> = ctx
        .globals()
        .get("__callProvider")
        .map_err(|error| format!("the provider shim is missing: {error}"))?;
    let value: rquickjs::Value<'_> = call
        .call((provider.to_owned(), member.to_owned(), arguments.to_owned()))
        .map_err(|error| describe(ctx, error))?;
    let text = match value.clone().into_promise() {
        Some(promise) => drive(ctx, promise)?,
        None => value
            .into_string()
            .and_then(|string| string.to_string().ok())
            .ok_or_else(|| "__callProvider returned neither a promise nor a string".to_owned())?,
    };
    let envelope: JsonValue = JsonValue::parse(&text)
        .map_err(|error| format!("a provider member's answer was not JSON: {error}"))?;
    if envelope.get("ok").and_then(JsonValue::as_bool) == Some(true) {
        Ok(envelope
            .get("value")
            .map_or_else(|| "null".to_owned(), JsonValue::to_json_text))
    } else {
        Err(envelope
            .get("error")
            .and_then(JsonValue::as_str)
            .unwrap_or("the provider member threw")
            .to_owned())
    }
}

/// Drains the job queue until `promise` settles, then returns its string value.
fn drive(ctx: &rquickjs::Ctx<'_>, promise: rquickjs::Promise<'_>) -> Result<String, String> {
    const MAX_JOBS: usize = 100_000;
    let mut jobs = 0;
    while ctx.execute_pending_job() {
        jobs += 1;
        if jobs > MAX_JOBS {
            return Err("a provider member left the job queue spinning".to_owned());
        }
    }
    match promise.state() {
        rquickjs::promise::PromiseState::Pending => {
            Err("a provider member's promise never settled".to_owned())
        }
        rquickjs::promise::PromiseState::Resolved => promise
            .result::<String>()
            .ok_or_else(|| "the resolved promise has no value".to_owned())?
            .map_err(|error| format!("a provider member's answer was not a string: {error}")),
        rquickjs::promise::PromiseState::Rejected => {
            let _ = promise.result::<rquickjs::Value<'_>>();
            let reason = ctx.catch();
            Err(describe_value(&reason))
        }
    }
}

fn describe(ctx: &rquickjs::Ctx<'_>, error: rquickjs::Error) -> String {
    match error {
        rquickjs::Error::Exception => describe_value(&ctx.catch()),
        other => other.to_string(),
    }
}

fn describe_value(value: &rquickjs::Value<'_>) -> String {
    if let Some(object) = value.clone().into_object() {
        let message: Option<String> = object.get("message").ok();
        let stack: Option<String> = object.get("stack").ok();
        return match (message, stack) {
            (Some(message), Some(stack)) => format!("{message}\n{stack}"),
            (Some(message), None) => message,
            (None, _) => format!("{value:?}"),
        };
    }
    if let Some(string) = value.clone().into_string() {
        return string.to_string().unwrap_or_default();
    }
    format!("{value:?}")
}

/// The shim a provider extension is evaluated against.
///
/// It is the engine's prelude reduced to what a provider registration needs: `api.registerProvider`
/// keeps the config object (functions intact), everything else an extension might call is a stub that
/// answers itself, and `__providerShape` / `__callProvider` are the two entry points the host calls.
/// `AssistantMessageEventStream` is installed under the name the original exports so an extension can
/// build a stream exactly as it does upstream.
const PROVIDER_SHIM: &str = r#"
(function () {
  "use strict";
  const providers = Object.create(null);

  function mark(value, path, depth) {
    if (typeof value === "function") return { $function: path };
    if (value === null || typeof value !== "object") return value;
    if (depth > 8) return null;
    if (Array.isArray(value)) return value.map((item, index) => mark(item, path + "[" + index + "]", depth + 1));
    const out = {};
    for (const key of Object.keys(value)) {
      out[key] = mark(value[key], path ? path + "." + key : key, depth + 1);
    }
    return out;
  }

  class AssistantMessageEventStream {
    constructor() { this.events = []; this.finished = false; }
    push(event) { if (!this.finished) { this.events.push(event); if (event && (event.type === "done" || event.type === "error")) this.finished = true; } }
    end(_message) { this.finished = true; }
    result() { return this.events.length ? this.events[this.events.length - 1] : undefined; }
  }

  const anything = new Proxy(function () { return anything; }, {
    get: () => anything,
    apply: () => anything,
    construct: () => anything,
  });

  const api = new Proxy({
    registerProvider(name, config) {
      if (typeof name !== "string" || !name) throw new TypeError("registerProvider(name, config): name must be a non-empty string");
      providers[name] = config || {};
    },
  }, {
    get(target, key) { return key in target ? target[key] : anything; },
  });

  globalThis.AssistantMessageEventStream = AssistantMessageEventStream;
  globalThis.__pi = api;
  globalThis.__module = { exports: {} };
  globalThis.__requireStub = function () { return anything; };

  globalThis.__providerShape = function () {
    return JSON.stringify(Object.keys(providers).map((name) => ({ name, config: mark(providers[name], "", 0) })));
  };

  function normalise(value) {
    if (value === undefined) return null;
    if (value instanceof AssistantMessageEventStream) return { events: value.events };
    return value;
  }

  globalThis.__callProvider = async function (provider, member, argumentsJson) {
    const config = providers[provider];
    if (!config) return JSON.stringify({ ok: false, error: "no provider is registered as " + provider });
    const parts = member.split(".");
    let target = config;
    for (const part of parts) {
      if (target === null || target === undefined) break;
      target = target[part];
    }
    if (typeof target !== "function") {
      return JSON.stringify({ ok: false, error: "provider " + provider + " has no function " + JSON.stringify(member) });
    }
    try {
      const args = JSON.parse(argumentsJson);
      const value = await target.apply(parts.length > 1 ? config[parts[0]] : config, args);
      return JSON.stringify({ ok: true, value: normalise(value) });
    } catch (error) {
      const text = error && error.message ? error.message : String(error);
      return JSON.stringify({ ok: false, error: text });
    }
  };
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_serialised_registration_names_each_function_member() {
        let config = JsonValue::parse(
            r#"{"api":"probe","streamSimple":{"$function":"streamSimple"},
                "oauth":{"name":"Probe","login":{"$function":"oauth.login"}},
                "images":{"probe-images":{"$function":"images.probe-images"}},
                "models":[{"id":"m","name":"M"}]}"#,
        )
        .expect("json");
        assert_eq!(
            declared_functions(&config),
            vec![
                "images.probe-images".to_owned(),
                "oauth.login".to_owned(),
                "streamSimple".to_owned()
            ]
        );
        assert!(declares(&config, "streamSimple"));
        assert!(declares(&config, "oauth.login"));
        assert!(!declares(&config, "refreshModels"));
    }

    #[test]
    fn a_marker_is_told_apart_from_data() {
        let marker = JsonValue::parse(r#"{"$function":"streamSimple"}"#).expect("json");
        assert!(is_function_marker(&marker));
        assert!(!is_function_marker(&JsonValue::Bool(true)));
        assert!(!is_function_marker(&JsonValue::from("streamSimple")));
    }
}
