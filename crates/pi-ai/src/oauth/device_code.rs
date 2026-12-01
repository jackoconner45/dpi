// Device-code polling: `packages/ai/src/auth/oauth/device-code.ts`.
//
// RFC 8628's polling loop, with the four rules the original states:
//
//   1. `interval` defaults to 5 seconds and is floored at 1 second (`MINIMUM_INTERVAL_MS`), and the
//      wait before a poll is `min(interval, remaining)` so the last wait cannot overshoot the
//      deadline.
//   2. `slow_down` raises the interval to the server's `interval` when it sends a positive finite
//      one (GitHub reports its new minimum that way), otherwise by 5 seconds
//      (`SLOW_DOWN_INTERVAL_INCREMENT_MS`).
//   3. The deadline is `expires_in` seconds from the start; a timeout after any `slow_down` carries
//      the clock-drift message, because the usual cause is a WSL/VM clock that runs fast.
//   4. A cancelled login rejects with `Login cancelled`, which is the message the login UI matches.
//
// `poll` is a closure in the original and a trait here: the flows that poll need their own device
// state and context, so each supplies a small type with one `poll` method rather than a boxed future.

use async_trait::async_trait;

use crate::auth::{ModelsError, Signal};
use crate::oauth::runtime::{LOGIN_CANCELLED, OAuthContext, oauth_error};

/// One poll's outcome, `OAuthDeviceCodePollResult` without the complete case.
#[derive(Clone, Debug, PartialEq)]
pub enum DeviceCodePollResult<T> {
    /// `authorization_pending`: keep polling.
    Pending,
    /// `slow_down`: keep polling, slower.
    SlowDown {
        /// The server's new minimum interval, when it sent a usable one.
        interval_seconds: Option<f64>,
    },
    /// A terminal failure the provider worded itself.
    Failed {
        /// The message the login reports.
        message: String,
    },
    /// The flow finished.
    Complete(T),
}

/// The original's `poll` callback: one token request, mapped to a poll result.
#[async_trait]
pub trait DeviceCodePoll<T>: Send + Sync {
    /// One poll of the provider's token endpoint.
    async fn poll(&self) -> DeviceCodePollResult<T>;
}

/// `OAuthDeviceCodePollOptions`: the server's timing, and whether to wait before the first poll.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DeviceCodePollOptions {
    /// The `interval` the server sent, in seconds.
    pub interval_seconds: Option<f64>,
    /// The `expires_in` the server sent, in seconds.
    pub expires_in_seconds: Option<f64>,
    /// `waitBeforeFirstPoll`: wait one interval before polling, for servers that rate-limit at once.
    pub wait_before_first_poll: bool,
}

const MINIMUM_INTERVAL_MS: f64 = 1000.0;
/// RFC 8628 section 3.2: with no `interval`, the client must use 5 seconds.
const DEFAULT_POLL_INTERVAL_SECONDS: f64 = 5.0;
/// RFC 8628 section 3.5: `slow_down` increases the interval by 5 seconds.
const SLOW_DOWN_INTERVAL_INCREMENT_MS: f64 = 5000.0;

const TIMEOUT_MESSAGE: &str = "Device flow timed out";
const SLOW_DOWN_TIMEOUT_MESSAGE: &str = "Device flow timed out after one or more slow_down responses. This is often caused by clock drift in WSL or VM environments. Please sync or restart the VM clock and try again.";

/// `pollOAuthDeviceCodeFlow`: poll until the flow completes, fails, expires or is cancelled.
///
/// # Errors
///
/// Returns the provider's own message for a failed poll, `Device flow timed out` (or its slow_down
/// variant) once the deadline passes, and `Login cancelled` when the context or `signal` is
/// cancelled.
pub async fn poll_oauth_device_code_flow<T: Send>(
    options: DeviceCodePollOptions,
    poll: &dyn DeviceCodePoll<T>,
    context: &OAuthContext,
    signal: &Signal,
) -> Result<T, ModelsError> {
    let signalled = |context: &OAuthContext| context.is_cancelled() || signal.is_cancelled();
    let cancel = || oauth_error(LOGIN_CANCELLED);

    let deadline = match options.expires_in_seconds {
        Some(expires_in) => context.clock.now_ms() + expires_in * 1000.0,
        None => f64::INFINITY,
    };
    let mut interval_ms = MINIMUM_INTERVAL_MS.max(
        (options
            .interval_seconds
            .unwrap_or(DEFAULT_POLL_INTERVAL_SECONDS)
            * 1000.0)
            .floor(),
    );

    let mut slow_down_responses = 0;
    if options.wait_before_first_poll {
        let remaining_ms = deadline - context.clock.now_ms();
        if remaining_ms > 0.0 {
            sleep(context, interval_ms.min(remaining_ms)).await?;
        }
    }

    while context.clock.now_ms() < deadline {
        if signalled(context) {
            return Err(cancel());
        }

        match poll.poll().await {
            DeviceCodePollResult::Complete(value) => return Ok(value),
            DeviceCodePollResult::Failed { message } => return Err(oauth_error(message)),
            DeviceCodePollResult::Pending => {}
            DeviceCodePollResult::SlowDown { interval_seconds } => {
                slow_down_responses += 1;
                interval_ms = match interval_seconds {
                    Some(seconds) if seconds.is_finite() && seconds > 0.0 => {
                        MINIMUM_INTERVAL_MS.max((seconds * 1000.0).floor())
                    }
                    _ => MINIMUM_INTERVAL_MS.max(interval_ms + SLOW_DOWN_INTERVAL_INCREMENT_MS),
                };
            }
        }

        let remaining_ms = deadline - context.clock.now_ms();
        if remaining_ms <= 0.0 {
            break;
        }
        sleep(context, interval_ms.min(remaining_ms)).await?;
    }

    Err(oauth_error(if slow_down_responses > 0 {
        SLOW_DOWN_TIMEOUT_MESSAGE
    } else {
        TIMEOUT_MESSAGE
    }))
}

/// `abortableSleep`: the wait between polls, cancelled through the context.
async fn sleep(context: &OAuthContext, ms: f64) -> Result<(), ModelsError> {
    context
        .sleeper
        .sleep(ms, context.cancel.as_ref())
        .await
        .map_err(|()| oauth_error(LOGIN_CANCELLED))
}

/// `abortableSleep` for a caller that is not inside the poll loop, used by the flows that wait before
/// starting a second request.
///
/// # Errors
///
/// Returns `Login cancelled` when the context's token is cancelled during the wait.
pub async fn abortable_sleep(context: &OAuthContext, ms: f64) -> Result<(), ModelsError> {
    sleep(context, ms).await
}
