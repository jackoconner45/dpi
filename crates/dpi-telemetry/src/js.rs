// The JavaScript value semantics the contract's observable output depends on.
//
// Three things print or compare the way V8 does rather than the way the nearest Rust name does:
// attribute values reach `render_trace` through `JSON.stringify`, span times are rounded with
// `Math.round` (halves toward +Infinity), and attribute bags are JavaScript objects, whose property
// order is not insertion order. Each is a small function here because every crate that ports part of
// dpi needs its own copy of the JavaScript number rules; this workspace has no crate that owns them
// (`dpi-tui`, `dpi-schema` and `dpi-mcp` each carry theirs).

/// `Math.round`: the closest integer, halves rounded toward +Infinity.
///
/// `f64::round` rounds halves away from zero, so `Math.round(-0.5)` (which is `-0`) and
/// `f64::round(-0.5)` (which is `-1`) disagree. Span times are rounded to the microsecond, where a
/// value on a half-microsecond boundary would otherwise print one microsecond short.
pub fn round(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        // `floor` is already `-0` for values in (-0.5, 0), which is the sign JavaScript produces.
        floor
    }
}

/// `Number.prototype.toString()` for any double: the shortest text that reads back as the same value,
/// with JavaScript's exponent thresholds.
///
/// JavaScript prints plain notation for magnitudes in `[1e-6, 1e21)` and exponent notation outside
/// it, as `1e+21` and `1.5e-7`. Rust's `Display` never switches to exponent notation, so a stored
/// `startedMs` in a cursor would gain a run of zeros that the original does not print. Both
/// formatters pick the shortest round-tripping digits, so they agree on every integer; a value that
/// sits exactly between two shortest candidates is a tie-break inside the ECMAScript algorithm, and
/// both texts parse back to the same double.
pub fn number_to_string(value: f64) -> String {
    if !value.is_finite() {
        return if value.is_nan() {
            "NaN".to_string()
        } else if value > 0.0 {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        };
    }
    if value == 0.0 {
        // `String(-0)` is `"0"`.
        return "0".to_string();
    }
    let magnitude = value.abs();
    if (1e-6..1e21).contains(&magnitude) {
        return format!("{value}");
    }
    let exponential = format!("{value:e}");
    let (mantissa, exponent) = exponential
        .split_once('e')
        .expect("exponential format always contains an exponent");
    let exponent: i32 = exponent.parse().expect("integer exponent");
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{}", exponent.abs())
}

/// `JSON.stringify` for a string: quoted, with the characters JSON requires escaped.
///
/// `render_trace` prints attribute values this way, so the quoting is display output: `\b`, `\f`,
/// `\n`, `\r` and `\t` use their short forms, every other control character below U+0020 becomes
/// `\u00xx` in lowercase hex, and everything else (including DEL and C1 controls) is written raw, as
/// `JSON.stringify` writes it.
pub fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}

/// Whether a character is C0, DEL or C1: the original renderer's control-character class.
///
/// The renderer escapes exactly this set, so it is spelled as the range rather than taken from
/// `char::is_control`, whose definition is a Unicode category and could gain members with a new
/// table.
pub fn is_control(character: char) -> bool {
    matches!(character, '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}')
}

/// Whether `name` is a JavaScript array index: a canonical decimal integer in `[0, 2^32 - 1)`.
///
/// Such keys come first in a JavaScript object, in ascending numeric order, before the keys in
/// insertion order. Attribute names are normally dotted, but an object built from a transport's
/// JSON can carry `"0"`, and the renderer prints attributes in property order.
pub fn array_index(name: &str) -> Option<u32> {
    if name.is_empty() || name.len() > 10 || !name.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // `"0"` is canonical but `"00"` and `"01"` are not: `String(Number(key)) === key` decides.
    if name.len() > 1 && name.starts_with('0') {
        return None;
    }
    let value: u64 = name.parse().ok()?;
    if value < u64::from(u32::MAX) {
        Some(value as u32)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_like_javascript() {
        assert_eq!(number_to_string(1000.25), "1000.25");
        assert_eq!(number_to_string(1793789452816.123), "1793789452816.123");
        assert_eq!(number_to_string(0.30000000000000004), "0.30000000000000004");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1e20), "100000000000000000000");
        assert_eq!(number_to_string(1e-6), "0.000001");
        assert_eq!(number_to_string(1.5e-7), "1.5e-7");
        assert_eq!(number_to_string(-0.0), "0");
        assert_eq!(number_to_string(f64::NAN), "NaN");
    }

    #[test]
    fn round_follows_javascript_on_ties() {
        assert_eq!(round(0.5), 1.0);
        assert_eq!(round(-0.5), 0.0);
        assert!(round(-0.5).is_sign_positive());
        assert_eq!(round(0.49999999999999994), 0.0);
        assert_eq!(round(2.5), 3.0);
    }

    #[test]
    fn strings_quote_like_json() {
        assert_eq!(quote("a b"), "\"a b\"");
        assert_eq!(quote("line\n\"two\""), "\"line\\n\\\"two\\\"\"");
        assert_eq!(quote("\u{1b}\u{7f}"), "\"\\u001b\u{7f}\"");
    }

    #[test]
    fn array_indices_are_canonical() {
        assert_eq!(array_index("0"), Some(0));
        assert_eq!(array_index("12"), Some(12));
        assert_eq!(array_index("01"), None);
        assert_eq!(array_index("4294967295"), None);
        assert_eq!(array_index("1.5"), None);
        assert_eq!(array_index("a"), None);
    }
}
