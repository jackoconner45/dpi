// JavaScript number formatting for report output: `toFixed`, `toPrecision`, `padStart`.
//
// `packages/evals` renders numbers the way V8 does; Rust's float formatting rounds ties to even
// where ECMAScript rounds them up, so the formatters here work in exact integer arithmetic on the
// f64 bit pattern (same approach as `dpi-mcp`'s `js_number`, which cannot be a dependency here).

use dpi_ai_core::JsNumber;

/// `value.toFixed(digits)`, ECMAScript ties-up rounding; `NaN`/`Infinity` fall back to `String(value)`.
#[must_use]
pub fn to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return JsNumber::new(value).to_json_text();
    }
    // `toFixed` returns `ToString(value)` for magnitudes at or above 1e21.
    if value.abs() >= 1e21 {
        return JsNumber::new(value).to_json_text();
    }
    let negative = value.is_sign_negative() && value != 0.0;
    let scaled = round_scaled(value.abs(), digits);
    let mut text = scaled.to_string();
    if digits > 0 {
        while text.len() <= digits {
            text.insert(0, '0');
        }
        let split = text.len() - digits;
        text.insert(split, '.');
    }
    if negative {
        text.insert(0, '-');
    }
    text
}

/// `Number(value.toPrecision(significant))`.
#[must_use]
pub fn to_precision(value: f64, significant: usize) -> f64 {
    if !value.is_finite() || value == 0.0 || significant == 0 {
        return value;
    }
    // Rust's `{:.Ne}` rounds to N digits after the point in exponential form, i.e. to
    // `significant` total digits, then `parse` reads the rounded value back as an f64.
    let text = format!("{value:.*e}", significant - 1);
    text.parse::<f64>().unwrap_or(value)
}

/// `string.padStart(length, " ")`.
#[must_use]
pub fn pad_start(text: &str, length: usize) -> String {
    let padding = length.saturating_sub(text.chars().count());
    format!("{}{text}", " ".repeat(padding))
}

/// `floor(value * 10^digits + 0.5)` computed exactly, wrapping rather than saturating.
///
/// A double is `mantissa * 2^exponent`, so the scaled value is an exact rational and the rounding
/// decision is a comparison of integers.
fn round_scaled(value: f64, digits: usize) -> u128 {
    let bits = value.to_bits();
    let exponent_field = ((bits >> 52) & 0x7ff) as i32;
    let fraction = (bits & ((1u64 << 52) - 1)) as u128;
    let (mantissa, exponent) = if exponent_field == 0 {
        (fraction, -1074)
    } else {
        (fraction | (1u128 << 52), exponent_field - 1075)
    };
    if mantissa == 0 {
        return 0;
    }
    let scale = match 10u128.checked_pow(digits as u32) {
        Some(scale) => scale,
        None => return (value * 10f64.powi(digits as i32) + 0.5).floor() as u128,
    };
    let Some(numerator) = mantissa.checked_mul(scale) else {
        return (value * 10f64.powi(digits as i32) + 0.5).floor() as u128;
    };
    if exponent >= 0 {
        return match numerator.checked_shl(exponent as u32) {
            Some(integer) => integer,
            None => (value * 10f64.powi(digits as i32) + 0.5).floor() as u128,
        };
    }
    let shift = (-exponent) as u32;
    let width = 128 - numerator.leading_zeros();
    if shift > width {
        // Below one half of a unit.
        return 0;
    }
    if shift == width {
        // Exactly one half.
        return 1;
    }
    let quotient = numerator >> shift;
    let remainder = numerator & ((1u128 << shift) - 1);
    let half = 1u128 << (shift - 1);
    if remainder >= half {
        quotient + 1
    } else {
        quotient
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_rounds_ties_up_like_javascript() {
        assert_eq!(to_fixed(0.25, 1), "0.3");
        assert_eq!(to_fixed(-0.25, 1), "-0.3");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(0.5, 0), "1");
        assert_eq!(to_fixed(1234.0, 1), "1234.0");
        assert_eq!(to_fixed(0.01, 4), "0.0100");
    }

    #[test]
    fn to_precision_rounds_to_significant_digits() {
        // `Number((0.15000000000000002).toPrecision(15))`.
        assert_eq!(to_precision(0.15000000000000002, 15), 0.15);
        // Floating point noise at the 17th digit is removed, `0.1 + 0.2` style.
        assert_eq!(to_precision(0.30000000000000004, 15), 0.3);
        assert_eq!(to_precision(300.0, 15), 300.0);
        assert_eq!(to_precision(0.05, 15), 0.05);
    }

    #[test]
    fn pad_start_pads_with_spaces_to_char_length() {
        assert_eq!(pad_start("Tokens", 10), "    Tokens");
        assert_eq!(pad_start("Tokens", 3), "Tokens");
    }
}
