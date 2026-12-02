// The retry policy shared by the HTTP adapters.
//
// `utils/provider-retry.ts` reproduces the OpenAI and Anthropic SDK retry policies while making the
// backoff sleep interruptible, which is why callers pass `maxRetries: 0` to the SDK and wrap the
// request with this helper. The policy, reproduced exactly:
//
//   * `x-should-retry: true` retries, `false` does not, and either wins over the status rule.
//   * Otherwise 408, 409, 429 and any 5xx retry; a failure with no status (a transport error)
//     always retries.
//   * `retry-after-ms` wins, then `retry-after` (seconds, or an HTTP date), then exponential backoff
//     `min(0.5 * 2^attempt, 8) * 1000`, scaled by `1 - random() * 0.25`.
//   * A server-requested delay above `maxRetryDelayMs` (60s by default; `0` disables the limit)
//     fails immediately with the SDK's message instead of waiting.
//
// ## Why the sleep is a trait
//
// The original's `abortableSleep` is `setTimeout` plus an abort listener, and `docs/PLAN.md` forbids
// the library from owning a timer. [`Sleeper`] is the seam: [`TokioSleeper`] is the real one, and a
// test hands in a recorder so a retry scenario costs no wall-clock time and the *delays* are
// observable rather than merely the number of attempts.

use std::time::Duration;

use dpi_ai_core::CancelToken;

use crate::headers::Headers;
use crate::http::HttpError;

/// The default cap on a server-requested delay: 60 seconds.
pub const DEFAULT_MAX_RETRY_DELAY_MS: f64 = 60_000.0;

/// `retryProviderRequest`'s options.
///
/// The default is the original's: no retries, the default cap, no cancellation, no exempt statuses.
#[derive(Clone, Debug, Default)]
pub struct ProviderRetryOptions {
    /// Attempts after the first. Default `0`, as the original's.
    pub max_retries: u32,
    /// Cap on a server-requested delay. `0` disables the cap.
    pub max_retry_delay_ms: Option<f64>,
    /// The caller's cancellation flag, checked before each attempt and during the sleep.
    pub cancel: Option<CancelToken>,
    /// Statuses that fail at once although the policy would retry them.
    pub no_retry_statuses: Vec<u16>,
}

/// How a retry waits.
#[async_trait::async_trait]
pub trait Sleeper: Send + Sync {
    /// Waits `delay_ms`, or returns early when the caller cancels.
    ///
    /// `Ok` after the wait, `Err` when cancellation happened first, which the retry loop turns into
    /// [`HttpError::Aborted`].
    async fn sleep(&self, delay_ms: f64, cancel: Option<&CancelToken>) -> Result<(), ()>;
}

/// The real sleeper: `tokio::time::sleep`, polled against the cancellation flag.
#[derive(Clone, Copy, Debug, Default)]
pub struct TokioSleeper;

#[async_trait::async_trait]
impl Sleeper for TokioSleeper {
    async fn sleep(&self, delay_ms: f64, cancel: Option<&CancelToken>) -> Result<(), ()> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(());
        }
        let duration = Duration::from_secs_f64((delay_ms.max(0.0)) / 1000.0);
        // A long server delay must not ignore cancellation, so the wait is sliced. 50ms granularity
        // is finer than any backoff the policy produces and costs nothing when the delay is short.
        let slice = Duration::from_millis(50);
        let mut waited = Duration::ZERO;
        while waited < duration {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(());
            }
            let step = slice.min(duration - waited);
            tokio::time::sleep(step).await;
            waited += step;
        }
        Ok(())
    }
}

/// What a retry attempt reported, for an observer that records the sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct RetryEvent {
    /// The attempt that failed, counting the first request as 0.
    pub attempt: u32,
    /// The status, when the failure was a response.
    pub status: Option<u16>,
    /// The delay before the next attempt, already resolved and capped.
    pub delay_ms: f64,
}

/// A source of the `0..1` value the exponential backoff is scaled by.
///
/// `Math.random()` in the original. It is a value here so a recorded retry sequence has stable
/// delays: the oracle fixes it, and a production caller uses [`Jitter::random`].
#[derive(Clone, Copy, Debug, Default)]
pub enum Jitter {
    /// A fixed value in `[0, 1)`.
    Fixed(f64),
    /// The host's randomness, `RandomState`-seeded per call.
    #[default]
    Random,
}

impl Jitter {
    /// The value for one backoff computation.
    #[must_use]
    pub fn value(self) -> f64 {
        match self {
            Self::Fixed(value) => value.clamp(0.0, 1.0),
            Self::Random => random_unit(),
        }
    }
}

/// A `[0, 1)` value, from the platform's hash seed.
///
/// `std` has no RNG and the workspace takes no `rand` dependency for one number; `RandomState`
/// already gathers entropy at process start, and a retry delay does not need cryptographic quality.
fn random_unit() -> f64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos() as u64)
            .unwrap_or(0),
    );
    (hasher.finish() >> 11) as f64 / (1u64 << 53) as f64
}

/// The retry loop.
///
/// `request` is called once per attempt, and each call is a fresh request, which is why the SDK's
/// `X-Stainless-Retry-Count` stays zero.
pub async fn retry_provider_request<T, F, Fut>(
    mut request: F,
    options: &ProviderRetryOptions,
    sleeper: &dyn Sleeper,
    jitter: Jitter,
    mut on_retry: impl FnMut(&RetryEvent),
) -> Result<T, HttpError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, HttpError>>,
{
    let mut retries_remaining = options.max_retries;
    loop {
        let error = match request().await {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if options
            .cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
        {
            return Err(HttpError::Aborted);
        }
        if retries_remaining == 0
            || !is_retryable(&error)
            || error
                .status()
                .is_some_and(|status| options.no_retry_statuses.contains(&status))
        {
            return Err(error);
        }
        let retry_index = options.max_retries - retries_remaining;
        retries_remaining -= 1;
        let delay = match retry_delay_ms(&error, retry_index, options.max_retry_delay_ms, jitter) {
            Ok(delay) => delay,
            // A server delay above the cap is a failure, not a wait: the SDK's behaviour.
            Err(message) => return Err(HttpError::Transport(message)),
        };
        on_retry(&RetryEvent {
            attempt: retry_index,
            status: error.status(),
            delay_ms: delay,
        });
        if sleeper.sleep(delay, options.cancel.as_ref()).await.is_err() {
            return Err(HttpError::Aborted);
        }
    }
}

/// Whether the policy retries this failure.
#[must_use]
pub fn is_retryable(error: &HttpError) -> bool {
    if let Some(headers) = error.headers() {
        match headers.get("x-should-retry") {
            Some("true") => return true,
            Some("false") => return false,
            _ => {}
        }
    }
    match error.status() {
        None => true,
        Some(status) => {
            status == 408 || status == 409 || status == 429 || (500..600).contains(&status)
        }
    }
}

/// `getRetryDelayMs`, with the cap applied.
///
/// `Err` carries the message the original throws when a server-requested delay is over the cap.
pub fn retry_delay_ms(
    error: &HttpError,
    retry_index: u32,
    max_retry_delay_ms: Option<f64>,
    jitter: Jitter,
) -> Result<f64, String> {
    let headers = error.headers();
    if let Some(value) = headers.and_then(|headers| headers.get("retry-after-ms")) {
        if let Ok(delay) = value.trim().parse::<f64>()
            && delay.is_finite()
        {
            return validate_server_delay(delay, max_retry_delay_ms, &error.message());
        }
    }
    if let Some(value) = headers.and_then(|headers| headers.get("retry-after")) {
        let value = value.trim();
        let delay = match value.parse::<f64>() {
            Ok(seconds) => seconds * 1000.0,
            // `Number.isNaN(Number.parseFloat(...))` falls through to `Date.parse`, an absolute time.
            Err(_) => parse_http_date(value)
                .map(|instant_ms| instant_ms - crate::clock::now().get())
                .unwrap_or(f64::NAN),
        };
        if delay.is_finite() {
            return validate_server_delay(delay, max_retry_delay_ms, &error.message());
        }
    }
    let exponential = (0.5 * 2f64.powi(retry_index as i32)).min(8.0) * 1000.0;
    Ok(exponential * (1.0 - jitter.value() * 0.25))
}

/// `validateServerRetryDelayMs`.
fn validate_server_delay(
    delay_ms: f64,
    max_retry_delay_ms: Option<f64>,
    provider_error_message: &str,
) -> Result<f64, String> {
    let max_delay = max_retry_delay_ms.unwrap_or(DEFAULT_MAX_RETRY_DELAY_MS);
    if max_delay > 0.0 && delay_ms > max_delay {
        return Err(format!(
            "Server requested {}s retry delay (max: {}s). {}",
            (delay_ms / 1000.0).ceil(),
            (max_delay / 1000.0).ceil(),
            provider_error_message
        ));
    }
    Ok(delay_ms)
}

/// `Date.parse` for the three HTTP-date formats a `retry-after` header may carry.
///
/// Only the absolute forms are accepted; an unparseable value yields `None`, which the caller turns
/// into a `NaN` delay and then falls through to exponential backoff.
pub(crate) fn parse_http_date(text: &str) -> Option<f64> {
    // IMF-fixdate: `Sun, 06 Nov 1994 08:49:37 GMT`.
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() != 6 || parts[5] != "GMT" {
        return None;
    }
    let day: i64 = parts[1].parse().ok()?;
    let month = MONTHS.iter().position(|month| *month == parts[2])? as i64 + 1;
    let year: i64 = parts[3].parse().ok()?;
    let time: Vec<&str> = parts[4].split(':').collect();
    if time.len() != 3 {
        return None;
    }
    let hour: i64 = time[0].parse().ok()?;
    let minute: i64 = time[1].parse().ok()?;
    let second: i64 = time[2].parse().ok()?;
    let days = days_from_civil(year, month, day);
    let seconds = days * 86_400 + hour * 3600 + minute * 60 + second;
    Some(seconds as f64 * 1000.0)
}

/// Days since 1970-01-01 for a civil date, the standard proleptic-Gregorian count.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// A sleeper that records what it was asked to wait, for tests and for a host that drives time.
#[derive(Debug, Default)]
pub struct RecordingSleeper {
    delays: std::sync::Mutex<Vec<f64>>,
}

impl RecordingSleeper {
    /// A recorder with nothing recorded.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The delays requested, in order.
    #[must_use]
    pub fn delays(&self) -> Vec<f64> {
        self.delays.lock().expect("not poisoned").clone()
    }
}

#[async_trait::async_trait]
impl Sleeper for RecordingSleeper {
    async fn sleep(&self, delay_ms: f64, cancel: Option<&CancelToken>) -> Result<(), ()> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(());
        }
        self.delays.lock().expect("not poisoned").push(delay_ms);
        Ok(())
    }
}

/// A response-shaped failure, for a provider that reports a status without reading a body.
#[must_use]
pub fn status_error(status: u16, headers: Headers, body: impl Into<String>) -> HttpError {
    HttpError::Status {
        status,
        status_text: status_text(status).to_string(),
        headers,
        body: body.into(),
    }
}

/// The canonical reason phrase for a status, as a client with no status text reports it.
fn status_text(status: u16) -> &'static str {
    match status {
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_with(status: u16, headers: &[(&str, &str)]) -> HttpError {
        status_error(status, Headers::from_pairs(headers.iter().copied()), "")
    }

    #[test]
    fn the_retryable_statuses_match_the_sdk_policy() {
        for status in [408, 409, 429, 500, 503, 599] {
            assert!(is_retryable(&error_with(status, &[])), "{status}");
        }
        for status in [400, 401, 403, 404, 422] {
            assert!(!is_retryable(&error_with(status, &[])), "{status}");
        }
        assert!(is_retryable(&HttpError::Transport("dns".to_string())));
    }

    #[test]
    fn the_should_retry_header_wins_over_the_status() {
        assert!(is_retryable(&error_with(
            400,
            &[("x-should-retry", "true")]
        )));
        assert!(!is_retryable(&error_with(
            503,
            &[("x-should-retry", "false")]
        )));
    }

    #[test]
    fn retry_after_ms_wins_over_retry_after() {
        let error = error_with(429, &[("retry-after-ms", "250"), ("retry-after", "9")]);
        let delay = retry_delay_ms(&error, 0, None, Jitter::Fixed(0.0)).unwrap();
        assert_eq!(delay, 250.0);
    }

    #[test]
    fn retry_after_seconds_becomes_milliseconds_and_is_capped() {
        let error = error_with(429, &[("retry-after", "1.5")]);
        assert_eq!(
            retry_delay_ms(&error, 0, None, Jitter::Fixed(0.0)).unwrap(),
            1500.0
        );
        let over = error_with(429, &[("retry-after", "120")]);
        let message = retry_delay_ms(&over, 0, None, Jitter::Fixed(0.0)).unwrap_err();
        assert_eq!(
            message,
            "Server requested 120s retry delay (max: 60s). Too Many Requests"
        );
        // `0` disables the cap.
        assert_eq!(
            retry_delay_ms(&over, 0, Some(0.0), Jitter::Fixed(0.0)).unwrap(),
            120_000.0
        );
    }

    #[test]
    fn exponential_backoff_doubles_and_caps_at_eight_seconds() {
        let error = error_with(503, &[]);
        let delays: Vec<f64> = (0..6)
            .map(|index| retry_delay_ms(&error, index, None, Jitter::Fixed(0.0)).unwrap())
            .collect();
        assert_eq!(delays, vec![500.0, 1000.0, 2000.0, 4000.0, 8000.0, 8000.0]);
    }

    #[test]
    fn jitter_scales_the_backoff_down_by_at_most_a_quarter() {
        let error = error_with(503, &[]);
        assert_eq!(
            retry_delay_ms(&error, 0, None, Jitter::Fixed(1.0)).unwrap(),
            375.0
        );
    }

    #[test]
    fn an_http_date_retry_after_is_absolute() {
        // 2000-01-01T00:00:00Z is 946684800 seconds since the epoch, which is in the past, so the
        // delay is negative: `Date.parse(value) - Date.now()`.
        let error = error_with(429, &[("retry-after", "Sat, 01 Jan 2000 00:00:00 GMT")]);
        let before = crate::clock::now().get();
        let delay = retry_delay_ms(&error, 0, Some(0.0), Jitter::Fixed(0.0)).unwrap();
        let after = crate::clock::now().get();
        assert!(delay < 0.0);
        assert!(delay >= 946_684_800_000.0 - after && delay <= 946_684_800_000.0 - before);
    }

    #[tokio::test]
    async fn the_loop_retries_and_records_each_delay() {
        let sleeper = RecordingSleeper::new();
        let mut events = Vec::new();
        let mut calls = 0;
        let result = retry_provider_request(
            || {
                calls += 1;
                let failure = if calls < 3 {
                    Err(error_with(503, &[]))
                } else {
                    Ok(7)
                };
                async move { failure }
            },
            &ProviderRetryOptions {
                max_retries: 3,
                ..ProviderRetryOptions::default()
            },
            &sleeper,
            Jitter::Fixed(0.0),
            |event| events.push(event.clone()),
        )
        .await;
        assert_eq!(result, Ok(7));
        assert_eq!(sleeper.delays(), vec![500.0, 1000.0]);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].attempt, 1);
    }

    #[tokio::test]
    async fn a_non_retryable_status_fails_immediately() {
        let sleeper = RecordingSleeper::new();
        let mut calls = 0;
        let result: Result<(), _> = retry_provider_request(
            || {
                calls += 1;
                async { Err(error_with(401, &[])) }
            },
            &ProviderRetryOptions {
                max_retries: 5,
                ..ProviderRetryOptions::default()
            },
            &sleeper,
            Jitter::Fixed(0.0),
            |_| {},
        )
        .await;
        assert_eq!(result.unwrap_err().status(), Some(401));
        assert_eq!(calls, 1);
        assert!(sleeper.delays().is_empty());
    }
}
