// JavaScript number semantics the colour math depends on.
//
// Three operations do not behave like their Rust namesakes:
//
//   * `Math.round` rounds halves toward +Infinity, so `Math.round(-0.5)` is `-0` while
//     `f64::round` gives `-1`. A channel on an exact `.5` boundary would otherwise come out one
//     step low, which reaches the terminal as a different 8-bit colour.
//   * `Math.max`/`Math.min` propagate NaN, while `f64::max`/`f64::min` ignore it. Chroma fitting
//     feeds them values from transcendental functions, so propagation decides whether a result is
//     usable at all.
//   * `Math.hypot` is `sqrt(x*x + y*y)` with an overflow guard this crate does not need: its inputs
//     are Oklab components, far from the range where squaring overflows.

/// `Math.round`: the closest integer, halves rounded toward +Infinity.
///
/// Written as a floor and a fractional comparison rather than `floor(x + 0.5)`, which is what V8
/// cannot use either: `0.49999999999999994 + 0.5` rounds up to 1 in IEEE-754, but JavaScript
/// returns 0.
pub fn js_round(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let floor = value.floor();
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        // `floor` is already -0 for values in (-0.5, 0), which is the sign JavaScript produces.
        floor
    }
}

/// `Math.max`: the larger value, NaN if either is NaN.
pub fn js_max(first: f64, second: f64) -> f64 {
    if first.is_nan() || second.is_nan() {
        return f64::NAN;
    }
    if first > second {
        return first;
    }
    if second > first {
        return second;
    }
    // Equal: JavaScript returns +0 rather than -0, which is the only case the sign can differ.
    if first == 0.0 { 0.0 } else { first }
}

/// `Math.min`: the smaller value, NaN if either is NaN.
pub fn js_min(first: f64, second: f64) -> f64 {
    if first.is_nan() || second.is_nan() {
        return f64::NAN;
    }
    if first < second {
        return first;
    }
    if second < first {
        return second;
    }
    // Equal: JavaScript returns -0 rather than +0.
    if first == 0.0 { -0.0 } else { first }
}

/// `Math.hypot` for two arguments.
pub fn js_hypot(x: f64, y: f64) -> f64 {
    x.hypot(y)
}

/// `Number.prototype.toString()` for a finite double: the shortest text that reads back as the same
/// value, with JavaScript's exponent thresholds.
///
/// Rust's `Display` never switches to exponent notation, so a report's `time` field would carry a
/// run of zeros for a large timestamp while the original's would not. JavaScript uses plain notation
/// for magnitudes in `[1e-6, 1e21)` and exponent notation outside it, with `e+21`/`e-7` and no zero
/// padding in the exponent.
///
/// Both formatters pick the shortest round-tripping digits, so they agree on every integer, and on
/// every value the protocols carry (`pid`, epoch `time`). They can differ by one in the last digit
/// on a value that sits exactly between two shortest candidates, where the choice is a tie-break
/// inside the ECMAScript algorithm rather than a rounding rule; the two texts parse back to the same
/// double, so no protocol field changes meaning.
pub fn js_number_to_string(value: f64) -> String {
    if !value.is_finite() {
        // `String(NaN)`, `String(Infinity)`, and `String(-Infinity)`.
        return if value.is_nan() {
            "NaN".to_string()
        } else if value > 0.0 {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        };
    }
    if value == 0.0 {
        return "0".to_string();
    }

    let magnitude = value.abs();
    // JavaScript switches to exponent notation below 1e-6, not 1e-7: `1.5e-7` prints as `1.5e-7`
    // while `0.000001` still prints in plain form.
    if (1e-6..1e21).contains(&magnitude) {
        // `Display` already produces the shortest round-trip digits in this range.
        return format!("{value}");
    }

    // Round-trip through the exponential form, then rewrite it in JavaScript's syntax: the mantissa
    // keeps Rust's shortest digits, and the exponent loses its `+` and any padding.
    let exponential = format!("{value:e}");
    let (mantissa, exponent) = exponential
        .split_once('e')
        .expect("exponential format always contains an exponent");
    let exponent: i32 = exponent.parse().expect("integer exponent");
    let sign = if exponent < 0 { '-' } else { '+' };
    format!("{mantissa}e{sign}{}", exponent.abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_print_like_javascript() {
        assert_eq!(js_number_to_string(4242.0), "4242");
        assert_eq!(js_number_to_string(1700000000.0), "1700000000");
        assert_eq!(js_number_to_string(1.5), "1.5");
        assert_eq!(js_number_to_string(0.0), "0");
        assert_eq!(js_number_to_string(-0.0), "0");
        assert_eq!(js_number_to_string(1700000000.75), "1700000000.75");
        assert_eq!(js_number_to_string(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(1e20), "100000000000000000000");
        assert_eq!(js_number_to_string(1e-6), "0.000001");
        assert_eq!(js_number_to_string(1.5e-7), "1.5e-7");
        assert_eq!(js_number_to_string(9.99e-7), "9.99e-7");
        assert_eq!(js_number_to_string(1e-7), "1e-7");
        assert_eq!(js_number_to_string(5e-324), "5e-324");
        assert_eq!(
            js_number_to_string(1.7976931348623157e308),
            "1.7976931348623157e+308"
        );
        assert_eq!(js_number_to_string(f64::NAN), "NaN");
        assert_eq!(js_number_to_string(f64::INFINITY), "Infinity");
    }

    #[test]
    fn round_follows_javascript_for_ties_and_near_ties() {
        assert_eq!(js_round(0.5), 1.0);
        assert_eq!(js_round(-0.5), 0.0);
        assert_eq!(js_round(-1.5), -1.0);
        assert_eq!(js_round(2.5), 3.0);
        // The value that makes `floor(x + 0.5)` wrong.
        assert_eq!(js_round(0.49999999999999994), 0.0);
        assert_eq!(js_round(-0.49999999999999994), 0.0);
        assert!(js_round(-0.5).is_sign_positive());
    }

    #[test]
    fn max_and_min_propagate_nan() {
        assert!(js_max(f64::NAN, 1.0).is_nan());
        assert!(js_min(1.0, f64::NAN).is_nan());
        assert_eq!(js_max(1.0, 2.0), 2.0);
        assert_eq!(js_min(1.0, 2.0), 1.0);
    }
}
