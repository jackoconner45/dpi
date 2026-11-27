// ECMAScript `Number::toString(10)`, which is what `JSON.stringify` and string coercion print.
//
// The port needs this because tool results and script return values cross the boundary as JSON
// text, and the text is what a model reads. Rust's own float formatting differs in exactly the
// cases that show up: `format!("{}", 1.0)` is `"1.0"` where JavaScript prints `"1"`, and Rust never
// uses exponent form where JavaScript switches to `1e+21` at 1e21 and to `1e-7` below 1e-6.
//
// Rust's `{:e}` already produces the shortest digit string that round-trips (the same digits
// ECMAScript prints), so only the placement rules remain: the spec's four cases over the digit
// count `k` and the decimal point position `n`.

/// `String(value)` for a number, as `JSON.stringify` and string concatenation produce it.
pub fn number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value == 0.0 {
        // Both zeros print as "0": `String(-0)` is "0" and `JSON.stringify(-0)` is "0".
        return "0".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    let negative = value < 0.0;
    let formatted = format!("{:e}", value.abs());
    let (mantissa, exponent) = formatted
        .split_once('e')
        .expect("LowerExp always writes an exponent");
    let exponent: i32 = exponent
        .parse()
        .expect("LowerExp writes a decimal exponent");
    let digits: String = mantissa
        .chars()
        .filter(|character| *character != '.')
        .collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let count = digits.len() as i32;
    // `n` is where the decimal point sits relative to the start of `digits`.
    let point = exponent + 1;
    let body = if count <= point && point <= 21 {
        format!("{digits}{}", "0".repeat((point - count) as usize))
    } else if 0 < point && point <= 21 {
        let split = point as usize;
        format!("{}.{}", &digits[..split], &digits[split..])
    } else if -6 < point && point <= 0 {
        format!("0.{}{digits}", "0".repeat((-point) as usize))
    } else {
        let shifted = point - 1;
        let sign = if shifted >= 0 { '+' } else { '-' };
        let magnitude = shifted.abs();
        if count == 1 {
            format!("{digits}e{sign}{magnitude}")
        } else {
            format!("{}.{}e{sign}{magnitude}", &digits[..1], &digits[1..])
        }
    };
    if negative { format!("-{body}") } else { body }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers_print_without_a_fraction() {
        assert_eq!(number_to_string(1.0), "1");
        assert_eq!(number_to_string(-1.0), "-1");
        assert_eq!(number_to_string(100.0), "100");
        assert_eq!(number_to_string(1e20), "100000000000000000000");
    }

    #[test]
    fn fractions_keep_the_shortest_digits() {
        assert_eq!(number_to_string(0.1), "0.1");
        assert_eq!(number_to_string(1.5), "1.5");
        assert_eq!(number_to_string(0.000001), "0.000001");
        assert_eq!(number_to_string(-0.25), "-0.25");
    }

    #[test]
    fn the_magnitude_rules_switch_to_exponent_form() {
        assert_eq!(number_to_string(1e21), "1e+21");
        assert_eq!(number_to_string(1.25e21), "1.25e+21");
        assert_eq!(number_to_string(1e-7), "1e-7");
        assert_eq!(number_to_string(1.5e-9), "1.5e-9");
        assert_eq!(
            number_to_string(123456789012345678901.0),
            "123456789012345680000"
        );
    }

    #[test]
    fn the_specials_match_javascript() {
        assert_eq!(number_to_string(f64::NAN), "NaN");
        assert_eq!(number_to_string(f64::INFINITY), "Infinity");
        assert_eq!(number_to_string(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(number_to_string(0.0), "0");
        assert_eq!(number_to_string(-0.0), "0");
    }
}
