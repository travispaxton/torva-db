use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

use num_bigint::{BigInt, BigUint, Sign};

pub const EXACT_DIGITS: u64 = 2000;
pub const QUOTIENT_DIGITS: u64 = 38;
const LARGEST_EXPONENT: i64 = 999_999;

#[derive(Clone, PartialEq, Eq, Debug)]
enum Digits {
    Small(u128),
    Big(BigUint),
}

#[derive(Clone, Debug)]
pub struct Number {
    negative: bool,
    digits: Digits,
    exponent: i64,
}

impl PartialEq for Number {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Number {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rounding {
    HalfEven,
    HalfUp,
    Down,
    Floor,
    Ceiling,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TooLong;

fn small_power(n: u64) -> Option<u128> {
    10_u128.checked_pow(u32::try_from(n).ok()?)
}

fn power(n: u64) -> BigUint {
    BigUint::from(10_u8).pow(n as u32)
}

impl Digits {
    fn new(digits: BigUint) -> Self {
        u128::try_from(&digits).map_or(Digits::Big(digits), Digits::Small)
    }

    fn big(&self) -> BigUint {
        match self {
            Digits::Small(n) => BigUint::from(*n),
            Digits::Big(n) => n.clone(),
        }
    }

    fn is_zero(&self) -> bool {
        *self == Digits::Small(0)
    }

    fn count(&self) -> u64 {
        match self {
            Digits::Small(n) => u64::from(n.checked_ilog10().unwrap_or(0)) + 1,
            Digits::Big(n) => {
                let least = (n.bits() - 1) as f64 * std::f64::consts::LOG10_2;
                let guess = least.floor() as u64;
                let more = (0..3).take_while(|i| *n >= power(guess + i)).count();
                guess + more as u64
            }
        }
    }

    fn shifted(&self, places: u64) -> Self {
        if let Digits::Small(n) = self {
            let made = small_power(places).and_then(|power| n.checked_mul(power));
            if let Some(made) = made {
                return Digits::Small(made);
            }
            if *n == 0 {
                return Digits::Small(0);
            }
        }
        Digits::new(self.big() * power(places))
    }

    fn divided(&self, places: u64) -> (Self, Ordering, bool) {
        if places > self.count() + 1 {
            return (Digits::Small(0), Ordering::Less, !self.is_zero());
        }
        if let (Digits::Small(n), Some(power)) = (self, small_power(places)) {
            let (whole, rest) = (n / power, n % power);
            return (Digits::Small(whole), rest.cmp(&(power - rest)), rest != 0);
        }
        let power = power(places);
        let (whole, rest) = (self.big() / &power, self.big() % &power);
        let exact = rest == BigUint::ZERO;
        let half = rest.cmp(&(power - &rest));
        (Digits::new(whole), half, !exact)
    }

    fn is_odd(&self) -> bool {
        match self {
            Digits::Small(n) => n % 2 == 1,
            Digits::Big(n) => n.bit(0),
        }
    }

    fn next(&self) -> Self {
        match self {
            Digits::Small(n) if *n < u128::MAX => Digits::Small(n + 1),
            _ => Digits::new(self.big() + 1_u8),
        }
    }

    fn plus(&self, other: &Self) -> Self {
        if let (Digits::Small(a), Digits::Small(b)) = (self, other)
            && let Some(sum) = a.checked_add(*b)
        {
            return Digits::Small(sum);
        }
        Digits::new(self.big() + other.big())
    }

    fn minus(&self, other: &Self) -> Self {
        if let (Digits::Small(a), Digits::Small(b)) = (self, other) {
            return Digits::Small(a - b);
        }
        Digits::new(self.big() - other.big())
    }

    fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Digits::Small(a), Digits::Small(b)) => a.cmp(b),
            _ => self.big().cmp(&other.big()),
        }
    }
}

impl fmt::Display for Digits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Digits::Small(n) => n.fmt(f),
            Digits::Big(n) => n.fmt(f),
        }
    }
}

impl Number {
    pub fn new(negative: bool, digits: u128, exponent: i64) -> Self {
        Number {
            negative,
            digits: Digits::Small(digits),
            exponent,
        }
    }

    pub fn parts(&self) -> Option<(bool, u128, i64)> {
        match self.digits {
            Digits::Small(digits) => Some((self.negative, digits, self.exponent)),
            Digits::Big(_) => None,
        }
    }

    pub fn is_zero(&self) -> bool {
        self.digits.is_zero()
    }

    pub fn is_negative(&self) -> bool {
        self.negative && !self.is_zero()
    }

    pub fn digits(&self) -> u64 {
        self.digits.count()
    }

    pub fn adjusted(&self) -> i64 {
        self.exponent + self.digits() as i64 - 1
    }

    pub fn negated(mut self) -> Self {
        self.negative = !self.negative;
        self
    }

    pub fn magnitude(mut self) -> Self {
        self.negative = false;
        self
    }

    pub fn sign(&self) -> Self {
        Number::new(self.is_negative(), (!self.is_zero()).into(), 0)
    }

    fn fixed(mut self) -> Result<Self, TooLong> {
        let extra = self.digits().saturating_sub(EXACT_DIGITS);
        if extra > 0 {
            let (digits, _, lost) = self.digits.divided(extra);
            if lost {
                return Err(TooLong);
            }
            (self.digits, self.exponent) = (digits, self.exponent + extra as i64);
        }
        let too_big = !self.is_zero() && self.adjusted().abs() > LARGEST_EXPONENT;
        if too_big { Err(TooLong) } else { Ok(self) }
    }

    fn aligned(&self, other: &Self) -> Result<(Digits, Digits, i64), TooLong> {
        let exponent = self.exponent.min(other.exponent);
        let shift = |number: &Self| {
            let places = number.exponent.abs_diff(exponent);
            let fits = number.is_zero() || places <= 2 * EXACT_DIGITS + 2;
            let made = || number.digits.shifted(places);
            fits.then(made).ok_or(TooLong)
        };
        Ok((shift(self)?, shift(other)?, exponent))
    }

    pub fn plus(&self, other: &Self) -> Result<Self, TooLong> {
        let (a, b, exponent) = match self.aligned(other) {
            Err(TooLong) if self.is_zero() => return other.clone().padded(self.exponent),
            Err(TooLong) if other.is_zero() => return self.clone().padded(other.exponent),
            found => found?,
        };
        let (negative, digits) = if self.negative == other.negative {
            (self.negative, a.plus(&b))
        } else {
            match a.compare(&b) {
                Ordering::Equal => (false, Digits::Small(0)),
                Ordering::Greater => (self.negative, a.minus(&b)),
                Ordering::Less => (other.negative, b.minus(&a)),
            }
        };
        let made = Number {
            negative,
            digits,
            exponent,
        };
        made.fixed()
    }

    fn padded(mut self, exponent: i64) -> Result<Self, TooLong> {
        let room = EXACT_DIGITS.saturating_sub(self.digits());
        let places = room.min(self.exponent.saturating_sub(exponent).max(0) as u64);
        self.digits = self.digits.shifted(places);
        self.exponent -= places as i64;
        self.fixed()
    }

    pub fn minus(&self, other: &Self) -> Result<Self, TooLong> {
        self.plus(&other.clone().negated())
    }

    pub fn times(&self, other: &Self) -> Result<Self, TooLong> {
        let digits = match (&self.digits, &other.digits) {
            (Digits::Small(a), Digits::Small(b)) => a.checked_mul(*b).map(Digits::Small),
            _ => None,
        };
        let made = Number {
            negative: self.negative != other.negative,
            digits: digits.unwrap_or_else(|| Digits::new(self.digits.big() * other.digits.big())),
            exponent: self.exponent + other.exponent,
        };
        made.fixed()
    }

    pub fn over(&self, other: &Self) -> Result<Self, TooLong> {
        let negative = self.negative != other.negative;
        let ideal = self.exponent - other.exponent;
        if self.is_zero() {
            return Ok(Number::new(negative, 0, ideal));
        }
        let shift = other.digits() as i64 - self.digits() as i64 + QUOTIENT_DIGITS as i64 + 1;
        let (mut top, mut bottom) = (self.digits.big(), other.digits.big());
        if shift >= 0 {
            top *= power(shift as u64);
        } else {
            bottom *= power(shift.unsigned_abs());
        }
        let (mut digits, rest) = (&top / &bottom, &top % &bottom);
        let mut exponent = ideal - shift;
        if rest != BigUint::ZERO {
            if &digits % 5_u8 == BigUint::ZERO {
                digits += 1_u8;
            }
        } else {
            while exponent < ideal && &digits % 10_u8 == BigUint::ZERO {
                digits /= 10_u8;
                exponent += 1;
            }
        }
        let made = Number {
            negative,
            digits: Digits::new(digits),
            exponent,
        };
        let extra = made.digits().saturating_sub(QUOTIENT_DIGITS);
        if extra == 0 {
            return Ok(made);
        }
        let mut made = made.rescaled(exponent + extra as i64, Rounding::HalfEven);
        if made.digits() > QUOTIENT_DIGITS {
            made = made.rescaled(made.exponent + 1, Rounding::HalfEven);
        }
        Ok(made)
    }

    pub fn remainder(&self, other: &Self) -> Result<Self, TooLong> {
        let ideal = self.exponent.min(other.exponent);
        let further = self.adjusted() - other.adjusted();
        if self.is_zero() || further <= -2 {
            return self.clone().padded(ideal);
        }
        if further > EXACT_DIGITS as i64 {
            return Err(TooLong);
        }
        let (a, b, exponent) = self.aligned(other)?;
        let (a, b) = (a.big(), b.big());
        if Digits::new(&a / &b).count() > EXACT_DIGITS {
            return Err(TooLong);
        }
        let made = Number {
            negative: self.negative,
            digits: Digits::new(a % b),
            exponent,
        };
        made.fixed()
    }

    pub fn rescaled(&self, exponent: i64, rounding: Rounding) -> Self {
        let negative = self.negative;
        let digits = if self.is_zero() {
            Digits::Small(0)
        } else if exponent <= self.exponent {
            self.digits.shifted(self.exponent.abs_diff(exponent))
        } else {
            let (digits, half, lost) = self.digits.divided(self.exponent.abs_diff(exponent));
            let up = match rounding {
                Rounding::HalfUp => half.is_ge(),
                Rounding::HalfEven => half.is_gt() || half.is_eq() && digits.is_odd(),
                Rounding::Down => false,
                Rounding::Floor => negative,
                Rounding::Ceiling => !negative,
            };
            if lost && up { digits.next() } else { digits }
        };
        Number {
            negative,
            digits,
            exponent,
        }
    }

    pub fn rounded(&self, places: i64) -> Result<Self, TooLong> {
        let grows = self.adjusted() + places + 1;
        if !self.is_zero() && grows > EXACT_DIGITS as i64 {
            return Err(TooLong);
        }
        let made = self.rescaled(-places, Rounding::HalfUp);
        let long = made.digits() > EXACT_DIGITS;
        if long { Err(TooLong) } else { Ok(made) }
    }

    pub fn whole(&self, rounding: Rounding) -> Self {
        if self.exponent >= 0 {
            return self.clone();
        }
        self.rescaled(0, rounding)
    }

    pub fn to_int(&self) -> Option<i128> {
        if self.is_zero() {
            return Some(0);
        }
        if self.adjusted() > 40 {
            return None;
        }
        let Digits::Small(digits) = self.rescaled(0, Rounding::Down).digits else {
            return None;
        };
        let digits = i128::try_from(digits).ok()?;
        Some(if self.negative { -digits } else { digits })
    }

    pub fn to_float(&self) -> f64 {
        let sign = if self.negative { "-" } else { "" };
        let text = format!("{sign}{}e{}", self.digits, self.exponent);
        text.parse().unwrap_or(f64::NAN)
    }

    pub fn exact(value: f64) -> Self {
        let bits = value.to_bits();
        let power = (bits >> 52 & 0x7ff) as i64;
        let fraction = bits & ((1 << 52) - 1);
        let (digits, power) = match power {
            0 => (fraction, -1074),
            power => (fraction | 1 << 52, power - 1075),
        };
        let (digits, exponent) = if power >= 0 {
            (BigUint::from(digits) << power as u64, 0)
        } else {
            let places = power.unsigned_abs();
            (
                BigUint::from(digits) * BigUint::from(5_u8).pow(places as u32),
                power,
            )
        };
        Number {
            negative: value.is_sign_negative(),
            digits: Digits::new(digits),
            exponent,
        }
    }

    pub fn plain(&self) -> String {
        let sign = if self.negative { "-" } else { "" };
        if self.exponent >= 0 {
            let zeros = if self.is_zero() { 0 } else { self.exponent };
            return format!("{sign}{}{}", self.digits, "0".repeat(zeros as usize));
        }
        let places = self.exponent.unsigned_abs() as usize;
        let text = format!("{:0>width$}", self.digits.to_string(), width = places + 1);
        let (whole, rest) = text.split_at(text.len() - places);
        format!("{sign}{whole}.{rest}")
    }

    pub fn normal(&self) -> Self {
        let (negative, digits, exponent) = self.key();
        let digits = Digits::new(digits.parse().unwrap_or_default());
        Number {
            negative,
            digits,
            exponent,
        }
    }

    pub fn key(&self) -> (bool, String, i64) {
        if self.is_zero() {
            return (false, String::new(), 0);
        }
        let text = self.digits.to_string();
        let kept = text.trim_end_matches('0');
        let exponent = self.exponent + (text.len() - kept.len()) as i64;
        (self.negative, kept.into(), exponent)
    }
}

impl Ord for Number {
    fn cmp(&self, other: &Self) -> Ordering {
        let sign = |number: &Self| match (number.is_zero(), number.negative) {
            (true, _) => 0,
            (false, true) => -1,
            (false, false) => 1,
        };
        let by_sign = sign(self).cmp(&sign(other));
        if by_sign.is_ne() || self.is_zero() {
            return by_sign;
        }
        let exponent = self.exponent.min(other.exponent);
        let size = self.adjusted().cmp(&other.adjusted()).then_with(|| {
            let shift = |n: &Self| n.digits.shifted(n.exponent.abs_diff(exponent));
            shift(self).compare(&shift(other))
        });
        if self.negative { size.reverse() } else { size }
    }
}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl From<i128> for Number {
    fn from(value: i128) -> Self {
        Number::new(value < 0, value.unsigned_abs(), 0)
    }
}

impl From<BigInt> for Number {
    fn from(value: BigInt) -> Self {
        Number {
            negative: value.sign() == Sign::Minus,
            digits: Digits::new(value.into_parts().1),
            exponent: 0,
        }
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.negative { "-" } else { "" };
        let digits = self.digits.to_string();
        let left = self.exponent + digits.len() as i64;
        if self.exponent <= 0 && left > -6 {
            return f.write_str(&self.plain());
        }
        let (first, rest) = digits.split_at(1);
        let dot = if rest.is_empty() { "" } else { "." };
        write!(f, "{sign}{first}{dot}{rest}E{:+}", left - 1)
    }
}

impl FromStr for Number {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let (negative, body) = match text.as_bytes().first() {
            Some(b'-') => (true, &text[1..]),
            Some(b'+') => (false, &text[1..]),
            _ => (false, text),
        };
        let (body, exponent) = match body.split_once(['e', 'E']) {
            Some((body, exponent)) => (body, exponent),
            None => (body, "0"),
        };
        let (whole, fraction) = body.split_once('.').unwrap_or((body, ""));
        let digits = [whole, fraction].concat();
        let unsigned = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
        let plain = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        if !plain(&digits) || !plain(unsigned) {
            return Err(());
        }
        let exponent: i64 = exponent.parse().map_err(drop)?;
        let digits = BigUint::parse_bytes(digits.as_bytes(), 10).ok_or(())?;
        Ok(Number {
            negative,
            digits: Digits::new(digits),
            exponent: exponent.checked_sub(fraction.len() as i64).ok_or(())?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_numbers_have_no_exponent() {
        for text in ["0.0000000001", "-100.0000000000", "0.00", "12"] {
            assert_eq!(text.parse::<Number>().unwrap().plain(), text);
        }
    }
}
