// Codex's URL resolution and retry policy: `api/openai-codex-responses.ts`.
//
// A correction to how this adapter was scoped, from reading it: codex *does* own real transport
// work - a WebSocket path with zstd-compressed request bodies - but it also has an SSE fallback, and
// most of its 1,719 lines are adapter logic over `prepareResponsesPrompt`/`processResponsesStream`,
// which this crate already implements for `openai-responses`. This module covers the pure decisions
// that must be identical: where a request goes, and whether a failure may be retried.
//
// Measured by extracting the real function bodies from the TypeScript and running them:
//
//     resolveCodexUrl(undefined)                               -> …/backend-api/codex/responses
//     resolveCodexUrl("https://host/custom")                   -> https://host/custom/codex/responses
//     resolveCodexUrl("…/codex")                               -> …/codex/responses
//     resolveCodexUrl("…/codex/responses/")                    -> …/codex/responses
//     resolveCodexWebSocketUrl("http://localhost:8080/v1")     -> ws://localhost:8080/v1/codex/responses
//
// and the retry rules, where the interesting part is that the two axes are independent:
//
//     status 429 + "insufficient_quota"  -> NOT retryable (terminal), even though 429 normally is
//     status 400 + "overloaded"          -> retryable, because the text matched
//     status 200 + "rate limit"          -> retryable, because the text matched
//
// So a status alone never decides: the text can veto a 429 and can permit a 200.

/// `DEFAULT_CODEX_BASE_URL`.
pub const DEFAULT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api";

/// `DEFAULT_MAX_RETRIES`: the SSE retry loop's own default, which is no retry at all.
pub const DEFAULT_MAX_RETRIES: u32 = 0;

/// `BASE_DELAY_MS`: the first backoff step; each later attempt doubles it.
pub const BASE_DELAY_MS: f64 = 1000.0;

/// `DEFAULT_MAX_RETRY_DELAY_MS`: the cap on a delay the *server* asked for.
pub const DEFAULT_MAX_RETRY_DELAY_MS: f64 = 60_000.0;

/// The statuses that are retryable on their own.
const RETRYABLE_STATUSES: &[u16] = &[429, 500, 502, 503, 504];

/// `isTerminalRateLimitError`: a quota or billing failure, which retrying cannot fix.
///
/// The original's regex is `/GoUsageLimitError|FreeUsageLimitError|Monthly usage limit
/// reached|available balance|insufficient_quota|out of budget|quota exceeded|billing/i`. It is
/// case-insensitive, which is why `"QUOTA EXCEEDED"` matches.
#[must_use]
pub fn is_terminal_rate_limit_error(error_text: &str) -> bool {
    const MARKERS: &[&str] = &[
        "gousagelimiterror",
        "freeusagelimiterror",
        "monthly usage limit reached",
        "available balance",
        "insufficient_quota",
        "out of budget",
        "quota exceeded",
        "billing",
    ];
    let lowered = error_text.to_lowercase();
    MARKERS.iter().any(|marker| lowered.contains(marker))
}

/// `isRetryableError`: whether a failure may be tried again.
///
/// Two independent axes. A terminal rate-limit message vetoes a 429 that would otherwise be
/// retryable; and a retryable-sounding message permits any status, including one the list does not
/// name. A test pins both directions, because reading only the status list would get each wrong.
#[must_use]
pub fn is_retryable_error(status: u16, error_text: &str) -> bool {
    if status == 429 && is_terminal_rate_limit_error(error_text) {
        return false;
    }
    if RETRYABLE_STATUSES.contains(&status) {
        return true;
    }
    let lowered = error_text.to_lowercase();
    if lowered.contains("overloaded") {
        return true;
    }
    // `service.?unavailable`, `upstream.?connect`, `connection.?refused`: one wildcard each.
    const PATTERNS: [(&str, &str); 3] = [
        ("service", "unavailable"),
        ("upstream", "connect"),
        ("connection", "refused"),
    ];
    if PATTERNS
        .iter()
        .any(|(left, right)| optional_character_between(&lowered, left, right))
    {
        return true;
    }
    // `rate.?limit` is the same shape.
    optional_character_between(&lowered, "rate", "limit")
}

/// Whether `text` contains `left`, then at most one character, then `right`.
///
/// The original's patterns spell the separator `.?`, which matches *any* single character or none:
/// `service.?unavailable` matches `serviceunavailable`, `service unavailable` and
/// `service-unavailable`, but not `service--unavailable`. Enumerating only the separators I expected
/// was wrong the first time; the suite pins `serviceXunavailable` so it cannot come back.
fn optional_character_between(text: &str, left: &str, right: &str) -> bool {
    text.match_indices(left).any(|(index, _)| {
        let after = &text[index + left.len()..];
        if after.starts_with(right) {
            return true;
        }
        // One character may intervene. `char_indices` rather than a byte offset, so a multi-byte
        // character is consumed whole, as the regex would.
        let mut characters = after.char_indices();
        match (characters.next(), characters.next()) {
            (Some(_), Some((next, _))) => after[next..].starts_with(right),
            _ => false,
        }
    })
}

/// `resolveCodexUrl`: the base URL, normalised to end in `/codex/responses`.
///
/// A blank base falls back to [`DEFAULT_CODEX_BASE_URL`]. Trailing slashes are dropped, then the
/// path is completed: an already-complete URL is left alone, a base ending in `/codex` gains
/// `/responses`, and anything else gains `/codex/responses`.
#[must_use]
pub fn resolve_codex_url(base_url: Option<&str>) -> String {
    let raw = match base_url {
        Some(value) if !value.trim().is_empty() => value,
        _ => DEFAULT_CODEX_BASE_URL,
    };
    let normalized = raw.trim_end_matches('/');
    if normalized.ends_with("/codex/responses") {
        return normalized.to_string();
    }
    if normalized.ends_with("/codex") {
        return format!("{normalized}/responses");
    }
    format!("{normalized}/codex/responses")
}

/// `resolveCodexWebSocketUrl`: the same URL with its scheme switched to `ws`/`wss`.
#[must_use]
pub fn resolve_codex_websocket_url(base_url: Option<&str>) -> String {
    let url = resolve_codex_url(base_url);
    if let Some(rest) = url.strip_prefix("https://") {
        return format!("wss://{rest}");
    }
    if let Some(rest) = url.strip_prefix("http://") {
        return format!("ws://{rest}");
    }
    url
}

/// `getRetryAfterDelayMs`: the delay the server asked for, in milliseconds.
///
/// `retry-after-ms` wins over `retry-after`, which may be a number of seconds or an HTTP date. A
/// negative result is clamped to zero, and a value that cannot be parsed at all means "no request",
/// so the caller falls back to its own backoff.
#[must_use]
pub fn get_retry_after_delay_ms(headers: &crate::headers::Headers, now_ms: f64) -> Option<f64> {
    if let Some(retry_after_ms) = headers.get("retry-after-ms") {
        // `Number("")` is 0, so an empty value is a zero delay rather than no value at all.
        if retry_after_ms.is_empty() {
            return Some(0.0);
        }
        if let Ok(millis) = retry_after_ms.trim().parse::<f64>() {
            if millis.is_finite() {
                return Some(millis.max(0.0));
            }
        }
    }
    let retry_after = headers.get("retry-after")?;
    if retry_after.is_empty() {
        return None;
    }
    if let Ok(seconds) = retry_after.trim().parse::<f64>() {
        if seconds.is_finite() {
            return Some((seconds * 1000.0).max(0.0));
        }
    }
    crate::retry::parse_http_date(retry_after).map(|date| (date - now_ms).max(0.0))
}

/// `validateRetryDelayMs`: the delay, or the failure a cap turns it into.
///
/// A cap of `0` disables the check, which is the caller's way of saying "wait as long as the server
/// says".
///
/// # Errors
///
/// The message of `RetryDelayExceededError` when the delay is over the cap.
pub fn validate_retry_delay_ms(
    delay_ms: f64,
    max_retry_delay_ms: Option<f64>,
) -> Result<f64, String> {
    let max_retry_delay_ms = max_retry_delay_ms.unwrap_or(DEFAULT_MAX_RETRY_DELAY_MS);
    if max_retry_delay_ms > 0.0 && delay_ms > max_retry_delay_ms {
        return Err(format!(
            "Server requested {}s retry delay (max: {}s)",
            (delay_ms / 1000.0).ceil(),
            (max_retry_delay_ms / 1000.0).ceil()
        ));
    }
    Ok(delay_ms)
}

/// `BASE_DELAY_MS * 2 ** attempt`: the backoff for an attempt with no server hint.
#[must_use]
pub fn backoff_delay_ms(attempt: u32) -> f64 {
    BASE_DELAY_MS * 2f64.powi(i32::try_from(attempt).unwrap_or(i32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every row measured from the original.
    #[test]
    fn the_measured_url_table() {
        let table: &[(Option<&str>, &str)] = &[
            (None, "https://chatgpt.com/backend-api/codex/responses"),
            (Some(""), "https://chatgpt.com/backend-api/codex/responses"),
            (
                Some("   "),
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Some("https://chatgpt.com/backend-api"),
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Some("https://chatgpt.com/backend-api/"),
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Some("https://chatgpt.com/backend-api/codex"),
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Some("https://chatgpt.com/backend-api/codex/"),
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Some("https://chatgpt.com/backend-api/codex/responses"),
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Some("https://chatgpt.com/backend-api/codex/responses/"),
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Some("https://host/custom"),
                "https://host/custom/codex/responses",
            ),
        ];
        for (input, expected) in table {
            assert_eq!(resolve_codex_url(*input), *expected, "input {input:?}");
        }
    }

    #[test]
    fn the_websocket_url_switches_the_scheme_only() {
        assert_eq!(
            resolve_codex_websocket_url(None),
            "wss://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(
            resolve_codex_websocket_url(Some("http://localhost:8080/v1")),
            "ws://localhost:8080/v1/codex/responses"
        );
    }

    #[test]
    fn the_measured_terminal_markers() {
        for text in [
            "GoUsageLimitError",
            "FreeUsageLimitError",
            "Monthly usage limit reached",
            "available balance",
            "insufficient_quota",
            "out of budget",
            "quota exceeded",
            "billing issue",
            "QUOTA EXCEEDED",
        ] {
            assert!(is_terminal_rate_limit_error(text), "terminal: {text}");
        }
    }

    #[test]
    fn a_plain_rate_limit_is_not_terminal() {
        // Measured: this is the difference between retrying and not.
        assert!(!is_terminal_rate_limit_error("rate limit exceeded"));
        assert!(!is_terminal_rate_limit_error("unrelated"));
        assert!(!is_terminal_rate_limit_error(""));
    }

    #[test]
    fn a_terminal_message_vetoes_an_otherwise_retryable_status() {
        // The trap: 429 is in the retryable list, but a quota message makes it terminal.
        assert!(is_retryable_error(429, "unrelated"));
        assert!(!is_retryable_error(429, "insufficient_quota"));
        assert!(!is_retryable_error(429, "quota exceeded"));
    }

    #[test]
    fn retryable_text_permits_a_status_the_list_does_not_name() {
        for status in [200, 400, 401, 403, 408] {
            assert!(
                is_retryable_error(status, "overloaded"),
                "overloaded at {status}"
            );
            assert!(
                is_retryable_error(status, "rate limit"),
                "rate limit at {status}"
            );
        }
        assert!(is_retryable_error(200, "service unavailable"));
        assert!(is_retryable_error(200, "upstream connect"));
        assert!(is_retryable_error(200, "connection refused"));
        assert!(is_retryable_error(200, "rate_limit"));
    }

    /// `rate.?limit`'s dot is a wildcard, so ANY single character matches - including one I did not
    /// enumerate. Measured: `rate_limit` and `rateXlimit` are both retryable.
    #[test]
    fn the_rate_limit_wildcard_matches_any_single_character() {
        for text in [
            "ratelimit",
            "rate limit",
            "rate-limit",
            "rate_limit",
            "rateXlimit",
            "rateZlimit",
        ] {
            assert!(is_retryable_error(200, text), "matches: {text}");
        }
        // Two intervening characters do not, because `.` matches exactly one.
        assert!(!is_retryable_error(200, "rate__limit"));
    }

    /// The other three patterns spell the same wildcard, which the port must not narrow to a space.
    #[test]
    fn the_other_wildcards_match_any_single_character_too() {
        for text in [
            "serviceunavailable",
            "service unavailable",
            "service-unavailable",
            "serviceXunavailable",
            "upstreamconnect",
            "upstream connect",
            "upstreamXconnect",
            "connectionrefused",
            "connection refused",
            "connectionXrefused",
        ] {
            assert!(is_retryable_error(200, text), "matches: {text}");
        }
        assert!(!is_retryable_error(200, "service__unavailable"));
        assert!(!is_retryable_error(200, "connection__refused"));
        assert!(is_retryable_error(200, "OVERLOADED"));
    }

    #[test]
    fn the_server_delay_is_read_from_either_header() {
        let headers = crate::headers::Headers::from_pairs([("retry-after-ms", "5")]);
        assert_eq!(get_retry_after_delay_ms(&headers, 0.0), Some(5.0));
        let headers = crate::headers::Headers::from_pairs([("retry-after", "2")]);
        assert_eq!(get_retry_after_delay_ms(&headers, 0.0), Some(2000.0));
        // A negative value is clamped, and an HTTP date becomes the time left from `now`.
        let headers = crate::headers::Headers::from_pairs([("retry-after", "-3")]);
        assert_eq!(get_retry_after_delay_ms(&headers, 0.0), Some(0.0));
        let headers =
            crate::headers::Headers::from_pairs([("retry-after", "Thu, 01 Jan 1970 00:01:00 GMT")]);
        assert_eq!(get_retry_after_delay_ms(&headers, 30_000.0), Some(30_000.0));
        let headers = crate::headers::Headers::new();
        assert_eq!(get_retry_after_delay_ms(&headers, 0.0), None);
    }

    #[test]
    fn a_delay_over_the_cap_is_refused_and_zero_disables_the_cap() {
        assert_eq!(validate_retry_delay_ms(5000.0, None), Ok(5000.0));
        assert_eq!(validate_retry_delay_ms(5000.0, Some(5000.0)), Ok(5000.0));
        assert_eq!(
            validate_retry_delay_ms(5000.0, Some(1000.0)),
            Err("Server requested 5s retry delay (max: 1s)".to_string())
        );
        assert_eq!(validate_retry_delay_ms(900_000.0, Some(0.0)), Ok(900_000.0));
    }

    #[test]
    fn the_backoff_doubles_with_each_attempt() {
        assert_eq!(backoff_delay_ms(0), 1000.0);
        assert_eq!(backoff_delay_ms(1), 2000.0);
        assert_eq!(backoff_delay_ms(2), 4000.0);
        assert_eq!(backoff_delay_ms(3), 8000.0);
    }

    #[test]
    fn the_status_list_is_exactly_the_measured_one() {
        for status in [429, 500, 502, 503, 504] {
            assert!(
                is_retryable_error(status, "unrelated"),
                "retryable {status}"
            );
        }
        for status in [200, 400, 401, 403, 408, 529] {
            assert!(
                !is_retryable_error(status, "unrelated"),
                "not retryable {status}"
            );
        }
    }

    #[test]
    fn a_quota_message_on_a_5xx_is_still_retryable() {
        // Only a 429 consults the terminal check; a 500 with the same text is retried.
        assert!(is_retryable_error(500, "insufficient_quota"));
    }
}
