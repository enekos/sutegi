//! [`Number`]: a JSON number that never silently loses digits.
//!
//! JSON numbers are arbitrary-precision decimals; `f64` is not. Storing every
//! number as `f64` rounds integers past 2^53 (a Postgres `bigint` id of
//! `9007199254740993` reads back as `…992`) and long decimals (`numeric`
//! money). A [`Number`] instead holds the cheapest *exact* representation:
//!
//! * an `i64` for every integer that fits (the common case: ids, counts),
//! * an `f64` when its shortest decimal form is the number itself (every
//!   decimal with at most 15 significant digits, and anything `f64` produced),
//! * otherwise the original decimal text, verbatim.
//!
//! The representation is canonical, so derived equality is value equality for
//! everything an `i64` or `f64` can hold: `Number::from(3.0) == Number::from(3)`.
//! Decimal-text numbers compare by their text.

use std::cmp::Ordering;
use std::fmt::{self, NumBuffer};
use std::str::FromStr;

/// A JSON number, stored exactly. Build one with `From` (`i64`, `u64`, `f64`,
/// and the smaller primitives) or parse decimal text with [`str::parse`].
#[derive(Clone, PartialEq)]
pub struct Number(Repr);

#[derive(Clone, PartialEq)]
enum Repr {
    Int(i64),
    /// Invariant: not an integer within `i64` range (those are `Int`). May be
    /// non-finite (from `From<f64>`), which serializes as `null`.
    Float(f64),
    /// Invariant: valid JSON number grammar that neither `Int` nor `Float`
    /// holds exactly.
    Decimal(Box<str>),
}

/// `2^63` as `f64`: the first integral `f64` outside `i64`.
const I64_BOUND: f64 = 9_223_372_036_854_775_808.0;

/// Decimals with at most this many significant digits round-trip through
/// `f64` (`DBL_DIG`), so they are stored as `f64` without a check.
const F64_EXACT_DIGITS: usize = 15;

impl Number {
    /// The value as an `i64`, only when it is an integer that fits. Never
    /// saturates or truncates.
    pub fn as_i64(&self) -> Option<i64> {
        match self.0 {
            Repr::Int(i) => Some(i),
            _ => None,
        }
    }

    /// The value as a `u64`, only when it is a non-negative integer that fits.
    pub fn as_u64(&self) -> Option<u64> {
        match &self.0 {
            Repr::Int(i) => u64::try_from(*i).ok(),
            // An integral f64 past i64 (e.g. `1e19`) is still an exact integer.
            Repr::Float(f) if f.fract() == 0.0 && (0.0..2.0 * I64_BOUND).contains(f) => {
                Some(*f as u64)
            }
            Repr::Float(_) => None,
            Repr::Decimal(s) => s.parse().ok(),
        }
    }

    /// The nearest `f64`. Exact for `f64`-backed values and integers up to
    /// 2^53; rounded otherwise — use [`Number::as_i64`] or the `Display` text
    /// when every digit matters.
    pub fn as_f64(&self) -> f64 {
        match &self.0 {
            Repr::Int(i) => *i as f64,
            Repr::Float(f) => *f,
            // Validated grammar within f64 range, so this cannot fail.
            Repr::Decimal(s) => s.parse().unwrap_or(f64::NAN),
        }
    }

    /// Whether this value fits an `i64` exactly ([`Number::as_i64`] is `Some`).
    pub fn is_i64(&self) -> bool {
        matches!(self.0, Repr::Int(_))
    }

    /// Whether the value is mathematically an integer, of any size.
    pub fn is_integer(&self) -> bool {
        match &self.0 {
            Repr::Int(_) => true,
            Repr::Float(f) => f.is_finite() && f.fract() == 0.0,
            Repr::Decimal(s) if s.contains(['e', 'E']) => self.as_f64().fract() == 0.0,
            Repr::Decimal(s) => s
                .split_once('.')
                .is_none_or(|(_, frac)| frac.bytes().all(|b| b == b'0')),
        }
    }

    /// Append the JSON text. Non-finite floats (not representable in JSON)
    /// become `null`.
    pub(crate) fn write_to(&self, out: &mut String) {
        match &self.0 {
            Repr::Int(i) => out.push_str(i.format_into(&mut NumBuffer::new())),
            Repr::Float(f) if f.is_finite() => {
                use std::fmt::Write as _;
                // An integral float here is past i64. Its plain digits would
                // re-parse as an exact integer (`1e19` is really
                // 10000000000000000000, but `1.0542280528988530e19` is not
                // 10542280528988530000), so write the exponent form, which
                // re-parses to this same f64.
                let _ = if f.fract() == 0.0 {
                    write!(out, "{f:e}")
                } else {
                    write!(out, "{f}")
                };
            }
            Repr::Float(_) => out.push_str("null"),
            Repr::Decimal(s) => out.push_str(s),
        }
    }

    /// Build from text already validated by [`scan`].
    #[inline]
    pub(crate) fn from_scanned(raw: &str, shape: Shape) -> Result<Number, String> {
        if shape.integer
            && let Ok(i) = raw.parse::<i64>()
        {
            return Ok(Number(Repr::Int(i)));
        }
        let f: f64 = raw.parse().map_err(|_| format!("invalid number '{raw}'"))?;
        // A number past f64's range would be a value no consumer can read
        // back; reject it rather than store an unbounded digit string.
        if !f.is_finite() {
            return Err(format!("number out of range '{raw}'"));
        }
        if shape.integer {
            // Past i64 but inside f64's range: keep the digits.
            return Ok(Number(Repr::Decimal(raw.into())));
        }
        if shape.significant <= F64_EXACT_DIGITS {
            return Ok(Number::from(f));
        }
        // Long decimals: f64 is exact only if its shortest form is the text.
        let mut shortest = String::with_capacity(raw.len());
        Number(Repr::Float(f)).write_to(&mut shortest);
        if shortest == raw {
            Ok(Number::from(f))
        } else {
            Ok(Number(Repr::Decimal(raw.into())))
        }
    }
}

/// What [`scan`] learned about a number's text.
#[derive(Clone, Copy)]
pub(crate) struct Shape {
    /// No fraction and no exponent.
    integer: bool,
    /// Mantissa digits from the first non-zero one (trailing zeros count, so
    /// this may over-count; it never under-counts).
    significant: usize,
}

/// Match the RFC 8259 number grammar at `at`:
/// `-? (0 | [1-9][0-9]*) (\.[0-9]+)? ([eE][+-]?[0-9]+)?`. Returns the end
/// offset, or `None` when the text there is not a JSON number (`01` scans
/// as `0` and leaves `1` for the caller to reject as trailing input).
#[inline]
pub(crate) fn scan(b: &[u8], at: usize) -> Option<(usize, Shape)> {
    let mut i = at;
    if b.get(i) == Some(&b'-') {
        i += 1;
    }
    let int_digits = match b.get(i) {
        Some(b'0') => {
            i += 1;
            0 // a lone leading zero is not significant
        }
        Some(b'1'..=b'9') => digit_run(b, &mut i),
        _ => return None,
    };
    let mut shape = Shape {
        integer: true,
        significant: int_digits,
    };
    if b.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        let frac_digits = digit_run(b, &mut i);
        if frac_digits == 0 {
            return None;
        }
        shape.integer = false;
        shape.significant += if int_digits == 0 {
            // `0.000123`: leading fraction zeros are not significant either.
            let zeros = b[frac_start..i].iter().take_while(|&&d| d == b'0').count();
            frac_digits - zeros
        } else {
            frac_digits
        };
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if digit_run(b, &mut i) == 0 {
            return None;
        }
        shape.integer = false;
    }
    Some((i, shape))
}

/// Advance `i` past a run of ASCII digits, returning how many there were.
fn digit_run(b: &[u8], i: &mut usize) -> usize {
    let start = *i;
    while b.get(*i).is_some_and(u8::is_ascii_digit) {
        *i += 1;
    }
    *i - start
}

/// Parse decimal text in strict JSON number grammar (no `+1`, `01`, `1.`,
/// `NaN`, `inf`, or surrounding whitespace) into its exact representation.
impl FromStr for Number {
    type Err = String;

    fn from_str(s: &str) -> Result<Number, String> {
        match scan(s.as_bytes(), 0) {
            Some((end, shape)) if end == s.len() => Number::from_scanned(s, shape),
            _ => Err(format!("invalid number '{s}'")),
        }
    }
}

impl From<f64> for Number {
    /// Integral values within `i64` become exact integers (so `3.0` equals
    /// `3` and serializes as `3`); everything else stays `f64`.
    fn from(f: f64) -> Number {
        if f.fract() == 0.0 && (-I64_BOUND..I64_BOUND).contains(&f) {
            Number(Repr::Int(f as i64))
        } else {
            Number(Repr::Float(f))
        }
    }
}

impl From<f32> for Number {
    fn from(f: f32) -> Number {
        Number::from(f64::from(f))
    }
}

impl From<i64> for Number {
    fn from(i: i64) -> Number {
        Number(Repr::Int(i))
    }
}

impl From<u64> for Number {
    fn from(u: u64) -> Number {
        match i64::try_from(u) {
            Ok(i) => Number(Repr::Int(i)),
            Err(_) => Number(Repr::Decimal(u.to_string().into())),
        }
    }
}

impl From<usize> for Number {
    fn from(u: usize) -> Number {
        Number::from(u as u64)
    }
}

macro_rules! from_small_int {
    ($($t:ty),*) => {$(
        impl From<$t> for Number {
            fn from(i: $t) -> Number {
                Number(Repr::Int(i64::from(i)))
            }
        }
    )*};
}
from_small_int!(i8, i16, i32, u8, u16, u32);

/// Numeric order: exact between integers, by nearest `f64` otherwise.
impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Number) -> Option<Ordering> {
        match (&self.0, &other.0) {
            (Repr::Int(a), Repr::Int(b)) => Some(a.cmp(b)),
            _ => self.as_f64().partial_cmp(&other.as_f64()),
        }
    }
}

/// The JSON text, exactly as it serializes.
impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Repr::Int(i) => f.write_str(i.format_into(&mut NumBuffer::new())),
            Repr::Decimal(s) => f.write_str(s),
            Repr::Float(_) => {
                let mut out = String::new();
                self.write_to(&mut out);
                f.write_str(&out)
            }
        }
    }
}

impl fmt::Debug for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn representation_is_canonical() {
        assert_eq!(Number::from(3.0), Number::from(3));
        assert_eq!("1.0".parse::<Number>().unwrap(), Number::from(1));
        assert_eq!("2.5".parse::<Number>().unwrap(), Number::from(2.5));
        assert!(Number::from(-0.0).is_i64());
        assert!(!Number::from(I64_BOUND).is_i64());
        assert_eq!(Number::from(u64::MAX).to_string(), "18446744073709551615");
        assert_eq!(Number::from(u64::MAX).as_u64(), Some(u64::MAX));
        assert_eq!(Number::from(u64::MAX).as_i64(), None);
        // A float past i64 is written in exponent form so it re-parses as
        // itself, not as the decimal digits of its shortest form.
        assert_eq!(Number::from(1e19).to_string(), "1e19");
        assert_eq!("1e19".parse::<Number>().unwrap(), Number::from(1e19));
        assert_eq!(
            Number::from(1e19).as_u64(),
            Some(10_000_000_000_000_000_000)
        );
        let digits: Number = "10542280528988530000".parse().unwrap();
        assert_eq!(digits.as_u64(), Some(10_542_280_528_988_530_000));
    }

    #[test]
    fn integer_check_covers_every_representation() {
        assert!(Number::from(7).is_integer());
        assert!(Number::from(1e300).is_integer());
        assert!(!Number::from(0.5).is_integer());
        assert!(!Number::from(f64::NAN).is_integer());
        assert!(
            "12345678901234567.00"
                .parse::<Number>()
                .unwrap()
                .is_integer()
        );
        assert!(
            !"12345678901234567.01"
                .parse::<Number>()
                .unwrap()
                .is_integer()
        );
    }

    #[test]
    fn strict_from_str() {
        for bad in ["", " 1", "1 ", "+1", "01", "1.", ".1", "NaN", "inf", "1e"] {
            assert!(bad.parse::<Number>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn orders_numerically() {
        assert!(Number::from(i64::MAX) > Number::from(i64::MAX - 1));
        assert!(Number::from(1) < Number::from(1.5));
        assert!(
            Number::from(f64::NAN)
                .partial_cmp(&Number::from(1))
                .is_none()
        );
    }
}
