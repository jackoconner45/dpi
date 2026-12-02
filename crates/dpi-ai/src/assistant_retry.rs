// The policy-driven retry around one assistant-producing call: `utils/retry.ts`.
//
// `retry.rs` is the other half of this subject - `utils/provider-retry.ts`, the SDK-style retry
// around a single HTTP request. This file is the *agent-level* policy: how many times to restart a
// whole assistant call, how long to wait, and what to tell the caller between attempts. The two
// share the sleep seam ([`crate::retry::Sleeper`]) and nothing else, because they answer different
// questions: the provider policy decides whether an HTTP failure is transient, and this one whether
// the *message* a call produced is worth producing again.
//
// The query that decides it is [`crate::agent_loop_helpers::is_retryable_assistant_error`], which is
// the `isRetryableAssistantError` this original file also exports.
//
// ## The three behaviours that are not obvious
//
//   * **An aborted message is terminal and is never retried.** A caller cancelled the call, so
//     running it again would contradict the cancel. It is reported as *unsuccessful* if a retry had
//     already been scheduled (`onRetryFinished(false, attempt)`), because the retried call did not
//     complete either.
//   * **`onRetryFinished` fires only when at least one retry happened.** A call that succeeded - or
//     failed terminally - on its first attempt fires nothing, so a caller cannot mistake
//     "no retries needed" for "the retry budget was spent".
//   * **An abort during the backoff sleep is normalised to a message.** The provider never produced
//     anything for that attempt, so the loop reports the previous failure's message with
//     `stopReason: "aborted"` and the error text dropped, which is the same shape a provider stream
//     abort returns. The caller then has one shape to handle, whatever the cancellation point.

use std::future::Future;

use dpi_ai_core::{AssistantMessage, CancelToken, StopReason};

use crate::retry::Sleeper;
use crate::retry_classifier::is_retryable_assistant_error;

/// `DEFAULT_MAX_AGENT_RETRY_DELAY_MS`: the cap on a computed delay when the policy names none.
pub const DEFAULT_MAX_AGENT_RETRY_DELAY_MS: f64 = 60_000.0;

/// `Number.MAX_SAFE_INTEGER`, the value an unsafe computed delay is replaced with.
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

/// `RetryPolicy`: the same shape as `settings.retry` in coding-agent.
///
/// `enabled: false` and `max_retries: 0` both mean "one attempt only", which is
/// [`retry_assistant_call`]'s behaviour when `policy` is absent.
#[derive(Clone, Debug, PartialEq)]
pub struct RetryPolicy {
    /// Whether any retry is allowed at all.
    pub enabled: bool,
    /// Retries after the first attempt. The initial call never counts as a retry.
    ///
    /// A float because the original's is a JavaScript `number` and `settings.retry.maxRetries` is
    /// only checked to be a number, so `2.5` allows three retries and `-1` allows none.
    pub max_retries: f64,
    /// Base delay; attempt `n` waits `base_delay_ms * 2^(n-1)`.
    pub base_delay_ms: f64,
    /// Cap on a computed delay. Absent means [`DEFAULT_MAX_AGENT_RETRY_DELAY_MS`].
    pub max_agent_delay_ms: Option<f64>,
}

/// `retryDelayMs`: exponential backoff, made safe and capped.
///
/// The safe-integer step is the original's and is not cosmetic: a fractional `base_delay_ms` (or an
/// exponent large enough to overflow) produces a value that is not a safe integer, and the original
/// replaces *that* with `Number.MAX_SAFE_INTEGER` rather than using it, so the cap wins. A policy of
/// `base_delay_ms: 0.5` therefore waits the full cap on its first retry, not half a millisecond.
#[must_use]
pub fn retry_delay_ms(policy: &RetryPolicy, attempt: u32) -> f64 {
    delay_for(policy.base_delay_ms, policy.max_agent_delay_ms, attempt)
}

/// The delay computation, on the two fields it reads, so the loop can hold them alone.
fn delay_for(base_delay_ms: f64, max_agent_delay_ms: Option<f64>, attempt: u32) -> f64 {
    // `2 ** Math.max(0, attempt - 1)`: the first retry waits the base delay.
    let exponent = attempt.saturating_sub(1) as i32;
    let delay = base_delay_ms * 2f64.powi(exponent);
    // `Number.isSafeInteger(delay) ? delay : Number.MAX_SAFE_INTEGER`. A non-finite or fractional
    // value is not a safe integer either, which is why `fract` is part of the test.
    let safe_delay = if delay.is_finite() && delay.fract() == 0.0 && delay.abs() <= MAX_SAFE_INTEGER
    {
        delay
    } else {
        MAX_SAFE_INTEGER
    };
    safe_delay.min(max_agent_delay_ms.unwrap_or(DEFAULT_MAX_AGENT_RETRY_DELAY_MS))
}

/// `RetryCallbacks`: the three observers the loop emits, each of which the original declares
/// optional and awaits.
///
/// A caller implements only the ones it cares about; every method has a no-op default, which is the
/// trait's version of the original's optional members.
#[async_trait::async_trait]
pub trait RetryCallbacks: Send + Sync {
    /// Before the backoff sleep of retry `attempt` (1-indexed).
    ///
    /// `max_attempts` is the policy's `max_retries` as given, which the original passes through
    /// unchanged: it is a JavaScript `number`, so `2.5` reaches the callback as `2.5` and allows
    /// three retries.
    async fn on_retry_scheduled(
        &self,
        _attempt: u32,
        _max_attempts: f64,
        _delay_ms: f64,
        _error_message: &str,
    ) {
    }

    /// After the backoff sleep, immediately before the retried call starts.
    async fn on_retry_attempt_start(&self) {}

    /// Once, when the loop ends *after* at least one retry.
    ///
    /// `attempt` is the number of the last retry scheduled, and `final_error` is present only for
    /// the ending the original passes one for: a non-retryable failure or an exhausted budget. A
    /// success and an abort both omit it.
    async fn on_retry_finished(&self, _success: bool, _attempt: u32, _final_error: Option<&str>) {}
}

/// `retryAssistantCall`: one assistant call, retried under `policy`.
///
/// `produce` is called once per attempt and its rejection propagates unchanged, as the original's
/// does. `cancel` is the request's signal; a cancellation that lands during the backoff sleep ends
/// the loop with a synthesised aborted message. `sleeper` is the wait, so a caller can drive time
/// (see [`crate::retry::Sleeper`]) and a test can assert the delays rather than waiting for them.
pub async fn retry_assistant_call<E, F, Fut>(
    mut produce: F,
    policy: Option<&RetryPolicy>,
    cancel: Option<&CancelToken>,
    callbacks: Option<&dyn RetryCallbacks>,
    sleeper: &dyn Sleeper,
) -> Result<AssistantMessage, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<AssistantMessage, E>>,
{
    // `policy?.enabled ? policy.maxRetries : 0`.
    let (max_attempts, base_delay_ms, max_agent_delay_ms) = match policy {
        Some(policy) if policy.enabled => (
            policy.max_retries,
            policy.base_delay_ms,
            policy.max_agent_delay_ms,
        ),
        _ => (0.0, 0.0, None),
    };

    let mut attempt: u32 = 0;
    // `lastRetry`: present once one retry has been scheduled, which is what gates the finished
    // callback and the "Unknown error" fallback.
    let mut last_retry: Option<(u32, String)> = None;

    loop {
        let response = produce().await?;

        // Abort: terminal but not successful. Never retried.
        if response.stop_reason == StopReason::Aborted {
            if let Some((attempt, _)) = &last_retry {
                if let Some(callbacks) = callbacks {
                    callbacks.on_retry_finished(false, *attempt, None).await;
                }
            }
            return Ok(response);
        }

        // Success: every non-error, non-abort stop reason returns as-is.
        if response.stop_reason != StopReason::Error {
            if let Some((attempt, _)) = &last_retry {
                if let Some(callbacks) = callbacks {
                    callbacks.on_retry_finished(true, *attempt, None).await;
                }
            }
            return Ok(response);
        }

        // Non-retryable, or the budget is spent: the final error message is the answer. The error
        // passed on is the response's own, which may be absent even here.
        if f64::from(attempt) >= max_attempts || !is_retryable_assistant_error(&response) {
            if let Some((attempt, _)) = &last_retry {
                if let Some(callbacks) = callbacks {
                    callbacks
                        .on_retry_finished(false, *attempt, response.error_message.as_deref())
                        .await;
                }
            }
            return Ok(response);
        }

        attempt += 1;
        // `response.errorMessage || "Unknown error"`: the empty string falls back too.
        let error_message = match response.error_message.as_deref() {
            Some(message) if !message.is_empty() => message.to_string(),
            _ => "Unknown error".to_string(),
        };
        last_retry = Some((attempt, error_message.clone()));
        let delay_ms = delay_for(base_delay_ms, max_agent_delay_ms, attempt);
        if let Some(callbacks) = callbacks {
            callbacks
                .on_retry_scheduled(attempt, max_attempts, delay_ms, &error_message)
                .await;
        }

        // A cancellation during the sleep is the provider-stream abort's shape: `stopReason`
        // becomes `aborted` and `errorMessage` is dropped from the record.
        if sleeper.sleep(delay_ms, cancel).await.is_err() {
            if let Some(callbacks) = callbacks {
                callbacks
                    .on_retry_finished(false, attempt, Some(&error_message))
                    .await;
            }
            let mut aborted = response;
            aborted.stop_reason = StopReason::Aborted;
            aborted.error_message = None;
            return Ok(aborted);
        }
        if let Some(callbacks) = callbacks {
            callbacks.on_retry_attempt_start().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(base_delay_ms: f64, max_agent_delay_ms: Option<f64>) -> RetryPolicy {
        RetryPolicy {
            enabled: true,
            max_retries: 3.0,
            base_delay_ms,
            max_agent_delay_ms,
        }
    }

    #[test]
    fn the_delay_doubles_and_is_capped() {
        let plain = policy(500.0, None);
        assert_eq!(
            (1..=5)
                .map(|attempt| retry_delay_ms(&plain, attempt))
                .collect::<Vec<f64>>(),
            vec![500.0, 1000.0, 2000.0, 4000.0, 8000.0]
        );
        assert_eq!(retry_delay_ms(&policy(500.0, Some(1200.0)), 4), 1200.0);
        // The default cap applies when the policy names none.
        assert_eq!(retry_delay_ms(&policy(40_000.0, None), 2), 60_000.0);
    }

    #[test]
    fn a_fractional_base_delay_is_not_a_safe_integer_and_takes_the_cap() {
        assert_eq!(retry_delay_ms(&policy(0.5, None), 1), 60_000.0);
        assert_eq!(retry_delay_ms(&policy(1.5, Some(10.0)), 1), 10.0);
        // 1.5 * 2 = 3, which is an integer, so the cap does not apply.
        assert_eq!(retry_delay_ms(&policy(1.5, Some(10.0)), 2), 3.0);
    }

    #[test]
    fn an_overflowing_exponent_is_the_max_safe_integer_before_the_cap() {
        let huge = policy(1.0, None);
        assert_eq!(retry_delay_ms(&huge, 2000), 60_000.0);
        let uncapped = policy(1.0, Some(f64::MAX));
        assert_eq!(retry_delay_ms(&uncapped, 2000), MAX_SAFE_INTEGER);
    }
}
