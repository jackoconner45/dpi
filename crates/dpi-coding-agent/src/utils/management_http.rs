// The management HTTP transport: a fetch with bounded immediate retries.
//
// `utils/management-http.ts` is a transport-level helper for idempotent management requests (version
// checks, catalogues, downloads). It is not used for model operations: those can fail after the
// request starts, which is why their caller retries by meaning instead.
//
// ## Not the HTTP itself
//
// The original is a wrapper around Node's global `fetch` (undici). This crate has no HTTP client and
// no global fetch - see the crate docs on the dependency set - so the request is expressed as a
// trait object: [`ManagementFetch`]. The scheduling below is the part that carries policy, and it is
// ported in full:
//
//   * Retries are bounded, immediate (no backoff), and shared with transient status codes.
//   * Caller cancellation and the overall `timeout_ms` are terminal; the per-attempt timeout is not,
//     because its whole purpose is to let a hung connection be retried.
//   * The statuses that count as transient are the original's seven: 408, 425, 429, 500, 502, 503,
//     504.
//
// A caller supplies the transport: `dpi-mcp`'s reqwest-backed fetch implements the same shape, and a
// test supplies a scripted one. `Deadline` is a plain "milliseconds since the start of this call"
// value rather than a clock type, because the crate's convention is that the host owns the clock;
// tokio's `Instant` is what [`ManagementFetch`] implementations and this module use for elapsed
// time, since both are already inside a runtime.

use std::future::Future;
use std::pin::Pin;

use dpi_ai_core::CancelToken;

/// A status a retry may fix.
const RETRYABLE_STATUS_CODES: [u16; 7] = [408, 425, 429, 500, 502, 503, 504];

/// The default number of additional attempts after the first.
const DEFAULT_MAX_RETRIES: u32 = 2;

/// How a retry policy is configured, mirroring `FetchRetryOptions`.
#[derive(Clone, Debug, Default)]
pub struct FetchRetryOptions {
    /// Attempts after the initial request. `None` means two.
    ///
    /// The original treats a non-finite value as the default and a negative one as zero, which is
    /// what [`FetchRetryOptions::retries`] computes.
    pub max_retries: Option<f64>,
    /// Whether a transient status is retried as well as a transport failure. Defaults to `true`.
    pub retry_on_status: Option<bool>,
    /// The budget shared by every attempt, in milliseconds.
    pub timeout_ms: Option<u64>,
    /// A per-attempt timeout, in milliseconds. A fresh budget applies to each attempt.
    pub attempt_timeout_ms: Option<u64>,
}

impl FetchRetryOptions {
    /// The number of retries this policy allows: two by default, floored, and never negative.
    #[must_use]
    pub fn retries(&self) -> u32 {
        match self.max_retries {
            None => DEFAULT_MAX_RETRIES,
            Some(value) if !value.is_finite() => DEFAULT_MAX_RETRIES,
            Some(value) => {
                if value <= 0.0 {
                    0
                } else if value >= f64::from(u32::MAX) {
                    u32::MAX
                } else {
                    value.floor() as u32
                }
            }
        }
    }

    /// Whether a transient status is retried.
    #[must_use]
    pub fn retries_status(&self) -> bool {
        self.retry_on_status.unwrap_or(true)
    }
}

/// One request, as the original's `fetch(input, init)` sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchRequest {
    /// The URL.
    pub url: String,
    /// The request headers, in the order they are sent.
    pub headers: Vec<(String, String)>,
}

/// A response, reduced to the parts the retry policy reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchResponse {
    /// The status code.
    pub status: u16,
    /// The body's bytes.
    pub body: Vec<u8>,
}

impl FetchResponse {
    /// Whether the status is a 2xx.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Why an attempt failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The transport failed: no response at all.
    Transport(String),
    /// The caller's cancellation token was set, which is terminal.
    Cancelled,
    /// The overall budget was exhausted, which is terminal.
    TimedOut,
    /// The current attempt's own budget was exhausted, which is retried.
    AttemptTimedOut,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::Transport(message) => formatter.write_str(message),
            FetchError::Cancelled => formatter.write_str("the request was cancelled"),
            FetchError::TimedOut => formatter.write_str("the request timed out"),
            FetchError::AttemptTimedOut => formatter.write_str("the attempt timed out"),
        }
    }
}

impl std::error::Error for FetchError {}

/// A boxed future, so the transport can be a trait object.
pub type FetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send + 'a>>;

/// The transport contract: one attempt, with its own deadline.
///
/// `attempt_timeout` is `None` when no per-attempt budget is configured; an implementation that
/// honours a deadline must answer [`FetchError::AttemptTimedOut`] when it expires, because that is
/// what makes the attempt retryable.
pub trait ManagementFetch {
    /// Performs one request.
    fn fetch(&self, request: &FetchRequest, attempt_timeout: Option<u64>) -> FetchFuture<'_>;
}

/// Fetches with a bounded immediate retry.
///
/// Cancellation and the overall budget are terminal, the per-attempt budget is not, and a transient
/// status is retried only while attempts remain. The last attempt's answer is returned as it came,
/// including a transient status: the policy decides how many times to ask, not what counts as an
/// answer.
pub async fn fetch_with_retry(
    transport: &dyn ManagementFetch,
    request: &FetchRequest,
    options: &FetchRetryOptions,
    cancel: Option<&CancelToken>,
) -> Result<FetchResponse, FetchError> {
    let max_retries = options.retries();
    let retry_on_status = options.retries_status();
    let started = tokio::time::Instant::now();
    let overall_deadline = options
        .timeout_ms
        .filter(|timeout| *timeout > 0)
        .map(|timeout| started + std::time::Duration::from_millis(timeout));
    let attempt_timeout = options.attempt_timeout_ms.filter(|timeout| *timeout > 0);

    let mut attempt: u32 = 0;
    loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(FetchError::Cancelled);
        }
        if overall_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            return Err(FetchError::TimedOut);
        }

        match transport.fetch(request, attempt_timeout).await {
            Ok(response) => {
                let transient = RETRYABLE_STATUS_CODES.contains(&response.status);
                if !retry_on_status || !transient || attempt >= max_retries {
                    return Ok(response);
                }
                // The response is discarded before the retry; a body that was already read is
                // simply dropped.
            }
            Err(error) => {
                // Cancellation and the overall budget end the call; the per-attempt budget exists
                // to be retried, and a transport failure is retried while attempts remain.
                let terminal = matches!(error, FetchError::Cancelled | FetchError::TimedOut);
                if terminal || attempt >= max_retries {
                    return Err(error);
                }
            }
        }
        attempt = attempt.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// A transport that answers from a script and records what it was asked.
    struct Scripted {
        answers: RefCell<Vec<Result<FetchResponse, FetchError>>>,
        calls: RefCell<usize>,
    }

    impl Scripted {
        fn new(answers: Vec<Result<FetchResponse, FetchError>>) -> Self {
            Self {
                answers: RefCell::new(answers),
                calls: RefCell::new(0),
            }
        }

        fn calls(&self) -> usize {
            *self.calls.borrow()
        }
    }

    impl ManagementFetch for Scripted {
        fn fetch(&self, _request: &FetchRequest, _timeout: Option<u64>) -> FetchFuture<'_> {
            *self.calls.borrow_mut() += 1;
            let answer = {
                let mut answers = self.answers.borrow_mut();
                if answers.is_empty() {
                    Err(FetchError::Transport("the script ran out".to_owned()))
                } else {
                    answers.remove(0)
                }
            };
            Box::pin(async move { answer })
        }
    }

    fn request() -> FetchRequest {
        FetchRequest {
            url: "https://example.com/api/latest-version".to_owned(),
            headers: vec![("accept".to_owned(), "application/json".to_owned())],
        }
    }

    fn ok(status: u16) -> Result<FetchResponse, FetchError> {
        Ok(FetchResponse {
            status,
            body: Vec::new(),
        })
    }

    #[tokio::test]
    async fn a_transient_status_is_retried_the_configured_number_of_times() {
        let transport = Scripted::new(vec![ok(500), ok(503), ok(200)]);
        let result = fetch_with_retry(&transport, &request(), &FetchRetryOptions::default(), None)
            .await
            .expect("the third answer is ok");
        assert_eq!(result.status, 200);
        assert_eq!(transport.calls(), 3);
    }

    #[tokio::test]
    async fn the_last_transient_status_is_returned_rather_than_retried_forever() {
        let transport = Scripted::new(vec![ok(500), ok(500), ok(500), ok(200)]);
        let result = fetch_with_retry(&transport, &request(), &FetchRetryOptions::default(), None)
            .await
            .expect("a status is an answer");
        assert_eq!(result.status, 500);
        assert_eq!(transport.calls(), 3, "one attempt plus two retries");
    }

    #[tokio::test]
    async fn status_retries_can_be_turned_off() {
        let transport = Scripted::new(vec![ok(500), ok(200)]);
        let options = FetchRetryOptions {
            retry_on_status: Some(false),
            ..FetchRetryOptions::default()
        };
        let result = fetch_with_retry(&transport, &request(), &options, None)
            .await
            .expect("a status is an answer");
        assert_eq!(result.status, 500);
        assert_eq!(transport.calls(), 1);
    }

    #[tokio::test]
    async fn a_cancelled_token_is_terminal() {
        let transport = Scripted::new(vec![ok(500), ok(200)]);
        let token = CancelToken::new();
        token.cancel();
        let error = fetch_with_retry(
            &transport,
            &request(),
            &FetchRetryOptions::default(),
            Some(&token),
        )
        .await
        .expect_err("a cancelled call does not fetch");
        assert_eq!(error, FetchError::Cancelled);
        assert_eq!(transport.calls(), 0);
    }

    #[tokio::test]
    async fn an_attempt_timeout_is_retried_but_a_transport_error_is_too() {
        let transport = Scripted::new(vec![
            Err(FetchError::AttemptTimedOut),
            Err(FetchError::Transport("connection reset".to_owned())),
            ok(200),
        ]);
        let result = fetch_with_retry(&transport, &request(), &FetchRetryOptions::default(), None)
            .await
            .expect("the third attempt answers");
        assert_eq!(result.status, 200);
        assert_eq!(transport.calls(), 3);
    }

    #[tokio::test]
    async fn a_transport_error_past_the_retry_budget_is_returned() {
        let transport = Scripted::new(vec![
            Err(FetchError::Transport("one".to_owned())),
            Err(FetchError::Transport("two".to_owned())),
            Err(FetchError::Transport("three".to_owned())),
        ]);
        let error = fetch_with_retry(&transport, &request(), &FetchRetryOptions::default(), None)
            .await
            .expect_err("every attempt failed");
        assert_eq!(error, FetchError::Transport("three".to_owned()));
        assert_eq!(transport.calls(), 3);
    }

    #[test]
    fn retry_counts_follow_the_original() {
        let retries = |value: Option<f64>| {
            FetchRetryOptions {
                max_retries: value,
                ..FetchRetryOptions::default()
            }
            .retries()
        };
        assert_eq!(retries(None), 2);
        assert_eq!(retries(Some(0.0)), 0);
        assert_eq!(retries(Some(-1.0)), 0);
        assert_eq!(retries(Some(4.9)), 4);
        assert_eq!(retries(Some(f64::NAN)), 2);
        assert_eq!(retries(Some(f64::INFINITY)), 2);
    }
}
