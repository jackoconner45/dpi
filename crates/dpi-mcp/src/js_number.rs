// `Number.prototype.toFixed`, which formats the byte sizes in model-facing text.
//
// Rust's `{:.1}` rounds an exact tie to even: `format!("{:.1}", 0.25)` is `"0.2"`, while
// `(0.25).toFixed(1)` is `"0.3"` because ECMAScript rounds ties up. `256 bytes` is `0.25 KB`, a
// real size, so the difference is observable. Rather than trusting a float formatter, this scales
// by 10^digits in exact integer arithmetic: a double is `mantissa * 2^exponent`, so the scaled
// value is an exact rational and the rounding decision is a comparison of integers.

/// `value.toFixed(digits)`.
pub fn to_fixed(value: f64, digits: usize) -> String {
    if !value.is_finite() {
        return super::js_json::js_number_to_string(value);
    }
    // `toFixed` returns `ToString(value)` for magnitudes at or above 1e21.
    if value.abs() >= 1e21 {
        return super::js_json::js_number_to_string(value);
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

/// `floor(value * 10^digits + 0.5)` computed exactly, wrapping rather than saturating.
///
/// The product overflows `u128` only for magnitudes that would already have returned through the
/// 1e21 branch or that carry far more integer digits than a size ever does; the fallback rounds the
/// same way with `f64` arithmetic, where no tie is reachable at those magnitudes.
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
    fn ties_round_away_from_zero_like_javascript() {
        assert_eq!(to_fixed(0.25, 1), "0.3");
        assert_eq!(to_fixed(0.75, 1), "0.8");
        assert_eq!(to_fixed(-0.25, 1), "-0.3");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(3.5, 0), "4");
    }

    #[test]
    fn plain_values_keep_one_fraction_digit() {
        assert_eq!(to_fixed(1.099609375, 1), "1.1");
        assert_eq!(to_fixed(2.0, 1), "2.0");
        assert_eq!(to_fixed(0.0, 1), "0.0");
        assert_eq!(to_fixed(0.9765625, 1), "1.0");
        assert_eq!(to_fixed(1023.0 / 1024.0, 1), "1.0");
        assert_eq!(to_fixed(1e-7, 3), "0.000");
    }

    #[test]
    fn non_finite_values_print_as_their_string_form() {
        assert_eq!(to_fixed(f64::NAN, 1), "NaN");
        assert_eq!(to_fixed(f64::INFINITY, 1), "Infinity");
    }
}
