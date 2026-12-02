// The lazy stream wrapper: `api/lazy.ts`.
//
// A provider module loads on first use. A stream therefore has to be returned *synchronously* while
// auth resolution or a module import happens behind it, and a failure in that setup has to arrive as
// a normal terminal `error` event rather than a thrown exception - otherwise a caller waiting on the
// stream would hang, which is the whole reason this exists.
//
// Two things here are the contract and are measured from the original:
//
//   1. **The failure message's shape.** `errorMessage` is `error.message` for an `Error`, else
//      `String(error)`. Measured across the values a setup function can actually throw:
//
//          new Error("load failed")  -> "load failed"
//          "plain string"            -> "plain string"
//          42                        -> "42"
//          null                      -> "null"
//          { code: "x" }             -> "[object Object]"
//
//      The `null` and object rows matter: `String(null)` is `"null"`, not `""`, and a plain object
//      has no `message` so it stringifies to `"[object Object]"`. A port that used `Option::unwrap_or
//      ("")` or Debug formatting would diverge on both.
//   2. **The reason.** A setup failure is `aborted` when the caller's signal fired and `error`
//      otherwise, so a cancelled request is not reported as a provider failure.
//
// The message body is an assistant message with empty content and an all-zero usage record, carrying
// the model's `api`, `provider` and `id` and the time setup started - not the time it failed, so the
// reported timestamp is when the caller asked.

use dpi_ai_core::message::AssistantMessage;
use dpi_ai_core::{ErrorReason, JsNumber, StopReason};

/// The setup-failure message: empty content, zero usage, the stop reason and the message.
///
/// `error` is the already-stringified text, which [`setup_error_text`] produces from whatever the
/// setup function threw.
#[must_use]
pub fn setup_error_message(
    api: dpi_ai_core::ids::Api,
    provider: dpi_ai_core::ids::ProviderId,
    model: String,
    stop_reason: StopReason,
    error_text: String,
    timestamp: f64,
) -> AssistantMessage {
    let mut message = AssistantMessage::pending(api, provider, model, JsNumber::new(timestamp));
    message.stop_reason = stop_reason;
    message.error_message = Some(error_text);
    message
}

/// `error instanceof Error ? error.message : String(error)`.
///
/// A thrown `Error` contributes its message; anything else is stringified the way JavaScript does,
/// which is why `None` becomes `"null"` and an object becomes `"[object Object]"` rather than being
/// dropped or Debug-formatted.
#[must_use]
pub fn setup_error_text(error: &ThrownValue) -> String {
    match error {
        ThrownValue::Message(message) => message.clone(),
        ThrownValue::Text(text) => text.clone(),
        ThrownValue::Number(number) => format_js_value(*number),
        ThrownValue::Null => "null".to_string(),
        ThrownValue::Undefined => "undefined".to_string(),
        ThrownValue::Object => "[object Object]".to_string(),
    }
}

/// What a setup function can throw, as far as the message shape cares.
#[derive(Clone, Debug, PartialEq)]
pub enum ThrownValue {
    /// An `Error`, whose `message` is used.
    Message(String),
    /// A string, used verbatim.
    Text(String),
    /// A number, stringified.
    Number(f64),
    /// `null`, which stringifies to `"null"`.
    Null,
    /// `undefined`, which stringifies to `"undefined"`.
    Undefined,
    /// A plain object with no `message`, which stringifies to `"[object Object]"`.
    Object,
}

/// JavaScript's `String(number)`: integral values print without a fractional part.
fn format_js_value(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}

/// `createSetupErrorMessage`'s reason: `aborted` when the caller cancelled, else `error`.
#[must_use]
pub fn setup_stop_reason(aborted: bool) -> StopReason {
    if aborted {
        StopReason::Aborted
    } else {
        StopReason::Error
    }
}

/// The `error` event's `reason`, matching the stop reason.
#[must_use]
pub fn setup_error_reason(stop_reason: StopReason) -> ErrorReason {
    if stop_reason == StopReason::Aborted {
        ErrorReason::Aborted
    } else {
        ErrorReason::Error
    }
}

/// Which terminal event carries the result the stream ends with.
///
/// `forwardStream` takes the result from the last `done`/`error` event it saw, and only falls back to
/// the source's own `result()` when no terminal event carried a message.
///
/// This comment previously said the source's `result()` *overrides* the terminal event. Measured
/// against the real `lazyStream`, it does not: `push` records the terminal event's message as the
/// stream's result, and `end` will not replace an existing one, so `push(done:A)` then `end(B)`
/// yields `A`. The source's result is a fallback for a stream whose events were all non-terminal -
/// measured as an event-less source with a `result()` yielding that result, and a source with both
/// yielding the event's message. See `lazy_stream.rs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultSource {
    /// The source exposes `result()`: ask it after draining, and use that.
    SourceResult,
    /// No `result()`: use the message carried by the last terminal event.
    LastTerminalEvent,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every measured row.
    #[test]
    fn the_measured_error_texts() {
        let table: &[(ThrownValue, &str)] = &[
            (
                ThrownValue::Message("load failed".to_string()),
                "load failed",
            ),
            (
                ThrownValue::Text("plain string".to_string()),
                "plain string",
            ),
            (ThrownValue::Number(42.0), "42"),
            (ThrownValue::Null, "null"),
            (ThrownValue::Object, "[object Object]"),
            (ThrownValue::Undefined, "undefined"),
        ];
        for (thrown, expected) in table {
            assert_eq!(setup_error_text(thrown), *expected, "{thrown:?}");
        }
    }

    /// `String(null)` is `"null"`, not empty: a port that defaulted a missing message to `""` would
    /// report a blank failure, which is what this pins.
    #[test]
    fn a_null_failure_is_not_a_blank_message() {
        assert_eq!(setup_error_text(&ThrownValue::Null), "null");
        assert_ne!(setup_error_text(&ThrownValue::Null), "");
    }

    #[test]
    fn a_number_is_stringified_without_a_fraction() {
        assert_eq!(setup_error_text(&ThrownValue::Number(42.0)), "42");
        assert_eq!(setup_error_text(&ThrownValue::Number(-7.0)), "-7");
        assert_eq!(setup_error_text(&ThrownValue::Number(1.5)), "1.5");
    }

    #[test]
    fn a_cancelled_setup_reports_aborted() {
        assert_eq!(setup_stop_reason(true), StopReason::Aborted);
        assert_eq!(setup_stop_reason(false), StopReason::Error);
        assert_eq!(
            setup_error_reason(StopReason::Aborted),
            ErrorReason::Aborted
        );
        assert_eq!(setup_error_reason(StopReason::Error), ErrorReason::Error);
    }

    #[test]
    fn the_message_carries_the_model_and_zero_usage() {
        let message = setup_error_message(
            dpi_ai_core::ids::Api::from("openai-completions"),
            dpi_ai_core::ids::ProviderId::from("openai"),
            "m-1".to_string(),
            StopReason::Error,
            "load failed".to_string(),
            1234.0,
        );
        assert_eq!(message.api.as_str(), "openai-completions");
        assert_eq!(message.provider.as_str(), "openai");
        assert_eq!(message.model, "m-1");
        assert_eq!(message.stop_reason, StopReason::Error);
        assert_eq!(message.error_message.as_deref(), Some("load failed"));
        assert_eq!(message.timestamp.get(), 1234.0);
        assert!(message.content.is_empty(), "no content");
        assert_eq!(message.usage.total_tokens.get(), 0.0, "zero usage");
        assert_eq!(message.usage.cost.total.get(), 0.0);
    }
}
