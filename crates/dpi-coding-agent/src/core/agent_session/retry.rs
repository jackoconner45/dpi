// Auto-retry: which failures are worth repeating, how long to wait, and when to stop.
//
// Four decisions, and the original makes each one somewhere else:
//
//   * **Is it retryable?** `isRetryableAssistantError`, minus the context-overflow case: an overflow is
//     handled by compaction, and retrying it unchanged would fail the same way. That subtraction is
//     here rather than in `dpi-ai` because it depends on the model's window, which only the session knows.
//   * **How long?** `retryDelayMs`: `baseDelayMs * 2^(attempt-1)`, capped at `maxAgentDelayMs`.
//   * **Should it retry at all?** Enabled, and the attempt counter below the policy's limit.
//   * **What happens to the failed attempt?** It stays in the raw transcript but leaves the model's
//     context, because the retry repeats it: leaving it in would ask the model to answer a message that
//     already has a failure attached.
//
// ## Why the counter resets on success but not on failure
//
// `_retryAttempt` counts consecutive failures, and it is reset the moment a *successful* assistant
// message arrives - not at the start of a turn. A turn with two requests (a tool call, then the answer)
// must not spend two attempts of the budget on one transient failure each, and it must not carry the
// first failure's attempt count into the second request's backoff. So the reset is on the message, and
// `auto_retry_end { success: true }` is emitted there rather than at the end of the run.

use dpi_ai_core::{AssistantMessage, Model};

use crate::core::agent_session::seams::RetrySettings;

/// Whether a failed message is retryable, `_isRetryableError`.
///
/// The overflow check comes first, and it needs the message's own model when it has one: a message that
/// came from another model must be judged against *that* model's window, or a small-window model's
/// usage would look fine against the current large-window one.
#[must_use]
pub fn is_retryable(
    message: &AssistantMessage,
    message_model: Option<&Model>,
    selected_model: Option<&Model>,
) -> bool {
    let window = message_model
        .or(selected_model)
        .map_or(0.0, |model| model.context_window.get());
    if dpi_ai::agent_loop_helpers::is_context_overflow(message, Some(window as u64)) {
        return false;
    }
    dpi_ai::agent_loop_helpers::is_retryable_assistant_error(message)
}

/// What a retry attempt decided.
#[derive(Clone, Debug, PartialEq)]
pub enum RetryDecision {
    /// Do not retry: disabled, exhausted, or not an error.
    Stop,
    /// Retry after `delay_ms`.
    Retry {
        /// The attempt number, one-based.
        attempt: u32,
        /// How many attempts the policy allows.
        max_attempts: u32,
        /// The backoff.
        delay_ms: f64,
        /// The error a UI shows.
        error_message: String,
    },
}

/// Decides the next attempt, `_prepareRetry`'s body.
///
/// `attempt` is the count of failures already retried, so the first retry is attempt 1. A policy that
/// allows three retries answers attempts 1, 2 and 3 and then stops; the counter is left at the number
/// of attempts actually made, which is what the final failure event reports.
#[must_use]
pub fn prepare(settings: RetrySettings, attempt: u32, message: &AssistantMessage) -> RetryDecision {
    if !settings.enabled {
        return RetryDecision::Stop;
    }
    let attempt = attempt.saturating_add(1);
    if attempt > settings.max_retries {
        return RetryDecision::Stop;
    }
    RetryDecision::Retry {
        attempt,
        max_attempts: settings.max_retries,
        delay_ms: settings.delay_ms(attempt),
        error_message: message
            .error_message
            .clone()
            .unwrap_or_else(|| "Unknown error".to_owned()),
    }
}

/// Whether an `agent_end` will be followed by a retry, `_willRetryAfterAgentEnd`.
///
/// Asked while emitting `agent_end`, so a UI can say "retrying" instead of "done". The answer reads the
/// last assistant message of the run, because a run may end with a trailing tool result the model never
/// answered.
#[must_use]
pub fn will_retry_after_end(
    settings: RetrySettings,
    attempt: u32,
    abort_requested: bool,
    messages: &[dpi_agent::AgentMessage],
    message_model: Option<&Model>,
    selected_model: Option<&Model>,
) -> bool {
    if abort_requested || !settings.enabled || attempt >= settings.max_retries {
        return false;
    }
    messages
        .iter()
        .rev()
        .find_map(|message| message.as_assistant())
        .is_some_and(|message| is_retryable(message, message_model, selected_model))
}

/// The reason a retry was cancelled, for `auto_retry_end`.
#[must_use]
pub fn cancelled_message() -> &'static str {
    "Retry cancelled"
}

#[cfg(test)]
mod tests {
    use super::*;
    use dpi_ai_core::{Api, JsNumber, ProviderId, StopReason};

    fn settings(max_retries: u32) -> RetrySettings {
        RetrySettings {
            enabled: true,
            max_retries,
            base_delay_ms: 1000.0,
            max_agent_delay_ms: 60_000.0,
        }
    }

    fn error(text: &str) -> AssistantMessage {
        let mut message = AssistantMessage::pending(
            Api::from("openai-completions"),
            ProviderId::from("openai"),
            "m",
            JsNumber::new(0.0),
        );
        message.stop_reason = StopReason::Error;
        message.error_message = Some(text.to_owned());
        message
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        let policy = RetrySettings {
            enabled: true,
            max_retries: 10,
            base_delay_ms: 1000.0,
            max_agent_delay_ms: 5000.0,
        };
        assert_eq!(policy.delay_ms(1), 1000.0);
        assert_eq!(policy.delay_ms(2), 2000.0);
        assert_eq!(policy.delay_ms(3), 4000.0);
        assert_eq!(policy.delay_ms(4), 5000.0);
        // An absurd attempt count does not overflow into an infinite sleep.
        assert_eq!(policy.delay_ms(u32::MAX), 5000.0);
    }

    #[test]
    fn a_transient_error_is_retried_up_to_the_limit() {
        let policy = settings(2);
        let message = error("503 Service Unavailable");
        assert_eq!(
            prepare(policy, 0, &message),
            RetryDecision::Retry {
                attempt: 1,
                max_attempts: 2,
                delay_ms: 1000.0,
                error_message: "503 Service Unavailable".to_owned(),
            }
        );
        assert!(matches!(
            prepare(policy, 1, &message),
            RetryDecision::Retry { attempt: 2, .. }
        ));
        assert_eq!(prepare(policy, 2, &message), RetryDecision::Stop);
    }

    #[test]
    fn a_quota_error_is_not_retried() {
        let message = error("insufficient_quota: out of budget");
        assert!(!is_retryable(&message, None, None));
    }

    #[test]
    fn a_context_overflow_is_not_retried() {
        let message = error("prompt is too long: 200000 tokens");
        assert!(!is_retryable(&message, None, None));
        // The overflow phrase would otherwise match the retryable list's "prompt" neighbours, which is
        // why the overflow check precedes it.
        assert!(is_retryable(&error("connection reset by peer"), None, None));
    }

    #[test]
    fn a_disabled_policy_never_retries() {
        let policy = RetrySettings {
            enabled: false,
            ..settings(3)
        };
        assert_eq!(prepare(policy, 0, &error("503")), RetryDecision::Stop);
    }

    #[test]
    fn a_run_that_will_retry_says_so() {
        let messages = vec![
            dpi_agent::AgentMessage::user_text("hi", JsNumber::new(1.0)),
            dpi_agent::AgentMessage::assistant(error("429 Too Many Requests")),
        ];
        assert!(will_retry_after_end(
            settings(3),
            0,
            false,
            &messages,
            None,
            None
        ));
        // An abort suppresses it, and so does an exhausted budget.
        assert!(!will_retry_after_end(
            settings(3),
            0,
            true,
            &messages,
            None,
            None
        ));
        assert!(!will_retry_after_end(
            settings(1),
            1,
            false,
            &messages,
            None,
            None
        ));
    }

    #[test]
    fn an_unknown_error_message_still_reports_something() {
        let mut message = error("503");
        message.error_message = None;
        assert_eq!(
            prepare(settings(1), 0, &message),
            RetryDecision::Retry {
                attempt: 1,
                max_attempts: 1,
                delay_ms: 1000.0,
                error_message: "Unknown error".to_owned(),
            }
        );
    }
}
