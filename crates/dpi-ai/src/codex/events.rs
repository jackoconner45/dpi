// `mapCodexEvents` from `api/openai-codex-responses.ts`: the Codex event vocabulary onto the shared
// Responses one.
//
// The Codex backend reuses the Responses event names but not quite the Responses contract, and the
// three differences are all terminal ones:
//
//   * **`response.done` is the Codex terminal event.** It is renamed to `response.completed` so the
//     shared stream machine sees the event it knows, and its `status` is cut to the six values the
//     backend documents - an unrecognised status becomes absent rather than failing the turn.
//   * **`end_turn` is carried on the response.**
//   * **`error` and `response.failed` become [`CodexError::Api`]**, which is what keeps them out of
//     the WebSocket fallback path: the connection was fine, the server refused the request.
//
// `resolveCodexServiceTier` rides along here rather than in a pricing hook: the shared machine prices
// a response from its own `service_tier`, so the tier Codex resolves (`default` means "what the
// request asked for") is written into the terminal event before the machine sees it.

use dpi_ai_core::AssistantMessage;
use dpi_ai_core::json::{JsonObject, JsonValue};
use dpi_ai_core::provider_options::ServiceTier;

use crate::codex::errors::{CodexError, extract_codex_event_error, normalize_codex_status};
use crate::openai_responses::service_tier_name;

/// What one mapped event means to the transport loop.
pub(crate) enum MappedEvent {
    /// The event carries no `type`; the original skips it.
    Skip,
    /// Hand this event to the shared stream machine and keep reading.
    Forward(JsonValue),
    /// The turn's terminal response: forward it, then stop reading.
    Terminal(JsonValue),
}

/// `mapCodexEvents` for one event.
///
/// `output` is mutated only for `endTurn`, exactly as the original does before yielding.
pub(crate) fn map_codex_event(
    event: &JsonValue,
    output: &mut AssistantMessage,
    request_service_tier: Option<ServiceTier>,
) -> Result<MappedEvent, CodexError> {
    let Some(event_type) = event.get("type").and_then(JsonValue::as_str) else {
        return Ok(MappedEvent::Skip);
    };
    match event_type {
        "error" => {
            let (code, message) = extract_codex_event_error(event);
            let text = message
                .or_else(|| code.clone())
                .unwrap_or_else(|| event.to_json_text());
            Err(CodexError::Api {
                message: format!("Codex error: {text}"),
                code,
            })
        }
        "response.failed" => {
            let response = event.get("response");
            let code = response
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("code"))
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            let message = response
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("message"))
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            Err(CodexError::Api {
                message: message.unwrap_or_else(|| "Codex response failed".to_string()),
                code,
            })
        }
        "response.done" | "response.completed" | "response.incomplete" => {
            let mut mapped = event.as_object().cloned().unwrap_or_default();
            let response = event.get("response");
            if let Some(end_turn) = response
                .and_then(|response| response.get("end_turn"))
                .and_then(JsonValue::as_bool)
            {
                output.end_turn = Some(end_turn);
            }
            let normalized = response
                .map(|response| normalize_terminal_response(response, request_service_tier));
            mapped.insert("type", JsonValue::from("response.completed"));
            match normalized {
                Some(response) => mapped.insert("response", response),
                // `{...event, response: undefined}` leaves the member present with no value in
                // JavaScript; the machine reads it as absent either way, so the object has none.
                None => {
                    mapped.remove("response");
                }
            }
            Ok(MappedEvent::Terminal(JsonValue::Object(mapped)))
        }
        _ => Ok(MappedEvent::Forward(event.clone())),
    }
}

/// `{...response, status: normalizeCodexStatus(status), service_tier: resolved}`.
fn normalize_terminal_response(
    response: &JsonValue,
    request_service_tier: Option<ServiceTier>,
) -> JsonValue {
    let mut normalized = response.as_object().cloned().unwrap_or_default();
    let status = normalize_codex_status(response.get("status").and_then(JsonValue::as_str));
    normalized.insert(
        "status",
        match status {
            Some(status) => JsonValue::from(status),
            None => JsonValue::Null,
        },
    );
    let response_service_tier = response.get("service_tier").and_then(JsonValue::as_str);
    if let Some(tier) = resolve_codex_service_tier(response_service_tier, request_service_tier) {
        normalized.insert("service_tier", JsonValue::from(tier));
    }
    JsonValue::Object(normalized)
}

/// `resolveCodexServiceTier`: `default` means "the tier the request asked for".
///
/// Without this, a `flex` request answered with `service_tier: "default"` would be priced at the
/// standard rate and the message's cost would be wrong.
#[must_use]
pub fn resolve_codex_service_tier(
    response_service_tier: Option<&str>,
    request_service_tier: Option<ServiceTier>,
) -> Option<String> {
    if response_service_tier == Some("default")
        && matches!(
            request_service_tier,
            Some(ServiceTier::Flex | ServiceTier::Priority)
        )
    {
        return request_service_tier.map(|tier| service_tier_name(tier).to_string());
    }
    response_service_tier
        .map(str::to_string)
        .or_else(|| request_service_tier.map(|tier| service_tier_name(tier).to_string()))
}

/// The `response.create` frame a WebSocket request sends.
///
/// `JSON.stringify({ type: "response.create", ...requestBody })`: `type` comes first because the
/// literal names it before spreading the body, and a body member of the same name would replace it in
/// place. The body never has one.
#[must_use]
pub(crate) fn websocket_request_frame(body: &JsonObject) -> String {
    let mut frame = JsonObject::new();
    frame.insert("type", JsonValue::from("response.create"));
    for (key, value) in body.iter() {
        frame.insert(key, value.clone());
    }
    JsonValue::Object(frame).to_json_text()
}
