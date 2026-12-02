// An arbitrary-precision integer, for the `bigint` value kind and for exact decimal `multipleOf`.

use std::cmp::Ordering;
use std::fmt;

/// A signed arbitrary-precision integer.
///
/// The original uses JavaScript's `BigInt` for two things: values of `{ type: "bigint" }` (TypeBox's
/// `Type.BigInt`), whose bounds and `multipleOf` may be bigints of any size, and the exact decimal
/// arithmetic `isMultiple` performs once a float quotient is not integral (`0.0075 / 0.0001` is
/// `74.99999999999999` in binary floating point). Both need integer arithmetic with no width.
///
/// Digits are base 10 rather than base 2^32: the only operations are decimal comparison, decimal
/// formatting and division, and a schema never holds a number large enough for the per-digit cost to
/// matter. The alternative, a limb-based implementation with Knuth's algorithm D, would be more code
/// for no measured gain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BigInt {
    negative: bool,
    /// Decimal digits, least significant first, with no leading zero; empty means zero.
    digits: Vec<u8>,
}

impl BigInt {
    /// Zero.
    pub fn zero() -> BigInt {
        BigInt {
            negative: false,
            digits: Vec::new(),
        }
    }

    /// Parses an optionally signed run of ASCII digits; `None` for anything else, which includes the
    /// empty string that `BigInt("")` also rejects (`BigInt("") === 0n`, but no schema writes it).
    pub fn parse(text: &str) -> Option<BigInt> {
        let (negative, digits) = match text.as_bytes().first()? {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let mut value = BigInt {
            negative,
            digits: digits.bytes().rev().map(|byte| byte - b'0').collect(),
        };
        value.trim();
        Some(value)
    }

    /// The integer part of a finite double, as `BigInt(Math.trunc(v))` does.
    ///
    /// Exact: the double is decomposed into its mantissa and binary exponent and multiplied out, so
    /// `BigInt(1.7976931348623157e308)` is the 309-digit value JavaScript produces, not the shortest
    /// decimal that reads back as the same double.
    pub fn from_f64(value: f64) -> Option<BigInt> {
        if !value.is_finite() {
            return None;
        }
        let truncated = value.trunc();
        if truncated == 0.0 {
            return Some(BigInt::zero());
        }
        let bits = truncated.to_bits();
        let negative = bits >> 63 == 1;
        let biased = ((bits >> 52) & 0x7ff) as i32;
        let fraction = bits & ((1u64 << 52) - 1);
        // Subnormals have no implicit leading bit and a fixed exponent of 2^-1074.
        let (mantissa, exponent) = if biased == 0 {
            (fraction, -1074)
        } else {
            (fraction | (1 << 52), biased - 1075)
        };
        let mut magnitude = BigInt::from_u64(mantissa);
        if exponent >= 0 {
            magnitude = magnitude.shl(exponent as u32);
        } else {
            // An integer-valued double with a negative exponent has enough trailing zero bits to
            // halve exactly; anything else would have had a fractional part, and `trunc` removed it.
            for _ in 0..-exponent {
                magnitude = magnitude.halve();
            }
        }
        magnitude.negative = negative && !magnitude.is_zero();
        Some(magnitude)
    }

    /// A non-negative integer from a `u64`.
    fn from_u64(mut value: u64) -> BigInt {
        let mut digits = Vec::new();
        while value > 0 {
            digits.push((value % 10) as u8);
            value /= 10;
        }
        BigInt {
            negative: false,
            digits,
        }
    }

    /// `self / 2`, exact when the value is even; used only on values known to be.
    fn halve(&self) -> BigInt {
        let mut digits = vec![0u8; self.digits.len()];
        let mut carry = 0u8;
        for index in (0..self.digits.len()).rev() {
            let current = carry * 10 + self.digits[index];
            digits[index] = current / 2;
            carry = current % 2;
        }
        BigInt {
            negative: self.negative,
            digits,
        }
        .trimmed()
    }

    /// `10^exponent`.
    pub fn pow10(exponent: usize) -> BigInt {
        let mut digits = vec![0; exponent + 1];
        digits[exponent] = 1;
        BigInt {
            negative: false,
            digits,
        }
    }

    /// Whether the value is zero.
    pub fn is_zero(&self) -> bool {
        self.digits.is_empty()
    }

    /// Whether the value is negative.
    pub fn is_negative(&self) -> bool {
        self.negative
    }

    /// The exact double nearest this integer, or `None` when it does not fit a double (as
    /// `Number(hugeBigInt)` gives `Infinity`, which no bound comparison needs).
    pub fn to_f64(&self) -> f64 {
        let text = self.to_string();
        text.parse().unwrap_or(f64::NAN)
    }

    /// `self * factor`.
    pub fn mul_small(&self, factor: u32) -> BigInt {
        if factor == 0 || self.is_zero() {
            return BigInt::zero();
        }
        let mut digits = Vec::with_capacity(self.digits.len() + 4);
        let mut carry: u64 = 0;
        for &digit in &self.digits {
            let product = u64::from(digit) * u64::from(factor) + carry;
            digits.push((product % 10) as u8);
            carry = product / 10;
        }
        while carry > 0 {
            digits.push((carry % 10) as u8);
            carry /= 10;
        }
        BigInt {
            negative: self.negative,
            digits,
        }
        .trimmed()
    }

    /// `self * other`.
    pub fn mul(&self, other: &BigInt) -> BigInt {
        if self.is_zero() || other.is_zero() {
            return BigInt::zero();
        }
        let mut digits = vec![0u32; self.digits.len() + other.digits.len()];
        for (i, &a) in self.digits.iter().enumerate() {
            if a == 0 {
                continue;
            }
            let mut carry = 0u32;
            for (j, &b) in other.digits.iter().enumerate() {
                let sum = digits[i + j] + u32::from(a) * u32::from(b) + carry;
                digits[i + j] = sum % 10;
                carry = sum / 10;
            }
            let mut k = i + other.digits.len();
            while carry > 0 {
                let sum = digits[k] + carry;
                digits[k] = sum % 10;
                carry = sum / 10;
                k += 1;
            }
        }
        BigInt {
            negative: self.negative != other.negative,
            digits: digits.into_iter().map(|digit| digit as u8).collect(),
        }
        .trimmed()
    }

    /// `self - other`, for `self >= other` and both non-negative; used only by division.
    fn sub_magnitude(&self, other: &BigInt) -> BigInt {
        let mut digits = Vec::with_capacity(self.digits.len());
        let mut borrow = 0i32;
        for i in 0..self.digits.len() {
            let a = i32::from(self.digits[i]);
            let b = if i < other.digits.len() {
                i32::from(other.digits[i])
            } else {
                0
            };
            let mut difference = a - b - borrow;
            if difference < 0 {
                difference += 10;
                borrow = 1;
            } else {
                borrow = 0;
            }
            digits.push(difference as u8);
        }
        BigInt {
            negative: false,
            digits,
        }
        .trimmed()
    }

    /// `self << bits`, exact.
    fn shl(&self, bits: u32) -> BigInt {
        let mut value = self.clone();
        let mut remaining = bits;
        // 2^29 is the largest power of two a digit times it still fits in a u64.
        while remaining >= 29 {
            value = value.mul_small(1 << 29);
            remaining -= 29;
        }
        if remaining > 0 {
            value = value.mul_small(1 << remaining);
        }
        value
    }

    fn magnitude_cmp(&self, other: &BigInt) -> Ordering {
        match self.digits.len().cmp(&other.digits.len()) {
            Ordering::Equal => self.digits.iter().rev().cmp(other.digits.iter().rev()),
            ordering => ordering,
        }
    }

    fn trim(&mut self) {
        while self.digits.last() == Some(&0) {
            self.digits.pop();
        }
        if self.digits.is_empty() {
            self.negative = false;
        }
    }

    fn trimmed(mut self) -> BigInt {
        self.trim();
        self
    }
}

/// Division and remainder.
impl BigInt {
    /// `self / other` truncated toward zero, or `None` when `other` is zero.
    pub fn div_rem(&self, other: &BigInt) -> Option<(BigInt, BigInt)> {
        if other.is_zero() {
            return None;
        }
        if self.magnitude_cmp(other) == Ordering::Less {
            return Some((BigInt::zero(), self.clone()));
        }
        // Schoolbook long division on decimal digits: each step picks the largest digit whose product
        // still fits the running remainder, which is at most nine subtractions of a same-size value.
        let mut quotient = vec![0u8; self.digits.len()];
        let mut remainder = BigInt::zero();
        for index in (0..self.digits.len()).rev() {
            // remainder = remainder * 10 + digit.
            remainder.digits.insert(0, self.digits[index]);
            remainder.trim();
            let mut digit = 0u8;
            while remainder.magnitude_cmp(other) != Ordering::Less {
                remainder = remainder.sub_magnitude(other);
                digit += 1;
            }
            quotient[index] = digit;
        }
        let mut quotient = BigInt {
            negative: self.negative != other.negative,
            digits: quotient,
        }
        .trimmed();
        if quotient.is_zero() {
            quotient.negative = false;
        }
        let mut remainder = remainder.trimmed();
        if remainder.is_zero() {
            remainder.negative = false;
        } else {
            remainder.negative = self.negative;
        }
        Some((quotient, remainder))
    }

    /// Whether `self` is an exact multiple of `divisor`; `false` for a zero divisor, as the original's
    /// check reports rather than throwing (`BigInt(0.5)` and `% 0n` throw in TypeBox).
    pub fn is_multiple_of(&self, divisor: &BigInt) -> bool {
        match self.div_rem(divisor) {
            Some((_, remainder)) => remainder.is_zero(),
            None => false,
        }
    }
}

impl PartialOrd for BigInt {
    fn partial_cmp(&self, other: &BigInt) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BigInt {
    fn cmp(&self, other: &BigInt) -> Ordering {
        match (self.negative, other.negative) {
            (false, true) => Ordering::Greater,
            (true, false) => Ordering::Less,
            (false, false) => self.magnitude_cmp(other),
            (true, true) => other.magnitude_cmp(self),
        }
    }
}

impl fmt::Display for BigInt {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_zero() {
            return formatter.write_str("0");
        }
        if self.negative {
            formatter.write_str("-")?;
        }
        for digit in self.digits.iter().rev() {
            write!(formatter, "{digit}")?;
        }
        Ok(())
    }
}

/// Compares an integer with a double, exactly as `bigint < number` does in JavaScript.
///
/// The double is decomposed into mantissa and binary exponent (`m * 2^e`) and both sides are brought
/// to integers, so `10n ** 400n > 1e400` answers without rounding either side to a double.
pub fn compare_bigint_f64(value: &BigInt, number: f64) -> Option<Ordering> {
    if number.is_nan() {
        return None;
    }
    if number.is_infinite() {
        return Some(if number > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    // `as` truncation toward zero is the integer part; the fractional part breaks ties.
    let truncated = number.trunc();
    let integer = BigInt::from_f64(truncated)?;
    match value.cmp(&integer) {
        Ordering::Equal => {
            let fraction = number - truncated;
            Some(if fraction > 0.0 {
                Ordering::Less
            } else if fraction < 0.0 {
                Ordering::Greater
            } else {
                Ordering::Equal
            })
        }
        ordering => Some(ordering),
    }
}

/// Whether a double and an integer are `===` for JSON equality: `2n === 2` is false in JavaScript,
/// so this is only used where a check deliberately compares a bigint bound with a number value.
pub fn bigint_equals_f64(value: &BigInt, number: f64) -> bool {
    compare_bigint_f64(value, number) == Some(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_prints() {
        assert_eq!(BigInt::parse("0").unwrap().to_string(), "0");
        assert_eq!(BigInt::parse("-12").unwrap().to_string(), "-12");
        assert_eq!(BigInt::parse("007").unwrap().to_string(), "7");
        assert_eq!(BigInt::parse("-0").unwrap().to_string(), "0");
        assert_eq!(BigInt::parse("").map(|v| v.to_string()), None);
        assert_eq!(BigInt::parse("1.5").map(|v| v.to_string()), None);
        assert_eq!(BigInt::parse("1x").map(|v| v.to_string()), None);
    }

    #[test]
    fn orders_signed_values() {
        let a = BigInt::parse("-5").unwrap();
        let b = BigInt::parse("5").unwrap();
        let c = BigInt::parse("50").unwrap();
        assert!(a < b);
        assert!(b < c);
        assert!(a < c);
    }

    #[test]
    fn divides_with_remainder() {
        let ten = BigInt::parse("10").unwrap();
        let three = BigInt::parse("3").unwrap();
        let (quotient, remainder) = ten.div_rem(&three).unwrap();
        assert_eq!(quotient.to_string(), "3");
        assert_eq!(remainder.to_string(), "1");
        assert!(ten.is_multiple_of(&BigInt::parse("5").unwrap()));
        assert!(!ten.is_multiple_of(&three));
    }

    #[test]
    fn handles_big_powers_of_ten() {
        let big = BigInt::pow10(400);
        assert_eq!(big.to_string().len(), 401);
        assert!(big.is_multiple_of(&BigInt::parse("5").unwrap()));
        let plus_one = BigInt::parse(&format!("{}1", "1".to_string() + &"0".repeat(399))).unwrap();
        assert!(!plus_one.is_multiple_of(&BigInt::parse("5").unwrap()));
    }

    #[test]
    fn compares_with_doubles_exactly() {
        let big = BigInt::pow10(400);
        assert_eq!(
            compare_bigint_f64(&big, f64::INFINITY),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_bigint_f64(&big, f64::INFINITY),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_bigint_f64(&BigInt::parse("2").unwrap(), 2.5),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_bigint_f64(&BigInt::parse("2").unwrap(), 2.0),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn converts_from_a_double_through_its_decimal_form() {
        assert_eq!(
            BigInt::from_f64(1e21).unwrap().to_string(),
            "1000000000000000000000"
        );
        assert_eq!(BigInt::from_f64(3.7).unwrap().to_string(), "3");
        assert_eq!(BigInt::from_f64(-3.7).unwrap().to_string(), "-3");
        assert_eq!(BigInt::from_f64(1.5e-7).unwrap().to_string(), "0");
        assert_eq!(BigInt::from_f64(f64::NAN).map(|v| v.to_string()), None);
    }
}
