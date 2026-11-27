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
    const TEXT_MARKERS: &[&str] = &[
        "overloaded",
        "service unavailable",
        "upstream connect",
        "connection refused",
    ];
    let lowered = error_text.to_lowercase();
    if TEXT_MARKERS.iter().any(|marker| lowered.contains(marker)) {
        return true;
    }
    // `rate.?limit`: the `.` is a regex wildcard, so it matches ANY single character or none -
    // `ratelimit`, `rate limit`, `rate-limit`, `rate_limit` and even `rateXlimit`. Measured:
    // enumerating only the separators I expected would have been wrong.
    rate_limit_at(&lowered)
}

/// Whether `text` contains `rate`, then at most one character, then `limit`.
fn rate_limit_at(text: &str) -> bool {
    text.match_indices("rate").any(|(index, _)| {
        let after = &text[index + "rate".len()..];
        if after.starts_with("limit") {
            return true;
        }
        // One character may intervene. `char_indices` rather than a byte offset, so a multi-byte
        // character is consumed whole, as the regex would.
        let mut characters = after.char_indices();
        match (characters.next(), characters.next()) {
            (Some((_, _)), Some((next, _))) => after[next..].starts_with("limit"),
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
