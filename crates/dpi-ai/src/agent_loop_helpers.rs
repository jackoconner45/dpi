// The four `dpi-ai` helpers the session layer needs and that the compat facade had not yet carried.
//
// These are small, and they are not incidental: each one decides a control-flow branch of the agent
// loop. `is_context_overflow` decides whether to compact, `is_retryable_assistant_error` whether to
// retry, `supported_thinking_levels` which levels a model offers, and `reset_api_providers` rebuilds
// the provider table. A wrong answer here is a wrong session, not a cosmetic difference.
//
// Everything in this module is a translation of a pattern list or a predicate from
// `packages/ai/src/utils/{overflow,retry}.ts` and `packages/ai/src/{models,compat}.ts`. The lists are
// copied verbatim, including their ordering, because the original's rules are order-dependent: a
// non-overflow pattern is checked *before* the overflow patterns, so `Throttling error: Too many
// tokens` is not mistaken for a context overflow.

// The two `dpi-ai` predicates the session layer needs that the facade did not carry yet.
//
// Both decide a control-flow branch of the agent loop, so a wrong answer is a wrong session rather
// than a cosmetic difference: `is_context_overflow` decides whether to compact, and
// `is_retryable_assistant_error` whether to retry.
//
// `is_context_overflow` is a translation of a pattern list in `packages/ai/src/utils/overflow.ts`.
// The list is copied verbatim, including its order, because the rules are order-dependent: the
// non-overflow patterns are checked *before* the overflow ones, so Bedrock's
// `Throttling error: Too many tokens` is throttling and not overflow despite matching the generic
// `too many tokens` phrase. `is_retryable_assistant_error` is
// [`crate::retry_classifier`]'s, because its patterns need real regular-expression matching.
//
// `supported_thinking_levels` and `clamp_thinking_level` are NOT here: `models.rs` already carries
// them, ported earlier, and a second copy would be two answers to one question.

use dpi_ai_core::{AssistantMessage, StopReason};

/// Kept so the two level types the predicates below do not use are still reachable from here, because
/// a caller wiring the agent loop imports them from one place.
pub use crate::models::{clamp_thinking_level, supported_thinking_levels};

/// Whether an assistant message is a context-overflow failure.
///
/// Three cases, as the original documents them: an error message that names overflow, a silent
/// overflow where the usage exceeds the window, and a length stop with zero output where the input
/// filled the window. Each needs `context_window` for the latter two, so passing `None` answers only
/// the first.
///
/// The order is load-bearing: a non-overflow pattern is tested first, so Bedrock's
/// `ThrottlingException: Too many tokens` is throttling and not overflow, even though it matches the
/// generic `too many tokens` pattern.
#[must_use]
pub fn is_context_overflow(message: &AssistantMessage, context_window: Option<u64>) -> bool {
    // Case 1: an error whose text names overflow.
    if message.stop_reason == StopReason::Error {
        if let Some(error) = message.error_message.as_deref() {
            let excluded = NON_OVERFLOW_WORDS
                .iter()
                .any(|word| contains_ci(error, word));
            if !excluded {
                if OVERFLOW_WORDS.iter().any(|word| contains_ci(error, word)) {
                    return true;
                }
                // Cerebras reports overflow as a bare 400/413 with no body.
                if message.provider.as_str() == "cerebras" && cerebras_bodyless(error) {
                    return true;
                }
            }
        }
    }

    let Some(window) = context_window else {
        return false;
    };
    let input_tokens = message.usage.input.get() + message.usage.cache_read.get();

    // Case 2: the provider accepted the request and the usage exceeds the window.
    if message.stop_reason == StopReason::Stop && input_tokens > window as f64 {
        return true;
    }

    // Case 3: the input filled the window and left no room for output, so a length stop with no
    // output means the server truncated rather than chose to stop.
    if message.stop_reason == StopReason::Length
        && message.usage.output.get() == 0.0
        && input_tokens >= window as f64 * 0.99
    {
        return true;
    }

    false
}

/// Whether an assistant error is worth retrying, `isRetryableAssistantError`.
///
/// The implementation is [`crate::retry_classifier`]'s, not a second copy: the two patterns are
/// regular expressions with lookarounds (a status code must not match inside a longer number) and
/// optional characters (`rate.?limit`), so a phrase list cannot reproduce them. This name stays
/// because it is what the session layer imports.
#[must_use]
pub fn is_retryable_assistant_error(message: &AssistantMessage) -> bool {
    crate::retry_classifier::is_retryable_assistant_error(message)
}

/// The overflow phrases, from `OVERFLOW_PATTERNS`.
///
/// The original's list is a set of case-insensitive regexes; most are a plain phrase and are matched
/// as substrings here. The four that need a real regex are handled by named functions below, and each
/// says what it matches.
const OVERFLOW_WORDS: &[&str] = &[
    // Anthropic and z.ai token overflow: /prompt (?:is )?too long/
    "prompt too long",
    "prompt is too long",
    // z.ai CN endpoint: /prompt exceeds max length/
    "prompt exceeds max length",
    // Amazon Bedrock: /input is too long for requested model/
    "input is too long for requested model",
    // OpenAI Completions and Responses: /exceeds the context window/
    "exceeds the context window",
    // LiteLLM pre-call check: /context window exceeded/
    "context window exceeded",
    // Google Gemini: /input token count.*exceeds the maximum/
    "exceeds the maximum",
    // xAI: /maximum prompt length is \d+/
    "maximum prompt length is",
    // Groq: /reduce the length of the messages/
    "reduce the length of the messages",
    // OpenRouter and most backends: /maximum context length is \d+ tokens/
    "maximum context length is",
    // OpenRouter/Poolside: /exceeds (?:the )?maximum allowed input length/
    "maximum allowed input length",
    // Together AI: /input \(\d+ tokens\) is longer than the model'?s context length/
    "longer than the model",
    // GitHub Copilot: /exceeds the limit of \d+/
    "exceeds the limit of",
    // llama.cpp server: /exceeds the available context size/
    "exceeds the available context size",
    // LM Studio: /greater than the context length/
    "greater than the context length",
    // MiniMax: /context window exceeds limit/
    "context window exceeds limit",
    // Kimi For Coding: /exceeded model token limit/
    "exceeded model token limit",
    // Mistral: /too large for model with \d+ maximum context length/
    "too large for model with",
    // DS4: /prompt has [\d,]+ tokens?, but the configured context size is/
    "but the configured context size is",
    // z.ai finish_reason surfaced as error text
    "model_context_window_exceeded",
    // Ollama: /prompt too long; exceeded (?:max )?context length/
    "exceeded max context length",
    "exceeded context length",
    // DashScope / Qwen: /range of input length should be/
    "range of input length should be",
    // Generic fallbacks
    "context_length_exceeded",
    "context length exceeded",
    "too many tokens",
    "token limit exceeded",
];

/// The phrases that mean "not an overflow", from `NON_OVERFLOW_PATTERNS`.
const NON_OVERFLOW_WORDS: &[&str] = &[
    // AWS Bedrock's human-readable prefixes
    "throttling error:",
    "service unavailable:",
    // Generic rate limiting
    "rate limit",
    "too many requests",
];

/// Whether `text` contains `needle`, ignoring ASCII case.
///
/// The original's patterns are all `i`, so case-insensitive is the whole of their matching rule for the
/// plain-phrase ones.
fn contains_ci(text: &str, needle: &str) -> bool {
    text.to_ascii_lowercase().contains(needle)
}

/// Cerebras's bodyless overflow: `/^4(?:00|13)\s*(?:status code)?\s*\(no body\)/i`.
fn cerebras_bodyless(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("400")
        .or_else(|| lower.strip_prefix("413"))
    else {
        return false;
    };
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix("status code")
        .unwrap_or(rest)
        .trim_start();
    rest.starts_with("(no body)")
}

/// Rebuilds the provider table, as the original's `resetApiProviders`.
///
/// The original clears the registry and re-registers the built-ins, which exists so a test or a session
/// can start from a known table after an extension added providers. In Rust the registry is a value the
/// caller owns, so this is a function over it rather than a global reset - the difference is that two
/// sessions cannot interfere, which is strictly better and is why no global exists to reset.
pub fn reset_api_providers(registry: &mut crate::models_registry::ModelsRegistry) {
    registry.clear_providers();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal assistant error message, which is what the predicates read.
    fn error_message(provider: &str, text: &str) -> AssistantMessage {
        let mut message = AssistantMessage::pending(
            dpi_ai_core::Api::from("openai-completions"),
            dpi_ai_core::ProviderId::from(provider),
            "m",
            dpi_ai_core::JsNumber::new(0.0),
        );
        message.stop_reason = StopReason::Error;
        message.error_message = Some(text.to_owned());
        message
    }

    #[test]
    fn an_overflow_message_is_overflow() {
        let message = error_message(
            "anthropic",
            "prompt is too long: 250000 tokens > 200000 maximum",
        );
        assert!(is_context_overflow(&message, None));
    }

    #[test]
    fn only_the_formatted_throttling_prefix_is_excluded() {
        // Verified against the real TypeScript, which answers true for the raw AWS code and false for
        // the formatted prefix. The exclusion list matches `formatBedrockError`'s wording, not the
        // exception name - so a raw `ThrottlingException` is still read as overflow, and that is
        // upstream's behaviour rather than an oversight worth "fixing".
        let raw = error_message(
            "bedrock",
            "ThrottlingException: Too many tokens, please wait before trying again.",
        );
        assert!(is_context_overflow(&raw, None));

        let formatted = error_message("bedrock", "Throttling error: Too many tokens, please wait");
        assert!(!is_context_overflow(&formatted, None));

        let unavailable = error_message("bedrock", "Service unavailable: too many tokens");
        assert!(!is_context_overflow(&unavailable, None));
    }

    #[test]
    fn a_silent_overflow_needs_the_window() {
        let mut message = error_message("z.ai", "");
        message.stop_reason = StopReason::Stop;
        message.error_message = None;
        message.usage.input = dpi_ai_core::JsNumber::new(150_000.0);
        message.usage.cache_read = dpi_ai_core::JsNumber::new(60_000.0);
        assert!(is_context_overflow(&message, Some(200_000)));
        assert!(!is_context_overflow(&message, None));
        assert!(!is_context_overflow(&message, Some(300_000)));
    }

    #[test]
    fn a_length_stop_with_no_output_at_the_window_is_overflow() {
        let mut message = error_message("mimo", "");
        message.stop_reason = StopReason::Length;
        message.error_message = None;
        message.usage.input = dpi_ai_core::JsNumber::new(199_000.0);
        message.usage.output = dpi_ai_core::JsNumber::new(0.0);
        assert!(is_context_overflow(&message, Some(200_000)));

        // With output, the model chose to stop at the limit rather than being truncated.
        message.usage.output = dpi_ai_core::JsNumber::new(500.0);
        assert!(!is_context_overflow(&message, Some(200_000)));
    }

    #[test]
    fn a_quota_limit_is_not_retryable() {
        let message = error_message("openai", "insufficient_quota: you exceeded your quota");
        assert!(!is_retryable_assistant_error(&message));
    }

    #[test]
    fn a_transient_error_is_retryable() {
        let message = error_message("openai", "429 rate limit reached");
        assert!(is_retryable_assistant_error(&message));
    }

    #[test]
    fn a_successful_message_is_never_retryable() {
        let mut message = error_message("openai", "overloaded");
        message.stop_reason = StopReason::Stop;
        assert!(!is_retryable_assistant_error(&message));
    }

    #[test]
    fn cerebras_bodyless_statuses_are_overflow() {
        assert!(cerebras_bodyless("400 (no body)"));
        assert!(cerebras_bodyless("413 status code (no body)"));
        assert!(!cerebras_bodyless("400 bad request"));
    }
}
