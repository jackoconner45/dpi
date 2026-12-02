// JSON number text with JavaScript's `Number::toString` semantics.
//
// `types.ts` types every numeric field as `number`, and the wire format is JSON produced by
// `JSON.stringify`. Rust's JSON writers disagree with it in two visible ways: an `f64` of `3.0`
// serialises as `3.0` where JavaScript writes `3`, and `1e-6` serialises as `1e-6` where
// JavaScript writes `0.000001`. Both are the same value but different bytes, and a consumer
// comparing recorded transcripts, cache keys or fixtures sees a difference. `JsNumber` therefore
// carries the value and writes the text JavaScript would have written.

use std::fmt;

use serde::de::{self, Visitor};
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

/// A JSON number that serialises to the text `JSON.stringify` would produce.
///
/// Equality is numeric (`-0` equals `0`, as in JavaScript); it is not bitwise.
#[derive(Clone, Copy, Debug, Default)]
pub struct JsNumber(f64);

impl JsNumber {
    /// Wraps a float.
    #[must_use]
    pub const fn new(value: f64) -> Self {
        Self(value)
    }

    /// The value, for arithmetic the caller does on its own terms.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }

    /// The JSON text of this number.
    ///
    /// Non-finite values become `null`: JSON has no NaN or infinity, and that is what
    /// `JSON.stringify` writes for them.
    #[must_use]
    pub fn to_json_text(self) -> String {
        let value = self.0;
        if !value.is_finite() {
            return "null".to_string();
        }
        if value == 0.0 {
            // `JSON.stringify(-0)` is `"0"`: JavaScript never emits a signed zero in JSON.
            return "0".to_string();
        }

        let magnitude = value.abs();
        // JavaScript switches to exponent notation below 1e-6 and from 1e21 upwards; everything
        // between prints as plain decimal.
        if (1e-6..1e21).contains(&magnitude) {
            // `Display` writes the shortest round-tripping digits in this range and never uses an
            // exponent, which is exactly the plain form JavaScript uses.
            return format!("{value}");
        }

        // Reuse `Display`'s shortest digits through the exponential form, then rewrite it in
        // JavaScript's syntax: no zero padding in the exponent, and an explicit `+` above 1e20.
        let exponential = format!("{value:e}");
        let (mantissa, exponent) = exponential
            .split_once('e')
            .expect("exponential format always contains an exponent");
        format!(
            "{mantissa}e{}{exponent}",
            if exponent.starts_with('-') { "" } else { "+" }
        )
    }
}

impl From<f64> for JsNumber {
    fn from(value: f64) -> Self {
        Self(value)
    }
}

impl From<f32> for JsNumber {
    fn from(value: f32) -> Self {
        Self(f64::from(value))
    }
}

impl From<i64> for JsNumber {
    fn from(value: i64) -> Self {
        Self(value as f64)
    }
}

impl From<i32> for JsNumber {
    fn from(value: i32) -> Self {
        Self(f64::from(value))
    }
}

impl From<u64> for JsNumber {
    fn from(value: u64) -> Self {
        Self(value as f64)
    }
}

impl From<u32> for JsNumber {
    fn from(value: u32) -> Self {
        Self(f64::from(value))
    }
}

impl From<usize> for JsNumber {
    fn from(value: usize) -> Self {
        Self(value as f64)
    }
}

impl From<bool> for JsNumber {
    fn from(value: bool) -> Self {
        Self(if value { 1.0 } else { 0.0 })
    }
}

impl PartialEq for JsNumber {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl PartialOrd for JsNumber {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        self.0.partial_cmp(&other.0)
    }
}

impl fmt::Display for JsNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_json_text())
    }
}

impl Serialize for JsNumber {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // A number cannot be rewritten through `Serializer::serialize_f64`, which owns its own
        // formatting, so the JavaScript text goes out as a pre-formatted JSON fragment. This ties
        // the implementation to a JSON serializer; the wire format is JSON, so nothing is lost.
        let raw = RawValue::from_string(self.to_json_text()).map_err(S::Error::custom)?;
        raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for JsNumber {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NumberVisitor;

        impl Visitor<'_> for NumberVisitor {
            type Value = JsNumber;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a number")
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> Result<JsNumber, E> {
                Ok(JsNumber(value))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<JsNumber, E> {
                Ok(JsNumber(value as f64))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<JsNumber, E> {
                Ok(JsNumber(value as f64))
            }
        }

        deserializer.deserialize_any(NumberVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integral_values_lose_the_trailing_zero() {
        assert_eq!(JsNumber::new(3.0).to_json_text(), "3");
        assert_eq!(
            JsNumber::new(1700000000000.0).to_json_text(),
            "1700000000000"
        );
        assert_eq!(JsNumber::new(1e20).to_json_text(), "100000000000000000000");
    }

    #[test]
    fn exponents_follow_javascript_thresholds() {
        assert_eq!(JsNumber::new(1e-6).to_json_text(), "0.000001");
        assert_eq!(JsNumber::new(1e-7).to_json_text(), "1e-7");
        assert_eq!(JsNumber::new(2.5e-8).to_json_text(), "2.5e-8");
        assert_eq!(JsNumber::new(1e21).to_json_text(), "1e+21");
        assert_eq!(JsNumber::new(1e23).to_json_text(), "1e+23");
        assert_eq!(JsNumber::new(1.5e300).to_json_text(), "1.5e+300");
    }

    #[test]
    fn negative_zero_and_non_finite_values_match_stringify() {
        assert_eq!(JsNumber::new(-0.0).to_json_text(), "0");
        assert_eq!(JsNumber::new(f64::NAN).to_json_text(), "null");
        assert_eq!(JsNumber::new(f64::INFINITY).to_json_text(), "null");
    }

    #[test]
    fn fractions_keep_the_shortest_round_trip_digits() {
        assert_eq!(JsNumber::new(0.1).to_json_text(), "0.1");
        assert_eq!(
            JsNumber::new(0.1 + 0.2).to_json_text(),
            "0.30000000000000004"
        );
        assert_eq!(JsNumber::new(123.45).to_json_text(), "123.45");
    }

    #[test]
    fn serializes_and_deserializes_through_json() {
        assert_eq!(serde_json::to_string(&JsNumber::new(3.0)).unwrap(), "3");
        let parsed: JsNumber = serde_json::from_str("1e-6").unwrap();
        assert_eq!(parsed.to_json_text(), "0.000001");
        let parsed: JsNumber = serde_json::from_str("7").unwrap();
        assert_eq!(parsed, JsNumber::new(7.0));
        assert!(serde_json::from_str::<JsNumber>("\"3\"").is_err());
    }
}
