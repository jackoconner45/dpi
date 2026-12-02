// `isRetryableAssistantError`: whether a failed message is a transient provider failure.
//
// This is the classifier `retryAssistantCall` consults, and the same function the original exports
// from `utils/retry.ts`. It is two compiled patterns and three tests:
//
//   1. not an `error` stop, or no message, is not retryable;
//   2. a **terminal** pattern - account, quota and billing exhaustion - vetoes everything;
//   3. a **transient** pattern has to match.
//
// The veto comes first because several account limits say "rate limit" while meaning "you are out
// of quota until the month resets", so a text that matches both must be terminal. That ordering is
// the whole reason the two lists are separate.
//
// The patterns are the original's, verbatim, including their `i` flag and their lookarounds, and
// [`crate::pattern`] executes the subset they use. Keeping the source text means a reader can diff
// it against `packages/ai/src/utils/retry.ts`; rebuilding the rules as substring tests does not work,
// because the patterns are anchor-sensitive (`(?<![a-z0-9])503(?![a-z0-9])` is not `contains "503"`)
// and because `.` inside `rate.?limit` is a required-then-optional character rather than a literal.
//
// A text is tested after no trimming or normalisation: the original tests `errorMessage` as it
// stands, and a pattern with `\s*` absorbs spacing where the author wanted it to.

use dpi_ai_core::{AssistantMessage, StopReason};

use crate::pattern::Pattern;

/// The terminal patterns, joined with `|` as `buildProviderErrorPattern` does.
///
/// `NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN`, verbatim, comments from the original.
const NON_RETRYABLE_SOURCE: &str = concat!(
    // OpenCode Go/free-tier limits returned as 429 JSON error types by OpenCode's
    // Zen API. These are subscription/account limits, not transient throttles.
    "GoUsageLimitError",
    "|",
    "FreeUsageLimitError",
    "|",
    // OpenCode Go subscription-limit text asks users to enable available-balance
    // usage after rolling/weekly/monthly limits are reached.
    "Monthly usage limit reached",
    "|",
    "available balance",
    "|",
    // Generic quota/budget/billing exhaustion. `insufficient_quota` is OpenAI's
    // quota/billing error code; the other strings cover common gateway wording.
    "insufficient_quota",
    "|",
    "out of budget",
    "|",
    "quota exceeded",
    "|",
    "billing",
    "|",
    // Sign in with ChatGPT: the subscription's shared usage limit, which resets
    // after hours rather than seconds.
    "subscription_sharing_usage_limit_exceeded",
    "|",
    // Sign in with ChatGPT on a ChatGPT Business plan: a usage limit set by the
    // workspace admin. Only the admin can raise it.
    "subscription_sharing_workplace_individual_usage_limit_exceeded",
    "|",
    // Zhipu/Z.ai (open.bigmodel.cn) error code 1308: the plan's usage limit is
    // reached, sent as HTTP 429. It resets after hours, not seconds.
    r#""code"\s*:\s*"?1308(?![0-9])"#,
);

/// The transient patterns, joined with `|`.
///
/// `RETRYABLE_PROVIDER_ERROR_PATTERN`, verbatim. The source's own comments are kept where they say
/// why a spelling is listed, because each one is a provider behaviour rather than a synonym.
const RETRYABLE_SOURCE: &str = concat!(
    // Generic provider load, HTTP status, and server-side transient failures.
    "overloaded",
    "|server_busy",
    "|servers are currently busy",
    "|currently experiencing high demand",
    "|model is at capacity",
    // A request that waited too long in the provider's queue, e.g. sference's "waited 73.4s in
    // queue, reaching this model's admission ceiling of 60s; retry after the hinted delay".
    "|admission ceiling",
    "|rate.?limit",
    "|too many requests",
    // OpenAI 429 `slow_down` (Codex) and Alibaba Qwen throttle wording.
    "|rate increased too quickly",
    // Status codes must not be part of a longer word or number, e.g. a request id or byte count.
    // 520, 524 and 525 are Cloudflare's: an unknown error, a timeout, and a failed TLS
    // handshake between Cloudflare and the provider's origin, usually while it restarts.
    r#"|(?<![a-z0-9])(?:429|500|502|503|504|520|524|525)(?![a-z0-9])"#,
    // Also matches "The service is temporarily unavailable".
    "|service.?(?:is.?)?(?:temporarily.?)?unavailable",
    // Gateway wording such as "The provider is temporarily unavailable. Retry shortly."
    // "temporarily" is required: a plain "provider unavailable" is often a lasting routing error.
    "|provider.?(?:is.?)?temporarily.?unavailable",
    "|server.?error",
    "|internal.?error",
    // Wrapper/provider text for transient upstream failures, including OpenRouter
    // "Provider returned error" responses and gateway wording such as
    // "The upstream provider returned an error".
    "|provider.?returned.?(?:an.?)?error",
    // Anthropic's internal error, which it sends as HTTP 500 before streaming and as an event
    // without a status once the stream has started, e.g. {"type":"error","error":{"type":
    // "api_error","message":"Unable to complete this request right now. Please try again."}}.
    // Gateways that copy Anthropic's format use it for their own upstream failures as well.
    r#"|"type"\s*:\s*"api_error""#,
    "|exceeded request buffer limit while retrying upstream",
    // Gateway failure relaying the upstream response stream, sent as an OpenAI
    // Responses `response.failed` event without an error code.
    "|unable to forward upstream",
    // Other gateway upstream failures relayed as `response.failed` error codes.
    "|upstream.?request.?failed",
    "|upstream_stream_read_error",
    "|stream was interrupted",
    "|http/?2 stream failed",
    // Network, proxy, and fetch transport failures. This includes OpenAI Codex
    // raw-fetch failures such as "upstream connect", "connection refused", and
    // "reset before headers", plus OpenRouter connection drops.
    "|network.?error",
    "|connection.?error",
    "|connection.?refused",
    "|connection.?lost",
    // A gateway's mid-stream drop, e.g. "Connection closed.".
    "|connection.?closed",
    "|other side closed",
    "|fetch failed",
    // node-fetch system errors, e.g. the Google ADC OAuth token refresh used by
    // google-vertex. The reason is often empty.
    r"|request to \S+ failed, reason:",
    "|getaddrinfo",
    // Bare Node socket error codes, e.g. "read ECONNRESET", "write EPIPE", or
    // "connect ETIMEDOUT 1.2.3.4:443" when a transport reports only the code.
    // The codes must not be part of a longer identifier.
    "|(?<![a-z0-9_])(?:ECONNRESET|ECONNABORTED|ECONNREFUSED|ETIMEDOUT|EPIPE)(?![a-z0-9_])",
    "|connection reset by peer",
    "|ENOTFOUND",
    "|EAI_AGAIN",
    "|upstream.?connect",
    "|reset before headers",
    "|socket hang up",
    "|socket connection was closed",
    "|timed? out",
    "|timeout",
    "|terminated",
    // WebSocket transports can report close/error text instead of HTTP/fetch text.
    "|websocket.?closed",
    "|websocket.?error",
    // Codex 60-minute WebSocket lifetime limit, as code `websocket_connection_limit_reached` or as
    // text "Responses websocket connection limit reached". A retry opens a fresh connection.
    "|websocket.?connection.?limit.?reached",
    // Premature stream endings from SDKs and transports. Anthropic can throw
    // "stream ended without ..." and "Anthropic stream ended before message_stop";
    // Bedrock/Smithy can throw an HTTP/2 no-response error.
    "|ended without",
    "|stream ended before message_stop",
    "|stream ended before a terminal response event",
    "|http2 request did not get a response",
    // An OpenAI-compatible stream that ended with `finish_reason: "error"`, which OpenRouter
    // sends when its provider fails mid-stream; see `mapStopReason` in openai-completions.ts.
    "|provider finish_reason: error",
    // Mistral's `finish_reason: "error"` for a transient server failure; see `mapChatStopReason`
    // in mistral-conversations.ts.
    "|provider stopped with: error",
    // OpenRouter: "Provider returned an empty response", and its wrapper for a provider that
    // gave up, e.g. "Upstream error from Relace: The model stopped before completing the response."
    "|returned an empty response",
    "|stopped before completing the response",
    // Codex CLI mid-stream disconnect, relayed by proxies that wrap the Codex CLI,
    // e.g. "stream disconnected before completion: stream closed before response.completed".
    "|stream disconnected before completion",
    // Magpie gateway relaying a dropped upstream Anthropic stream, e.g.
    // "Claude Code's stream from Anthropic was cut short after the reply had begun".
    "|cut short after the reply had begun",
    // Gateway mid-stream failures relayed as SSE `event: error` frames without a
    // status code, e.g. "The provider ended the response before it was complete."
    "|ended the response before it was complete",
    "|connection to the provider was reset",
    "|reported a failure while generating the response",
    // Node ERR_HTTP2_STREAM_CANCEL: the HTTP/2 session died before the request was
    // sent, e.g. after the Bedrock SDK's 5-minute session timeout.
    "|pending stream has been canceled",
    // Provider-requested retry delay cap failures should flow through the outer
    // retry policy so callers can surface/abort the backoff.
    "|retry delay",
    // Explicit retry guidance emitted mid-stream by OpenAI Responses and Bedrock
    // stream exceptions.
    "|you can retry your request",
    "|try your request again",
    "|please retry your request",
    // recursive: "Unable to process request. Repeat the request later."
    "|repeat the request later",
    // gRPC based providers (e.g. NVIDIA NIM)
    "|ResourceExhausted",
    // Sign in with ChatGPT: usage or user data temporarily unavailable. Usage
    // failures can arrive mid-stream without an HTTP 503 in the message.
    "|subscription_sharing_usage_unavailable",
    "|subscription_sharing_user_unavailable",
);

/// The two patterns, compiled once per process.
///
/// A `Regexp` is built once when the original's module loads; these are built once on first use.
/// Compilation cannot fail (the sources are checked by this crate's tests), so a failure would be a
/// programming error rather than a runtime condition.
fn non_retryable_pattern() -> &'static Pattern {
    use std::sync::OnceLock;
    static PATTERN: OnceLock<Pattern> = OnceLock::new();
    PATTERN
        .get_or_init(|| Pattern::new(NON_RETRYABLE_SOURCE).expect("the terminal pattern compiles"))
}

fn retryable_pattern() -> &'static Pattern {
    use std::sync::OnceLock;
    static PATTERN: OnceLock<Pattern> = OnceLock::new();
    PATTERN.get_or_init(|| Pattern::new(RETRYABLE_SOURCE).expect("the transient pattern compiles"))
}

/// Whether a failed assistant message looks like a transient provider or transport error.
///
/// Does not implement retry policy: a caller handles context overflow first, then applies its own
/// budget, backoff and reporting. [`crate::assistant_retry::retry_assistant_call`] is that caller.
#[must_use]
pub fn is_retryable_assistant_error(message: &AssistantMessage) -> bool {
    if message.stop_reason != StopReason::Error {
        return false;
    }
    let Some(text) = message.error_message.as_deref() else {
        return false;
    };
    // The empty string matches neither pattern, so it needs no special case: `""` is not an error
    // message the original retries either.
    if non_retryable_pattern().is_match(text) {
        return false;
    }
    retryable_pattern().is_match(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::JsNumber;

    fn error(text: &str) -> AssistantMessage {
        let mut message = AssistantMessage::pending(
            dpi_ai_core::Api::from("openai-completions"),
            dpi_ai_core::ProviderId::from("openai"),
            "m",
            JsNumber::new(0.0),
        );
        message.stop_reason = StopReason::Error;
        message.error_message = Some(text.to_string());
        message
    }

    #[test]
    fn the_patterns_compile() {
        assert!(Pattern::new(NON_RETRYABLE_SOURCE).is_ok());
        assert!(Pattern::new(RETRYABLE_SOURCE).is_ok());
    }

    #[test]
    fn a_quota_limit_vetoes_a_transient_phrase() {
        // `429` is retryable on its own; `insufficient_quota` makes it terminal.
        assert!(is_retryable_assistant_error(&error(
            "429 too many requests"
        )));
        assert!(!is_retryable_assistant_error(&error(
            "429 insufficient_quota: you exceeded your quota"
        )));
        assert!(!is_retryable_assistant_error(&error(
            "model is at capacity, insufficient_quota"
        )));
    }

    #[test]
    fn only_an_error_stop_with_a_message_is_considered() {
        let mut message = error("overloaded");
        message.stop_reason = StopReason::Stop;
        assert!(!is_retryable_assistant_error(&message));
        let mut message = error("");
        message.error_message = None;
        assert!(!is_retryable_assistant_error(&message));
        assert!(!is_retryable_assistant_error(&error("")));
    }

    #[test]
    fn a_status_code_must_stand_alone() {
        assert!(is_retryable_assistant_error(&error(
            "503 Service Unavailable"
        )));
        assert!(!is_retryable_assistant_error(&error("error 5030")));
        assert!(!is_retryable_assistant_error(&error("request id 4291")));
    }

    #[test]
    fn the_temporarily_wording_is_required_for_a_provider_outage() {
        assert!(is_retryable_assistant_error(&error(
            "The provider is temporarily unavailable. Retry shortly."
        )));
        // A plain "provider unavailable" is often a lasting routing error, so it is not retryable.
        assert!(!is_retryable_assistant_error(&error(
            "provider unavailable"
        )));
    }
}
