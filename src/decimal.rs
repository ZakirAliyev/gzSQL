//! Exact decimal numbers such as 19.99, for money.
//!
//! A number is an integer (`units`) and how many of its digits come after the
//! point (`scale`): 19.99 is 1999 with scale 2. It has at most 38 digits. When
//! a result needs more, the last digits after the point are rounded off; when
//! there is no room before the point, there is no result.

use std::cmp::Ordering;
use std::fmt;

pub const MAX_DIGITS: u8 = 38;
/// 10^38; units are always smaller.
const LIMIT: u128 = 10_u128.pow(MAX_DIGITS as u32);
/// A division that does not end is worked out to this many digits after the
/// point. A small result gets more: this many after the zeros in front.
const DIVISION_SCALE: u8 = 16;

/// `==` also compares the scale; use `compare` to compare the numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decimal {
    units: i128,
    scale: u8,
}

fn power(exponent: u8) -> u128 {
    10_u128.pow(exponent.into()) // at most 38 everywhere below
}

/// Rounds half away from zero: 2.5 becomes 3.
fn divide_rounded(a: u128, b: u128) -> u128 {
    a / b + u128::from(a % b >= b - a % b)
}

impl Decimal {
    /// `None` if it has too many digits.
    pub fn new(units: i128, scale: u8) -> Option<Decimal> {
        let fits = units.unsigned_abs() < LIMIT && scale <= MAX_DIGITS;
        fits.then_some(Decimal { units, scale })
    }

    fn from_parts(negative: bool, units: u128, scale: u8) -> Option<Decimal> {
        let units = i128::try_from(units).ok()?;
        Decimal::new(if negative { -units } else { units }, scale)
    }

    pub fn units(self) -> i128 {
        self.units
    }

    pub fn scale(self) -> u8 {
        self.scale
    }

    /// Reads `-12.50` or `1.2e3`. `None` if it is not a number or has too many
    /// digits to be kept exactly.
    pub fn parse(text: &str) -> Option<Decimal> {
        let (negative, rest) = match text.as_bytes().first()? {
            b'-' => (true, &text[1..]),
            b'+' => (false, &text[1..]),
            _ => (false, text),
        };
        let (number, exponent) = match rest.split_once(['e', 'E']) {
            Some((number, exponent)) => (number, exponent.parse::<i32>().ok()?),
            None => (rest, 0),
        };
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        if whole.is_empty() && fraction.is_empty() {
            return None;
        }
        let mut units: u128 = 0;
        for c in whole.chars().chain(fraction.chars()) {
            let digit = u128::from(c.to_digit(10)?);
            units = (units < LIMIT / 10).then(|| units * 10 + digit)?;
        }
        let mut scale = i32::try_from(fraction.len()).ok()?.checked_sub(exponent)?;
        if units == 0 {
            scale = scale.clamp(0, MAX_DIGITS.into());
        }
        while scale < 0 {
            units = units.checked_mul(10).filter(|units| *units < LIMIT)?;
            scale += 1;
        }
        Decimal::from_parts(negative, units, u8::try_from(scale).ok()?)
    }

    /// The shortest decimal number that reads back as `n`.
    pub fn from_float(n: f64) -> Option<Decimal> {
        Decimal::parse(&n.to_string())
    }

    pub fn to_float(self) -> f64 {
        // Both parts are exact, so the division rounds only once.
        if self.units.unsigned_abs() < 1 << 53 && self.scale <= 22 {
            return self.units as f64 / 10_f64.powi(self.scale.into());
        }
        self.to_string().parse().unwrap_or(0.0) // it is always a number
    }

    /// Rounds to a whole number.
    pub fn to_int(self) -> Option<i64> {
        i64::try_from(self.rescale(0)?.units).ok()
    }

    /// The same number with `scale` digits after the point, rounded if those
    /// are fewer.
    pub fn rescale(self, scale: u8) -> Option<Decimal> {
        let units = self.units.unsigned_abs();
        let units = if scale < self.scale {
            divide_rounded(units, power(self.scale - scale))
        } else {
            units.checked_mul(power(scale.min(MAX_DIGITS) - self.scale))?
        };
        Decimal::from_parts(self.units < 0, units, scale)
    }

    /// Rounds to a number of digits after the point. Below 0, digits before it
    /// become zeros.
    pub fn round(self, digits: i64) -> Option<Decimal> {
        if digits >= self.scale.into() {
            return Some(self);
        }
        if let Ok(digits) = u8::try_from(digits) {
            return self.rescale(digits);
        }
        let dropped = digits.unsigned_abs().saturating_add(self.scale.into());
        let Some(dropped) = u8::try_from(dropped).ok().filter(|d| *d <= MAX_DIGITS) else {
            return Decimal::new(0, 0);
        };
        let kept = divide_rounded(self.units.unsigned_abs(), power(dropped));
        let units = kept.checked_mul(power(dropped - self.scale))?;
        Decimal::from_parts(self.units < 0, units, 0)
    }

    /// The largest whole number that is not above this one.
    pub fn floor(self) -> Option<Decimal> {
        Decimal::new(self.units.div_euclid(power(self.scale) as i128), 0)
    }

    pub fn ceil(self) -> Option<Decimal> {
        self.negate().floor().map(Decimal::negate)
    }

    pub fn negate(self) -> Decimal {
        Decimal {
            units: -self.units,
            scale: self.scale,
        }
    }

    pub fn abs(self) -> Decimal {
        Decimal {
            units: self.units.abs(),
            scale: self.scale,
        }
    }

    pub fn is_zero(self) -> bool {
        self.units == 0
    }

    /// Drops zeros at the end, so that equal numbers become the same: 1.50 is
    /// 1.5. Leaves at least `scale` digits after the point.
    fn trim(mut self, scale: u8) -> Decimal {
        while self.scale > scale && self.units % 10 == 0 {
            self.units /= 10;
            self.scale -= 1;
        }
        self
    }

    pub fn normal(self) -> Decimal {
        self.trim(0)
    }

    pub fn compare(self, other: Decimal) -> Ordering {
        // Whole part and fraction apart, since a common scale may not fit.
        let parts = |d: Decimal| {
            let one = power(d.scale) as i128;
            let fraction = d.units % one * power(MAX_DIGITS - d.scale) as i128;
            (d.units / one, fraction)
        };
        parts(self).cmp(&parts(other))
    }

    pub fn plus(self, other: Decimal) -> Option<Decimal> {
        let scales = (0..=self.scale.max(other.scale)).rev();
        // The first one fits, except for very long numbers.
        scales.into_iter().find_map(|scale| {
            let (a, b) = (self.rescale(scale)?, other.rescale(scale)?);
            Decimal::new(a.units + b.units, scale)
        })
    }

    pub fn minus(self, other: Decimal) -> Option<Decimal> {
        self.plus(other.negate())
    }

    pub fn multiply(self, other: Decimal) -> Option<Decimal> {
        let scale = self.scale + other.scale;
        let exact = self.units.checked_mul(other.units);
        if let Some(result) = exact.and_then(|units| Decimal::new(units, scale)) {
            return Some(result);
        }
        // Too long for one integer: multiply digit by digit, then round.
        let digits = |d: Decimal| -> Vec<u32> {
            let text = d.units.unsigned_abs().to_string();
            text.bytes().rev().map(|b| u32::from(b - b'0')).collect()
        };
        let (a, b) = (digits(self), digits(other));
        let mut product = vec![0; a.len() + b.len()]; // the last digit comes first
        for (i, x) in a.iter().enumerate() {
            for (j, y) in b.iter().enumerate() {
                product[i + j] += x * y;
            }
        }
        for i in 1..product.len() {
            product[i] += product[i - 1] / 10;
            product[i - 1] %= 10;
        }
        while product.last() == Some(&0) {
            product.pop();
        }
        // One digit is left free, because rounding up may need it.
        let too_long = product.len().saturating_sub(usize::from(MAX_DIGITS) - 1);
        let dropped = too_long.max(usize::from(scale.saturating_sub(MAX_DIGITS)));
        let scale = u8::try_from(usize::from(scale).checked_sub(dropped)?).ok()?;
        let kept = product.iter().skip(dropped).rev();
        let mut units = kept.fold(0_u128, |sum, digit| sum * 10 + u128::from(*digit));
        if dropped > 0 && product.get(dropped - 1).is_some_and(|digit| *digit >= 5) {
            units += 1;
        }
        Decimal::from_parts((self.units < 0) != (other.units < 0), units, scale)
    }

    /// `None` also for a division by zero.
    pub fn divide(self, other: Decimal) -> Option<Decimal> {
        let (a, b) = (self.units.unsigned_abs(), other.units.unsigned_abs());
        let mut units = a.checked_div(b)?;
        let mut rest = a % b;
        let mut scale = i32::from(self.scale) - i32::from(other.scale);
        let shortest = self.scale.max(other.scale);
        // Long division, one more digit at a time.
        let is_short = |units: u128| units < power(DIVISION_SCALE - 1);
        while units < LIMIT / 10
            && (scale < shortest.max(DIVISION_SCALE).into()
                || (rest > 0 && is_short(units) && scale < MAX_DIGITS.into()))
        {
            let digit;
            (digit, rest) = next_digit(rest, b);
            units = units * 10 + digit;
            scale += 1;
        }
        units += u128::from(rest >= b - rest);
        let negative = (self.units < 0) != (other.units < 0);
        let result = Decimal::from_parts(negative, units, u8::try_from(scale).ok()?)?;
        Some(result.trim(shortest))
    }

    /// What is left after dividing; it has the sign of `self`.
    pub fn remainder(self, other: Decimal) -> Option<Decimal> {
        let (a, b) = (self.units.unsigned_abs(), other.units.unsigned_abs());
        let scale = self.scale.max(other.scale);
        let rest = if self.scale > other.scale {
            match b.checked_mul(power(self.scale - other.scale)) {
                Some(b) => a.checked_rem(b)?,
                None => a, // `other` is much larger
            }
        } else {
            let mut rest = a.checked_rem(b)?;
            for _ in self.scale..other.scale {
                (_, rest) = next_digit(rest, b);
            }
            rest
        };
        Decimal::from_parts(self.units < 0, rest, scale)
    }
}

/// One step of a long division: `rest * 10 / b` and what is left of it, where
/// `rest` is less than `b`.
fn next_digit(rest: u128, b: u128) -> (u128, u128) {
    // rest * 10 might not fit, so add it ten times.
    let (mut digit, mut sum) = (0, 0);
    for _ in 0..10 {
        sum += rest;
        if sum >= b {
            sum -= b;
            digit += 1;
        }
    }
    (digit, sum)
}

impl From<i64> for Decimal {
    fn from(n: i64) -> Decimal {
        Decimal {
            units: n.into(),
            scale: 0,
        }
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.units < 0 { "-" } else { "" };
        let width = usize::from(self.scale) + 1;
        let digits = format!("{:0width$}", self.units.unsigned_abs());
        let (whole, fraction) = digits.split_at(digits.len() - usize::from(self.scale));
        let point = if fraction.is_empty() { "" } else { "." };
        write!(f, "{sign}{whole}{point}{fraction}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        Decimal::parse(text).unwrap_or_else(|| panic!("{text}"))
    }

    fn show(result: Option<Decimal>) -> String {
        result.map_or("none".into(), |d| d.to_string())
    }

    const NINES: &str = "99999999999999999999999999999999999999"; // 38

    #[test]
    fn reads_and_writes_numbers() {
        for text in ["0", "0.00", "-0.05", "19.99", "-120", NINES] {
            assert_eq!(d(text).to_string(), text);
        }
        for (text, wanted) in [
            ("+1.50", "1.50"),
            (".5", "0.5"),
            ("5.", "5"),
            ("007", "7"),
            ("1.2e3", "1200"),
            ("12E-3", "0.012"),
            ("-0", "0"),
            ("0e999", "0"),
        ] {
            assert_eq!(d(text).to_string(), wanted, "{text}");
        }
        let long = format!("{NINES}0");
        for text in [
            "", "-", ".", "1x", "1.2.3", "e5", "1e", "1e40", "1e-39", "ə", &long,
        ] {
            assert!(Decimal::parse(text).is_none(), "{text}");
        }
    }

    #[test]
    fn calculates_exactly() {
        assert_eq!(show(d("0.1").plus(d("0.2"))), "0.3");
        assert_eq!(show(d("19.99").multiply(d("3"))), "59.97");
        assert_eq!(show(d("1").minus(d("1.05"))), "-0.05");
        assert_eq!(show(d("10.00").divide(d("4"))), "2.50");
        assert_eq!(show(d("-10").divide(d("3"))), "-3.3333333333333333");
        assert_eq!(show(d("2").divide(d("3"))), "0.6666666666666667");
        assert_eq!(
            show(d("1").divide(d("3e20"))),
            "0.000000000000000000003333333333333333"
        );
        assert_eq!(show(d("1").divide(d("0.00"))), "none");
        assert_eq!(show(d("-7.5").remainder(d("2"))), "-1.5");
        assert_eq!(show(d("1").remainder(d("0"))), "none");
        // Numbers that have no common scale within 38 digits.
        let large = d("-12345678901234567890123456789");
        assert_eq!(
            show(large.remainder(d("0.00000000000000000011"))),
            "-0.00000000000000000004"
        );
        assert_eq!(
            show(d("1e-30").remainder(d("1e30"))),
            d("1e-30").to_string()
        );
    }

    #[test]
    fn rounds_what_does_not_fit() {
        let third = d("1").divide(d("3")).unwrap();
        let product = third.multiply(third).and_then(|p| p.multiply(third));
        let wanted = 1.0 / 27.0;
        assert!((product.unwrap().to_float() - wanted).abs() < 1e-15);
        assert_eq!(show(d(NINES).plus(d("0.4"))), NINES);
        assert_eq!(show(d(NINES).plus(d("1"))), "none");
        assert_eq!(show(d(NINES).multiply(d("10"))), "none");
        assert_eq!(show(d(NINES).multiply(d("0.01"))), {
            let (whole, fraction) = NINES.split_at(36);
            format!("{whole}.{fraction}")
        });
        assert_eq!(show(d(NINES).divide(d(NINES))), "1");
        let long = d("1.2345678901234567890123456789"); // squared, then cut
        let square = show(long.multiply(long));
        assert_eq!(square, "1.524157875323883675049535156253619879");
        let tiny = d("1e-38");
        assert!(tiny.multiply(tiny).unwrap().is_zero());
    }

    #[test]
    fn rounds_half_away_from_zero() {
        for (text, digits, wanted) in [
            ("2.5", 0, "3"),
            ("-2.5", 0, "-3"),
            ("2.449", 1, "2.4"),
            ("1.5", 5, "1.5"),
            ("1250.7", -2, "1300"),
            ("49", -2, "0"),
            ("49", -60, "0"),
        ] {
            assert_eq!(show(d(text).round(digits)), wanted, "{text} {digits}");
        }
        assert_eq!(show(d("-1.5").floor()), "-2");
        assert_eq!(show(d("-1.5").ceil()), "-1");
        assert_eq!(show(d("2.0").ceil()), "2");
    }

    #[test]
    fn compares_numbers_of_any_scale() {
        let sorted = [
            "-99999999999999999999999999999999999999",
            "-1.5",
            "-0.5",
            "0",
            "1e-38",
            "0.5",
            "1.4999",
            "1.5",
            "2",
            NINES,
        ];
        for (i, a) in sorted.iter().enumerate() {
            for (j, b) in sorted.iter().enumerate() {
                assert_eq!(d(a).compare(d(b)), i.cmp(&j), "{a} {b}");
            }
        }
        assert_eq!(d("1.50").compare(d("1.5")), Ordering::Equal);
        assert_eq!(d("1.50").normal(), d("1.5"));
        assert_eq!(d("100").normal(), d("100"));
    }

    /// Small numbers, where integers give the exact answer.
    #[test]
    fn agrees_with_integers() {
        for a in -60_i128..60 {
            for b in -60_i128..60 {
                let (x, y) = (Decimal::new(a, 1).unwrap(), Decimal::new(b, 2).unwrap());
                assert_eq!(x.plus(y).unwrap().units, a * 10 + b);
                assert_eq!(x.multiply(y).unwrap(), Decimal::new(a * b, 3).unwrap());
                assert_eq!(x.compare(y), (a * 10).cmp(&b));
                if b != 0 {
                    let quotient = x.divide(y).unwrap();
                    let wanted = (a * 10) as f64 / b as f64;
                    assert!((quotient.to_float() - wanted).abs() < 1e-13, "{x} {y}");
                    assert_eq!(x.remainder(y).unwrap().units, (a * 10) % b);
                }
            }
        }
    }

    #[test]
    fn floats_survive_the_round_trip() {
        for n in [0.1, -2.5, 1e22, 123456.789, 0.1 + 0.2, 5e-20] {
            assert_eq!(Decimal::from_float(n).unwrap().to_float(), n);
        }
        assert!(Decimal::from_float(1e300).is_none());
        let long = d("0.1234567890123456789012345678901234567");
        assert_eq!(long.to_float(), 0.12345678901234568);
    }
}
