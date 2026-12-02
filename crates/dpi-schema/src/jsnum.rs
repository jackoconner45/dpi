// The JavaScript number and string semantics the original's messages and coercion depend on.

use std::cmp::Ordering;

use crate::bigint::BigInt;

/// `Number.prototype.toString()` for a finite double: the shortest text that reads back as the same
/// value, with JavaScript's exponent thresholds.
///
/// JavaScript prints plain notation for magnitudes in `[1e-6, 1e21)` and exponent notation outside
/// it, with `e+21` and `e-7`. Rust's `Display` never switches to exponent notation, so a message that
/// prints a bound (`expected >= 1e+21`) would differ. Both format the shortest round-tripping digits,
/// so they agree except on a value that sits exactly between two shortest candidates, where the
/// choice is a tie-break inside the ECMAScript algorithm; the two texts parse back to the same double,
/// so no comparison changes meaning.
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
        // `String(-0)` is "0".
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

/// `Number(text)`: the double a JSON number text denotes, or `None` for text that is not a number.
///
/// Rust's own `f64` parser is correctly rounded and follows the same rules for the grammar JSON
/// allows, but it also accepts `inf`, `NaN` and `1_0`, which `Number()` rejects. That grammar is
/// checked here so a coercion never turns `"inf"` into a number.
pub fn parse_number(text: &str) -> Option<f64> {
    let body = text.strip_prefix('-').unwrap_or(text);
    if body.is_empty() || !body.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut seen_dot = false;
    let mut seen_exp = false;
    let mut previous = 0u8;
    for &byte in body.as_bytes() {
        match byte {
            b'0'..=b'9' => {}
            b'.' if !seen_dot && !seen_exp => seen_dot = true,
            b'e' | b'E' if !seen_exp => {
                seen_exp = true;
                // An exponent must introduce at least one digit, optionally signed.
                let next = body.as_bytes().get(body.len() - 1);
                next?;
            }
            b'+' | b'-' if previous == b'e' || previous == b'E' => {}
            _ => return None,
        }
        previous = byte;
    }
    if seen_exp && !previous.is_ascii_digit() {
        return None;
    }
    if body.ends_with('.') {
        return None;
    }
    let value: f64 = text.parse().ok()?;
    Some(value)
}

/// `Number("")` is 0, and so is a string of only whitespace; `Number(" 12 ")` is 12.
///
/// `to_number` is `Number()`: the full conversion a coercion may apply to a string, including hex
/// literals and `Infinity`, which `parse_number` alone rejects.
pub fn to_number(text: &str) -> f64 {
    let trimmed = text.trim_matches(is_js_whitespace);
    if trimmed.is_empty() {
        return 0.0;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return u128::from_str_radix(hex, 16)
            .map(|value| value as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(octal) = trimmed
        .strip_prefix("0o")
        .or_else(|| trimmed.strip_prefix("0O"))
    {
        return u128::from_str_radix(octal, 8)
            .map(|value| value as f64)
            .unwrap_or(f64::NAN);
    }
    if let Some(binary) = trimmed
        .strip_prefix("0b")
        .or_else(|| trimmed.strip_prefix("0B"))
    {
        return u128::from_str_radix(binary, 2)
            .map(|value| value as f64)
            .unwrap_or(f64::NAN);
    }
    parse_number(trimmed).unwrap_or(f64::NAN)
}

/// `String.prototype.trim`'s whitespace set: WhiteSpace and LineTerminator productions.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{9}'
            | '\u{a}'
            | '\u{b}'
            | '\u{c}'
            | '\u{d}'
            | '\u{20}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// Whether a value is a multiple of `divisor`, exactly for decimals.
///
/// `0.0075 / 0.0001` is `74.99999999999999` in binary floating point, so an integral quotient is
/// only the fast path. Otherwise both numbers are decomposed into a mantissa and a decimal exponent
/// and scaled to integers, and the remainder decides. This is the original's `isMultiple`, including
/// its deliberate difference from TypeBox: a check answers for every value and never throws, so a
/// bigint paired with a fractional or zero divisor is simply not a multiple.
pub fn is_multiple(value: &NumberValue, divisor: &NumberValue) -> bool {
    match (value, divisor) {
        (NumberValue::BigInt(value), divisor) => {
            let divisor = match divisor {
                NumberValue::BigInt(divisor) => divisor.clone(),
                NumberValue::Number(number) => match BigInt::from_f64(*number) {
                    Some(divisor) if crate::value::is_integer(*number) => divisor,
                    _ => return false,
                },
            };
            value.is_multiple_of(&divisor)
        }
        (NumberValue::Number(value), NumberValue::BigInt(divisor)) => {
            if !crate::value::is_integer(*value) {
                return false;
            }
            match BigInt::from_f64(*value) {
                Some(value) => value.is_multiple_of(divisor),
                None => false,
            }
        }
        (NumberValue::Number(value), NumberValue::Number(divisor)) => {
            let quotient = value / divisor;
            if quotient.fract() == 0.0 && quotient.is_finite() {
                return true;
            }
            if !quotient.is_finite() {
                return value % divisor == 0.0;
            }
            let (value_coefficient, value_exponent) = decimal_parts(*value);
            let (divisor_coefficient, divisor_exponent) = decimal_parts(*divisor);
            if value_exponent >= divisor_exponent {
                let scale = BigInt::pow10((value_exponent - divisor_exponent) as usize);
                value_coefficient
                    .mul(&scale)
                    .is_multiple_of(&divisor_coefficient)
            } else {
                let scale = BigInt::pow10((divisor_exponent - value_exponent) as usize);
                value_coefficient.is_multiple_of(&divisor_coefficient.mul(&scale))
            }
        }
    }
}

/// A number keyword's value: a double, or a bigint (`Type.BigInt` writes its bounds as bigints).
#[derive(Clone, Debug)]
pub enum NumberValue {
    /// A double.
    Number(f64),
    /// An arbitrary-precision integer.
    BigInt(BigInt),
}

impl NumberValue {
    /// Compares with another bound, exactly: a bigint and a double compare by value, not by rounding
    /// the bigint to a double first.
    pub fn compare(&self, other: &NumberValue) -> Option<Ordering> {
        match (self, other) {
            (NumberValue::Number(a), NumberValue::Number(b)) => a.partial_cmp(b),
            (NumberValue::BigInt(a), NumberValue::BigInt(b)) => Some(a.cmp(b)),
            (NumberValue::BigInt(a), NumberValue::Number(b)) => {
                crate::bigint::compare_bigint_f64(a, *b)
            }
            (NumberValue::Number(a), NumberValue::BigInt(b)) => {
                crate::bigint::compare_bigint_f64(b, *a).map(Ordering::reverse)
            }
        }
    }

    /// Whether the bound is a bigint.
    pub fn is_bigint(&self) -> bool {
        matches!(self, NumberValue::BigInt(_))
    }

    /// The value as text, as the original's messages print it (`String(value)`).
    pub fn to_text(&self) -> String {
        match self {
            NumberValue::Number(number) => number_to_string(*number),
            NumberValue::BigInt(bigint) => bigint.to_string(),
        }
    }

    /// The double nearest the value; a bigint that does not fit becomes an infinity.
    pub fn to_f64(&self) -> f64 {
        match self {
            NumberValue::Number(number) => *number,
            NumberValue::BigInt(bigint) => bigint.to_f64(),
        }
    }
}

/// `Math.abs(x).toString().split("e")`: the digits of |x| without its point, and the power of ten
/// that scales them back. `0.0075` gives `(75, -4)`; `-120` gives `(120, 0)`.
fn decimal_parts(value: f64) -> (BigInt, i32) {
    let text = number_to_string(value.abs());
    let (mantissa, exponent) = match text.split_once('e') {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().unwrap_or(0)),
        None => (text.as_str(), 0),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, fraction.to_string()),
        None => (mantissa, String::new()),
    };
    let digits = format!("{whole}{fraction}");
    let coefficient = BigInt::parse(&digits).unwrap_or_else(BigInt::zero);
    (coefficient, exponent - fraction.len() as i32)
}

/// `codePoints(s)`: the number of Unicode code points, which is what JSON Schema string lengths count.
pub fn code_points(text: &str) -> usize {
    text.chars().count()
}

/// `String(s)` for a value, as coercion and messages produce it.
///
/// Arrays join their items with `,` and objects print `[object Object]`, which is what `String()` does
/// and what a message that interpolated a value would show.
pub fn value_to_string(value: &crate::value::Value) -> String {
    use crate::value::Value;
    match value {
        Value::Null => "null".to_string(),
        Value::Undefined => "undefined".to_string(),
        Value::Bool(true) => "true".to_string(),
        Value::Bool(false) => "false".to_string(),
        Value::Number(number) => number_to_string(*number),
        Value::BigInt(bigint) => bigint.to_string(),
        Value::String(text) => text.to_string(),
        Value::Bytes(bytes) => bytes
            .iter()
            .map(|byte| byte.to_string())
            .collect::<Vec<_>>()
            .join(","),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                Value::Undefined => String::new(),
                other => value_to_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prints_numbers_like_javascript() {
        assert_eq!(number_to_string(1.0), "1");
        assert_eq!(number_to_string(-0.0), "0");
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1e20), "100000000000000000000");
        assert_eq!(number_to_string(1e-6), "0.000001");
        assert_eq!(number_to_string(1e-7), "1e-7");
        assert_eq!(number_to_string(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(number_to_string(f64::NAN), "NaN");
        assert_eq!(number_to_string(f64::INFINITY), "Infinity");
    }

    #[test]
    fn parses_only_json_number_grammar() {
        assert_eq!(parse_number("1"), Some(1.0));
        assert_eq!(parse_number("-1.5e3"), Some(-1500.0));
        assert_eq!(parse_number("1e999"), Some(f64::INFINITY));
        assert_eq!(parse_number("inf"), None);
        assert_eq!(parse_number("1_0"), None);
        assert_eq!(parse_number(".5"), None);
        assert_eq!(parse_number("1."), None);
        assert_eq!(parse_number("1e"), None);
    }

    #[test]
    fn converts_like_number_constructor() {
        assert_eq!(to_number(""), 0.0);
        assert_eq!(to_number("  \t "), 0.0);
        assert_eq!(to_number(" 12 "), 12.0);
        assert_eq!(to_number("0x10"), 16.0);
        assert_eq!(to_number("-Infinity"), f64::NEG_INFINITY);
        assert!(to_number("many").is_nan());
    }

    #[test]
    fn decimal_multiples_are_exact() {
        let value = NumberValue::Number(0.0075);
        let divisor = NumberValue::Number(0.0001);
        assert!(is_multiple(&value, &divisor));
        let not = NumberValue::Number(0.00751);
        assert!(!is_multiple(&not, &divisor));
        assert!(is_multiple(
            &NumberValue::Number(4.0),
            &NumberValue::Number(2.0)
        ));
        assert!(!is_multiple(
            &NumberValue::Number(3.0),
            &NumberValue::Number(2.0)
        ));
        assert!(is_multiple(
            &NumberValue::BigInt(BigInt::parse("10").unwrap()),
            &NumberValue::BigInt(BigInt::parse("5").unwrap())
        ));
        assert!(!is_multiple(
            &NumberValue::Number(3.0),
            &NumberValue::BigInt(BigInt::parse("0").unwrap())
        ));
        assert!(!is_multiple(
            &NumberValue::BigInt(BigInt::parse("4").unwrap()),
            &NumberValue::Number(0.5)
        ));
    }
}
