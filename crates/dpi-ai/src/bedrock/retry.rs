// The SDK's standard retry strategy, the layer between `client.send` and the transport.
//
// `api/bedrock-converse-stream.ts` never configures retries, so the SDK's defaults apply: at most
// three attempts, the `standard` mode, a jittered exponential backoff, and a retry only for failures
// the SDK classifies as retryable. None of that is visible in the adapter's code, and all of it is
// visible on the wire (`amz-sdk-request: attempt=N; max=3`), so the port reproduces the policy from
// `@smithy/core/retry`:
//
//   * Retryable: a throttling code or a 429, a transient name or code, a 500/502/503/504 status, a
//     transport failure, or the one modelled exception AWS marks `$retryable`
//     (`ModelNotReadyException`).
//   * Delay: `floor(min(20000, random * 2^attempt * base))` where `base` is 500 ms for a throttling
//     failure and 100 ms otherwise, raised to a `retry-after`/`x-amz-retry-after` hint when the
//     response carries one.
//   * A request that has begun streaming is never retried: the SDK logs "An error was encountered in
//     a non-retryable streaming request" and rethrows, which is why a mid-stream exception reaches
//     the adapter's own catch instead of being resent.
//
// The clock-skew names (`AuthFailure`, `AccessDeniedException`, `SignatureDoesNotMatch`, …) are *not*
// retryable here, which was measured rather than assumed: the SDK's deprecated strategy classifies
// them as retryable, but the standard strategy the client builds classifies by throttling and
// transient status only. Replaying the real adapter against a 403 `AccessDeniedException` produced one
// request, and against a 400 `ThrottlingException` three.
//
// Deliberately not reproduced, each because it is SDK configuration rather than adapter behaviour:
// `AWS_MAX_ATTEMPTS`/`AWS_RETRY_MODE` (the port always takes the defaults the adapter gets),
// `adaptive` mode's client-side rate limiter, the retry-token bucket, and clock-skew correction.
// Those are named in the module docs of [`super`] as well.

use std::time::Duration;

/// The SDK's default attempt count, `DEFAULT_MAX_ATTEMPTS`.
pub const MAX_ATTEMPTS: u32 = 3;

/// `DEFAULT_RETRY_DELAY_BASE`, milliseconds.
const DELAY_BASE_MS: f64 = 100.0;

/// `THROTTLING_RETRY_DELAY_BASE`, milliseconds.
const THROTTLING_DELAY_BASE_MS: f64 = 500.0;

/// `MAXIMUM_RETRY_DELAY`, milliseconds.
const MAXIMUM_DELAY_MS: f64 = 20_000.0;

/// The one Bedrock exception AWS marks `$retryable`, which retries even on a 4xx status.
const RETRYABLE_EXCEPTION: &str = "ModelNotReadyException";

/// `THROTTLING_ERROR_CODES`.
const THROTTLING_CODES: &[&str] = &[
    "BandwidthLimitExceeded",
    "EC2ThrottledException",
    "LimitExceededException",
    "PriorRequestNotComplete",
    "ProvisionedThroughputExceededException",
    "RequestLimitExceeded",
    "RequestThrottled",
    "RequestThrottledException",
    "SlowDown",
    "ThrottledException",
    "Throttling",
    "ThrottlingException",
    "TooManyRequestsException",
    "TransactionInProgressException",
];

/// `TRANSIENT_ERROR_CODES`.
const TRANSIENT_CODES: &[&str] = &["TimeoutError", "RequestTimeout", "RequestTimeoutException"];

/// `TRANSIENT_ERROR_STATUS_CODES`.
const TRANSIENT_STATUSES: &[u16] = &[500, 502, 503, 504];

/// What a failed attempt looked like, as far as the retry decision needs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// The modelled exception name, from `x-amzn-errortype`, when the failure was a response.
    pub error_code: Option<String>,
    /// The HTTP status, when the failure was a response.
    pub status: Option<u16>,
}

impl Failure {
    /// A failure with no response behind it: DNS, connect, TLS, or a timeout.
    #[must_use]
    pub fn transport() -> Self {
        Self {
            error_code: None,
            status: None,
        }
    }

    /// A failed response.
    #[must_use]
    pub fn response(error_code: Option<String>, status: u16) -> Self {
        Self {
            error_code,
            status: Some(status),
        }
    }

    /// Whether the SDK treats this failure as a throttling one, which also changes the backoff base.
    #[must_use]
    pub fn is_throttling(&self) -> bool {
        self.status == Some(429)
            || self
                .error_code
                .as_deref()
                .is_some_and(|code| THROTTLING_CODES.contains(&code))
    }

    /// Whether the standard strategy retries this failure.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        if self.is_throttling() {
            return true;
        }
        let name = self.error_code.as_deref();
        if name.is_some_and(|name| name == RETRYABLE_EXCEPTION) {
            return true;
        }
        if name.is_some_and(|name| TRANSIENT_CODES.contains(&name)) {
            return true;
        }
        match self.status {
            // A transport failure has no status and always retries, as the SDK's transient check does
            // for a Node error code.
            None => true,
            Some(status) => TRANSIENT_STATUSES.contains(&status),
        }
    }
}

/// `amz-sdk-request`: `attempt=<1-based>; max=<attempts>`.
#[must_use]
pub fn request_header(attempt: u32, max_attempts: u32) -> String {
    format!("attempt={attempt}; max={max_attempts}")
}

/// The delay before the next attempt, in milliseconds, from `defaultDelayDecider` raised to a
/// response's own hint.
///
/// `attempt` is the number of the attempt that failed, counting the first as 1, which is what the
/// SDK passes after incrementing its counter. `jitter` is `Math.random()`: a value, so a recorded
/// retry sequence has stable delays.
#[must_use]
pub fn retry_delay_ms(
    attempt: u32,
    base_ms: f64,
    server_hint: Option<Duration>,
    jitter: f64,
) -> f64 {
    let backoff = (jitter.clamp(0.0, 1.0) * 2_f64.powi(attempt as i32) * base_ms)
        .min(MAXIMUM_DELAY_MS)
        .floor();
    let hint = server_hint
        .map(|hint| hint.as_millis() as f64)
        .unwrap_or(0.0)
        .min(MAXIMUM_DELAY_MS);
    backoff.max(hint)
}

/// The backoff base a failure uses: throttling waits longer, as the SDK's `delayDecider` argument
/// selects.
#[must_use]
pub fn delay_base_ms(failure: &Failure) -> f64 {
    if failure.is_throttling() {
        THROTTLING_DELAY_BASE_MS
    } else {
        DELAY_BASE_MS
    }
}

/// The delay a response asks for: `retry-after` in seconds, else `x-amz-retry-after` in milliseconds.
///
/// The SDK also parses `retry-after` as an HTTP date; the port does not, because a date is a second
/// clock reading inside the request path. A header that is not a number is ignored, as the SDK's own
/// parse of an unparseable value is.
#[must_use]
pub fn server_hint(headers: &crate::headers::Headers) -> Option<Duration> {
    if let Some(value) = headers.get("retry-after") {
        if let Ok(seconds) = value.trim().parse::<f64>() {
            return Some(Duration::from_secs_f64(seconds.max(0.0)));
        }
    }
    if let Some(value) = headers.get("x-amz-retry-after") {
        if let Ok(milliseconds) = value.trim().parse::<f64>() {
            return Some(Duration::from_secs_f64(milliseconds.max(0.0) / 1000.0));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_defaults_are_the_sdk_defaults() {
        assert_eq!(MAX_ATTEMPTS, 3);
        assert_eq!(request_header(1, MAX_ATTEMPTS), "attempt=1; max=3");
        assert_eq!(request_header(2, MAX_ATTEMPTS), "attempt=2; max=3");
    }

    #[test]
    fn a_throttling_failure_is_retryable_with_the_longer_base() {
        for failure in [
            Failure::response(Some("ThrottlingException".to_string()), 400),
            Failure::response(None, 429),
        ] {
            assert!(failure.is_throttling(), "{failure:?}");
            assert!(failure.is_retryable(), "{failure:?}");
            assert_eq!(delay_base_ms(&failure), 500.0);
        }
    }

    #[test]
    fn a_transient_status_or_name_is_retryable() {
        for status in [500u16, 502, 503, 504] {
            assert!(Failure::response(None, status).is_retryable(), "{status}");
        }
        assert!(Failure::response(Some("TimeoutError".to_string()), 400).is_retryable());
        assert!(Failure::response(Some("ModelNotReadyException".to_string()), 400).is_retryable());
        assert!(Failure::response(Some("Unmodeled".to_string()), 500).is_retryable());
    }

    /// Measured: a 403 `AccessDeniedException` produced one request, and a 400 `ThrottlingException`
    /// three. The clock-skew names are not in this strategy's classification.
    #[test]
    fn a_clock_skew_name_is_not_retryable() {
        for name in [
            "AccessDeniedException",
            "AuthFailure",
            "SignatureDoesNotMatch",
        ] {
            assert!(
                !Failure::response(Some(name.to_string()), 403).is_retryable(),
                "{name}"
            );
        }
    }

    #[test]
    fn a_validation_failure_is_not_retryable() {
        let failure = Failure::response(Some("ValidationException".to_string()), 400);
        assert!(!failure.is_retryable());
        assert!(!failure.is_throttling());
        assert_eq!(delay_base_ms(&failure), 100.0);
    }

    #[test]
    fn the_backoff_is_jittered_doubling_and_capped() {
        assert_eq!(retry_delay_ms(1, 100.0, None, 0.5), 100.0);
        assert_eq!(retry_delay_ms(2, 100.0, None, 0.5), 200.0);
        assert_eq!(retry_delay_ms(3, 500.0, None, 0.5), 2000.0);
        // Twice the cap is still the cap.
        assert_eq!(retry_delay_ms(20, 500.0, None, 0.99), MAXIMUM_DELAY_MS);
    }

    #[test]
    fn a_server_hint_raises_the_delay_but_never_past_the_cap() {
        assert_eq!(
            retry_delay_ms(1, 100.0, Some(Duration::from_secs(2)), 0.5),
            2000.0
        );
        assert_eq!(
            retry_delay_ms(1, 100.0, Some(Duration::from_secs(600)), 0.5),
            MAXIMUM_DELAY_MS
        );
        // A hint below the backoff does not shorten it.
        assert_eq!(
            retry_delay_ms(4, 100.0, Some(Duration::from_millis(1)), 0.5),
            800.0
        );
    }

    #[test]
    fn both_hint_headers_are_read() {
        let headers = crate::headers::Headers::from_pairs([("retry-after", "2")]);
        assert_eq!(server_hint(&headers), Some(Duration::from_secs(2)));
        let headers = crate::headers::Headers::from_pairs([("x-amz-retry-after", "1500")]);
        assert_eq!(server_hint(&headers), Some(Duration::from_millis(1500)));
        let headers = crate::headers::Headers::from_pairs([("retry-after", "Wed, 21 Oct 2015")]);
        assert_eq!(server_hint(&headers), None);
    }
}
