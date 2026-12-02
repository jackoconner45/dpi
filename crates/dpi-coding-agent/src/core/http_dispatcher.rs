// The HTTP idle timeout setting: its choices, and the text a settings screen shows for it.
//
// `core/http-dispatcher.ts` is mostly undici wiring: it installs a global dispatcher, folds the proxy
// environment into it, and swaps the process-wide `fetch` for undici's. None of that has a
// counterpart here - this crate ships no HTTP client and no global fetch - so that half is not
// ported. What is ported is the half that settings need and that is pure: the accepted timeout
// values, [`parse_http_idle_timeout_ms`] converting a settings value, and
// [`format_http_idle_timeout_ms`] rendering it back for a label.
//
// ## What is not ported, and why
//
//   * `configureHttpDispatcher` builds an `undici.EnvHttpProxyAgent`, sets it as the global
//     dispatcher and calls `undici.install()`. There is no undici, no global dispatcher and no global
//     `fetch` in this crate; a port would be a no-op with a misleading name.
//   * `applyHttpProxySettings` writes `HTTP_PROXY`/`HTTPS_PROXY` into `process.env`. Setting the
//     process environment is `unsafe` in Rust 2024 (other threads may be reading it) and this crate
//     denies `unsafe`, so the caller owns the environment it starts the process with.
//
// ## The value shapes
//
// A settings value is whatever the settings file held, so [`parse_http_idle_timeout_ms`] takes a
// [`JsonValue`] and answers like the original's `unknown` parameter: a string is trimmed and either
// names `disabled` or is read as a number, a number must be finite and non-negative and is floored,
// and anything else means "not set".

use dpi_ai_core::JsonValue;

/// The idle timeout the dispatcher used when nothing else was configured: five minutes.
pub const DEFAULT_HTTP_IDLE_TIMEOUT_MS: f64 = 300_000.0;

/// The values the settings screen offers, in order.
///
/// The original's `HTTP_IDLE_TIMEOUT_CHOICES` is `as const`, so the labels are exactly these strings.
pub const HTTP_IDLE_TIMEOUT_CHOICES: &[(&str, f64)] = &[
    ("30 sec", 30_000.0),
    ("1 min", 60_000.0),
    ("2 min", 120_000.0),
    ("5 min", 300_000.0),
    ("disabled", 0.0),
];

/// Reads the idle-timeout setting, or `None` when the value is not one.
///
/// `0` means disabled, which is why it is a valid answer and `None` is reserved for "unreadable".
#[must_use]
pub fn parse_http_idle_timeout_ms(value: &JsonValue) -> Option<f64> {
    match value {
        JsonValue::String(text) => {
            let trimmed = text.trim();
            if trimmed.eq_ignore_ascii_case("disabled") {
                return Some(0.0);
            }
            if trimmed.is_empty() {
                return None;
            }
            let number = js_number(trimmed)?;
            parse_http_idle_timeout_ms(&JsonValue::Number(dpi_ai_core::JsNumber::new(number)))
        }
        JsonValue::Number(number) => {
            let value = number.get();
            if !value.is_finite() || value < 0.0 {
                return None;
            }
            Some(value.floor())
        }
        _ => None,
    }
}

/// The label for a timeout: a choice's own text when it is one of them, else seconds.
///
/// The fallback is `${timeoutMs / 1000} sec`, formatted the way JavaScript prints the quotient:
/// `45 sec` for 45000, `1.5 sec` for 1500.
#[must_use]
pub fn format_http_idle_timeout_ms(timeout_ms: f64) -> String {
    if let Some((label, _)) = HTTP_IDLE_TIMEOUT_CHOICES
        .iter()
        .find(|(_, value)| *value == timeout_ms)
    {
        return (*label).to_owned();
    }
    format!(
        "{} sec",
        dpi_ai_core::JsNumber::new(timeout_ms / 1000.0).to_json_text()
    )
}

/// `Number(text)` for a trimmed string: decimal, exponent, `Infinity`, and the `0x`/`0b`/`0o` forms.
///
/// A settings file's string is a trust boundary, so this recognises exactly what JavaScript's
/// `Number` does for the shapes a timeout is written in, and `None` (JavaScript's `NaN`) for
/// everything else.
fn js_number(text: &str) -> Option<f64> {
    if text.is_empty() {
        // `Number("")` is `0`, but the caller has already answered the empty string with `None`.
        return Some(0.0);
    }
    let lower = text.to_ascii_lowercase();
    if let Some(digits) = lower.strip_prefix("0x") {
        return u64::from_str_radix(digits, 16)
            .ok()
            .map(|value| value as f64);
    }
    if let Some(digits) = lower.strip_prefix("0b") {
        return u64::from_str_radix(digits, 2)
            .ok()
            .map(|value| value as f64);
    }
    if let Some(digits) = lower.strip_prefix("0o") {
        return u64::from_str_radix(digits, 8)
            .ok()
            .map(|value| value as f64);
    }
    match lower.as_str() {
        "infinity" | "+infinity" => return Some(f64::INFINITY),
        "-infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // Rust's parser accepts everything else JavaScript's does for a plain decimal (including a sign
    // and an exponent) and rejects the rest.
    text.parse::<f64>().ok().filter(|value| !value.is_nan())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> JsonValue {
        JsonValue::String(text.to_owned())
    }

    #[test]
    fn the_disabled_spelling_is_zero() {
        assert_eq!(parse_http_idle_timeout_ms(&value("disabled")), Some(0.0));
        assert_eq!(parse_http_idle_timeout_ms(&value("DISABLED")), Some(0.0));
        assert_eq!(parse_http_idle_timeout_ms(&value(" disabled ")), Some(0.0));
    }

    #[test]
    fn a_numeric_string_is_floored() {
        assert_eq!(parse_http_idle_timeout_ms(&value("1500")), Some(1500.0));
        assert_eq!(parse_http_idle_timeout_ms(&value(" 1500.9 ")), Some(1500.0));
        assert_eq!(parse_http_idle_timeout_ms(&value("0x10")), Some(16.0));
        assert_eq!(parse_http_idle_timeout_ms(&value("1e3")), Some(1000.0));
    }

    #[test]
    fn an_unreadable_value_is_not_set() {
        assert_eq!(parse_http_idle_timeout_ms(&value("")), None);
        assert_eq!(parse_http_idle_timeout_ms(&value("soon")), None);
        assert_eq!(parse_http_idle_timeout_ms(&value("Infinity")), None);
        assert_eq!(parse_http_idle_timeout_ms(&JsonValue::Bool(true)), None);
        assert_eq!(
            parse_http_idle_timeout_ms(&JsonValue::Number(dpi_ai_core::JsNumber::new(-1.0))),
            None
        );
    }

    #[test]
    fn a_choice_keeps_its_label_and_anything_else_is_seconds() {
        assert_eq!(format_http_idle_timeout_ms(300_000.0), "5 min");
        assert_eq!(format_http_idle_timeout_ms(0.0), "disabled");
        assert_eq!(format_http_idle_timeout_ms(45_000.0), "45 sec");
        assert_eq!(format_http_idle_timeout_ms(1500.0), "1.5 sec");
    }
}
