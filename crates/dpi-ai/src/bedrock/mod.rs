// The Bedrock ConverseStream adapter: `api/bedrock-converse-stream.ts`.
//
// The original is 1,489 lines with no wire layer of its own. It builds a `ConverseStreamCommand`
// from the transcript, hands it to `@aws-sdk/client-bedrock-runtime`, and maps the items the SDK
// decodes out of an `application/vnd.amazon.eventstream` reply. Everything between those two points
// is the SDK: the JSON serialiser, SigV4, the endpoint resolver, the retry strategy, the HTTP
// transport and the frame codec. A Rust port has no SDK, so "the same wire bytes" means porting that
// layer as well, and this module is split along the seams the SDK has:
//
// ```text
//   request.rs      the command input the adapter builds (`buildParams`'s counterpart)
//   messages.rs     the transcript as Converse messages          convertMessages
//   credentials.rs  region, endpoint, credentials, bearer token   the client config
//   sigv4.rs        the signature                                 signature-v4
//   retry.rs        the SDK's standard retry strategy             middleware-retry
//   stream.rs       the request path, the decode loop, failures    the adapter's own body
//   eventstream.rs  the framed reply                              event-streams
//   response.rs     one decoded item, and the message it builds   handleContentBlock*
//   base64.rs       the base64 the encrypted reasoning needs       atob/btoa
// ```
//
// ## What the request is
//
// ```text
// POST <endpoint path>/model/<percent-encoded model id>/converse-stream
// content-type: application/json
// content-length: <byte length>
// x-amz-user-agent: aws-sdk-js/<client version> dpi/<version>
// user-agent: <the crate's identity>              (see the deviations)
// host: <endpoint host[:port]>
// [caller headers, except host / authorization / x-amz-*]
// amz-sdk-invocation-id: <uuid v4>
// amz-sdk-request: attempt=<n>; max=3
// x-amz-date: <ISO-8601 basic UTC>                (SigV4, unless a bearer token)
// [x-amz-security-token: <session token>]
// x-amz-content-sha256: <sha256 of the body>
// authorization: AWS4-HMAC-SHA256 Credential=…
// {'messages': […],'system': […],'inferenceConfig': {…},'toolConfig': {…},
//  'additionalModelRequestFields': {…},'requestMetadata': {…}}
// ```
//
// The body's member order is the *schema's*, not the adapter's: `modelId` is a URI label and is not
// in the body at all, a tool specification is `name`, `inputSchema`, `description`, `strict`, and an
// image is `format` before `source`. A recorded body compares body text, so
// [`request::serialize_body`] writes that order itself.
//
// ## What the response is
//
// Six union members (`messageStart`, `contentBlockStart`, `contentBlockDelta`, `contentBlockStop`,
// `messageStop`, `metadata`), each a JSON body in one event-stream frame. An exception frame is not
// an item: the SDK throws it from inside the iterator, so it reaches neither
// `onProviderStreamEvent` nor the message, and the adapter's catch formats it.
//
// ## Where this port deliberately differs
//
//   * **`user-agent` is the crate's own identity.** The SDK's value names the JS runtime, the host
//     kernel and the Node version, which a Rust client cannot truthfully send. `x-amz-user-agent` is
//     reproduced exactly, because SigV4 signs it.
//   * **The proxy handler and `AWS_BEDROCK_FORCE_HTTP1` are not read.** They exist to give the SDK's
//     HTTP/2 handler an agent; the caller's [`crate::http::HttpClient`] owns the transport, so a
//     proxy is configured there.
//   * **The credential chain stops at static keys.** SSO, assume-role, `credential_process`, IMDS and
//     the container endpoint are named gaps in [`credentials`], reported with the SDK's own message.
//   * **Some SDK policy is not reproduced**: clock-skew correction, the retry token bucket, the
//     `adaptive` retry mode and `AWS_MAX_ATTEMPTS`/`AWS_RETRY_MODE`. Each is listed where it applies
//     ([`sigv4`], [`retry`]).
//   * **`onPayload` may still replace the payload**, and the replacement is serialised through the
//     same schema order, so a member the SDK's schema does not model is dropped there as it is here.
//   * **`partial` in a streaming event** is a snapshot of the message at push time. The original
//     pushes a *reference* to one mutable message and copies only on dequeue, so a recorded `*_start`
//     can carry text the turn had not appended yet. That difference is named per scenario in the
//     oracle (`bedrock_oracle`'s `PARTIAL_ALIASING_CASES`), the same way `anthropic`'s is.

pub mod base64;
pub mod credentials;
pub mod eventstream;
pub mod messages;
pub mod request;
pub mod response;
pub mod retry;
pub mod sigv4;
pub mod stream;

use std::sync::Arc;

use dpi_ai_core::stream::AssistantMessageEventStream;
use dpi_ai_core::{BedrockOptions, Model, TranscriptContext};

use crate::apply_auth::ComposedRequest;
use crate::provider_bridges::RequestParts;
use crate::provider_registry::{ProviderStreams, StreamMember};

// `bedrock::stream` in value position is the entry point; `bedrock::stream::…` still resolves to the
// module, because modules and functions live in different namespaces.
pub use stream::{BedrockRequest, RequestIds, simple_options, stream};

/// `ProviderStreams` for `bedrock-converse-stream`.
///
/// The same shape as every other bridge: deserialise the composed options into the adapter's own
/// type, hand it a request describing the transport, return its stream. The three helpers below are
/// `provider_bridges`' own, repeated because they are private there; a caller that would rather share
/// them can publish them and delete these.
#[must_use]
pub fn bedrock_streams(parts: Arc<RequestParts>) -> Arc<ProviderStreams> {
    let simple_parts = Arc::clone(&parts);
    let stream: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let options: Option<BedrockOptions> = match options_of(&composed) {
                Ok(options) => options,
                Err(message) => return failing(message, model),
            };
            let request = request_for(&parts);
            stream::stream(model, &context_of(transcript), options.as_ref(), &request)
        },
    );
    let stream_simple: StreamMember = Arc::new(
        move |model: &Model, transcript: &TranscriptContext, composed: ComposedRequest| {
            let estimated = crate::estimate::estimate_context_tokens(&transcript.messages).tokens;
            let base = composed.simple_options();
            let options = simple_options(model, &base, estimated);
            let request = request_for(&simple_parts);
            stream::stream(model, &context_of(transcript), Some(&options), &request)
        },
    );
    Arc::new(ProviderStreams {
        stream,
        stream_simple,
    })
}

/// The request a bridge hands the adapter.
fn request_for(parts: &RequestParts) -> BedrockRequest {
    BedrockRequest {
        http: Arc::clone(&parts.http),
        clock: parts.clock.clone(),
        hooks: parts.hooks.clone(),
        runtime: parts.runtime.clone(),
        ids: RequestIds::random(),
    }
}

/// Deserialise the composed options into the adapter's own type.
///
/// `None` input is `None` output; a malformed object is an error rather than an empty options set,
/// because an empty set would silently drop the caller's settings.
fn options_of<T: serde::de::DeserializeOwned>(
    composed: &ComposedRequest,
) -> Result<Option<T>, String> {
    let Some(object) = composed.provider_options.as_ref() else {
        return Ok(None);
    };
    let text = dpi_ai_core::json::JsonValue::Object(object.clone()).to_json_text();
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("provider options do not fit this api: {error}"))
}

/// The adapter takes a `Context`; the facade hands a normalised `TranscriptContext`.
fn context_of(transcript: &TranscriptContext) -> dpi_ai_core::context::Context {
    dpi_ai_core::context::Context {
        system_prompt: None,
        messages: transcript.messages.clone(),
        tools: None,
        extra: dpi_ai_core::Extra::new(),
    }
}

/// A stream that fails terminally, for an options set the adapter cannot express.
fn failing(message: String, model: &Model) -> AssistantMessageEventStream {
    crate::lazy_stream::lazy_stream(
        model,
        move || async move { Err(crate::lazy::ThrownValue::Message(message)) },
        None,
        None,
        || 0.0,
    )
}
