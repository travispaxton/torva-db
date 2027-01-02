use std::borrow::Cow;

use num_bigint::BigInt;

use super::expression::{Kind, shown};
use crate::errors::{Failure, Outcome};
use crate::moment::{self, HOUR, MINUTE, SECOND};
use crate::number::{Number, Rounding, TooLong};
use crate::value::{DATES, DAY, Value};

pub const SMALLEST: i128 = -(1 << 63);
pub const LARGEST: i128 = (1 << 64) - 1;
const UNITS: [&str; 7] = ["year", "month", "week", "day", "hour", "minute", "second"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Returns {
    Kind(Kind),
    Argument(usize),
}

pub struct Signature {
    pub name: &'static str,
    pub accepts: &'static [&'static [Kind]],
    pub least: usize,
    pub returns: Returns,
    pub can_fail: bool,
}

pub const NUMBERS: &[Kind] = &[Kind::Integer, Kind::Decimal, Kind::Float];
const FLOATS: &[Kind] = &[Kind::Integer, Kind::Float];
const INTEGER: &[Kind] = &[Kind::Integer];
const TEXT: &[Kind] = &[Kind::String];
const SIZED: &[Kind] = &[Kind::String, Kind::Bytes];
const DAYS: &[Kind] = &[Kind::Date, Kind::Timestamp];
const CLOCKS: &[Kind] = &[Kind::Time, Kind::Timestamp];

const SIGNATURES: [Signature; 24] = {
    const fn same(
        name: &'static str,
        accepts: &'static [&'static [Kind]],
        least: usize,
        can_fail: bool,
    ) -> Signature {
        Signature {
            name,
            accepts,
            least,
            returns: Returns::Argument(0),
            can_fail,
        }
    }
    const fn gives(
        name: &'static str,
        accepts: &'static [&'static [Kind]],
        least: usize,
        kind: Kind,
        can_fail: bool,
    ) -> Signature {
        Signature {
            name,
            accepts,
            least,
            returns: Returns::Kind(kind),
            can_fail,
        }
    }
    [
        same("abs", &[NUMBERS], 1, true),
        same("ceil", &[NUMBERS], 1, true),
        Signature {
            name: "date_trunc",
            accepts: &[TEXT, DAYS],
            least: 2,
            returns: Returns::Argument(1),
            can_fail: true,
        },
        gives("day", &[DAYS], 1, Kind::Integer, false),
        same("floor", &[NUMBERS], 1, true),
        gives("hour", &[CLOCKS], 1, Kind::Integer, false),
        gives("instr", &[TEXT, TEXT], 2, Kind::Integer, false),
        gives("length", &[SIZED], 1, Kind::Integer, false),
        gives("lower", &[TEXT], 1, Kind::String, false),
        gives("ltrim", &[TEXT, TEXT], 1, Kind::String, false),
        gives("minute", &[CLOCKS], 1, Kind::Integer, false),
        gives("month", &[DAYS], 1, Kind::Integer, false),
        gives("power", &[FLOATS, FLOATS], 2, Kind::Float, true),
        gives("replace", &[TEXT, TEXT, TEXT], 3, Kind::String, false),
        same("round", &[NUMBERS, INTEGER], 1, true),
        gives("rtrim", &[TEXT, TEXT], 1, Kind::String, false),
        gives("second", &[CLOCKS], 1, Kind::Integer, false),
        same("sign", &[NUMBERS], 1, false),
        gives("sqrt", &[FLOATS], 1, Kind::Float, true),
        gives("substr", &[TEXT, INTEGER, INTEGER], 2, Kind::String, true),
        gives("trim", &[TEXT, TEXT], 1, Kind::String, false),
        same("trunc", &[NUMBERS], 1, true),
        gives("upper", &[TEXT], 1, Kind::String, false),
        gives("year", &[DAYS], 1, Kind::Integer, false),
    ]
};

pub fn known_as(name: &str) -> &str {
    match name {
        "ceiling" => "ceil",
        "substring" => "substr",
        "pow" => "power",
        name => name,
    }
}

pub fn signature(name: &str) -> Option<&'static Signature> {
    static ALL: [Signature; 24] = SIGNATURES;
    ALL.iter().find(|signature| signature.name == name)
}

pub fn in_range(value: i128) -> Outcome<i128> {
    if (SMALLEST..=LARGEST).contains(&value) {
        return Ok(value);
    }
    let sign = if value < 0 { "-" } else { "" };
    let size = value.unsigned_abs();
    Err(Failure::data(format!(
        "An integer is out of range: {sign}{size:#x}"
    )))
}

pub fn big_in_range(value: &BigInt) -> Outcome<i128> {
    match i128::try_from(value) {
        Ok(value) => in_range(value),
        Err(_) => Err(Failure::data(format!(
            "An integer is out of range: {value:#x}"
        ))),
    }
}

pub fn too_long(_: TooLong) -> Failure {
    Failure::data("A decimal result has too many digits")
}

pub fn exact_round(value: f64, places: i64) -> f64 {
    if !value.is_finite() || places > 323 {
        return value;
    }
    if places < -308 {
        return 0.0 * value;
    }
    let made = Number::exact(value).rescaled(-places, Rounding::HalfEven);
    made.to_float()
}

fn round<'a>(value: Value<'a>, places: i128) -> Outcome<Value<'a>> {
    if !(-400..=400).contains(&places) {
        return Err(Failure::data(format!(
            "round requires -400 to 400 places: {places}"
        )));
    }
    let places = places as i64;
    Ok(match value {
        Value::Float(value) => {
            let made = exact_round(value, places);
            if made.is_infinite() && value.is_finite() {
                return Err(Failure::data("A float result is out of range"));
            }
            Value::Float(made)
        }
        Value::Int(value) if places >= 0 => Value::Int(value),
        Value::Int(value) => {
            let made = Number::from(value).rounded(places).map_err(too_long)?;
            Value::Int(in_range(made.to_int().unwrap_or(i128::MAX))?)
        }
        Value::Decimal(value) => Value::Decimal(value.rounded(places).map_err(too_long)?),
        value => value,
    })
}

fn whole(value: Value<'_>, rounding: Rounding) -> Value<'_> {
    match value {
        Value::Decimal(value) => Value::Decimal(value.whole(rounding)),
        Value::Float(value) if value.is_finite() => {
            let made = match rounding {
                Rounding::Ceiling => value.ceil(),
                Rounding::Floor => value.floor(),
                _ => value.trunc(),
            };
            Value::Float(made + 0.0)
        }
        value => value,
    }
}

fn number(value: &Value) -> f64 {
    match value {
        Value::Int(value) => *value as f64,
        Value::Float(value) => *value,
        Value::Decimal(value) => value.to_float(),
        _ => f64::NAN,
    }
}

fn power(value: &Value, exponent: &Value) -> Outcome<f64> {
    let (a, b) = (number(value), number(exponent));
    let made = a.powf(b);
    if a.is_finite() && b.is_finite() && !made.is_finite() {
        return Err(Failure::data(format!(
            "power({}, {}) has no float result",
            shown(value),
            shown(exponent)
        )));
    }
    Ok(made)
}

fn text<'v>(value: &'v Value) -> &'v str {
    match value {
        Value::String(text) => text,
        _ => "",
    }
}

fn int(value: &Value) -> i128 {
    match value {
        Value::Int(value) => *value,
        _ => 0,
    }
}

fn place(text: &str, characters: i128) -> usize {
    let characters = usize::try_from(characters.max(0)).unwrap_or(usize::MAX);
    let mut places = text.char_indices().map(|(at, _)| at);
    places.nth(characters).unwrap_or(text.len())
}

fn substr<'a>(value: Value<'a>, start: i128, count: Option<i128>) -> Outcome<Value<'a>> {
    let Value::String(text) = value else {
        return Ok(value);
    };
    let begin = start - 1;
    let from = place(&text, begin);
    let to = match count {
        None => text.len(),
        Some(count) if count < 0 => {
            return Err(Failure::data(format!(
                "substr requires a length from 0: {count}"
            )));
        }
        Some(count) => place(&text, begin + count),
    };
    let made = text[from..to.max(from)].to_string();
    Ok(Value::String(Cow::Owned(made)))
}

fn date_trunc<'a>(unit: &str, value: Value<'a>) -> Outcome<Value<'a>> {
    let timed = matches!(value, Value::Timestamp(_));
    let allowed = if timed { &UNITS[..] } else { &UNITS[..4] };
    if !allowed.contains(&unit) {
        return Err(Failure::data(format!(
            "date_trunc requires one of {}: {}",
            allowed.join(", "),
            Value::String(unit.into()).repr()
        )));
    }
    let (days, time) = match value {
        Value::Timestamp(at) => (at.div_euclid(DAY) as i32, at.rem_euclid(DAY)),
        Value::Date(days) => (days, 0),
        value => return Ok(value),
    };
    let (year, month, _) = moment::civil(days);
    let first = |month| moment::date(year, month, 1).unwrap_or(days);
    let (days, time) = match unit {
        "hour" => (days, time - time % HOUR),
        "minute" => (days, time - time % MINUTE),
        "second" => (days, time - time % SECOND),
        "week" => (days - moment::weekday(days), 0),
        "month" => (first(month), 0),
        "year" => (first(1), 0),
        _ => (days, 0),
    };
    if !DATES.contains(&days) {
        let shown = match value {
            Value::Timestamp(at) => moment::timestamp_text(at - at.rem_euclid(DAY)),
            _ => match value {
                Value::Date(days) => moment::date_text(days),
                _ => String::new(),
            },
        };
        return Err(Failure::data(format!(
            "The week starts out of range: {shown}"
        )));
    }
    Ok(if timed {
        Value::Timestamp(i64::from(days) * DAY + time)
    } else {
        Value::Date(days)
    })
}

fn civil(value: &Value) -> (i64, i64, i64) {
    match value {
        Value::Date(days) => moment::civil(*days),
        Value::Timestamp(at) => moment::civil(at.div_euclid(DAY) as i32),
        _ => (0, 0, 0),
    }
}

fn clock(value: &Value) -> i64 {
    match value {
        Value::Time(time) => *time,
        Value::Timestamp(at) => at.rem_euclid(DAY),
        _ => 0,
    }
}

fn stripped<'a>(given: &[Value<'a>], left: bool, right: bool) -> Value<'a> {
    let characters = given.get(1).map_or(" ", |value| text(value));
    let one = |c: char| characters.contains(c);
    let mut kept = text(&given[0]);
    if left {
        kept = kept.trim_start_matches(one);
    }
    if right {
        kept = kept.trim_end_matches(one);
    }
    Value::String(Cow::Owned(kept.into()))
}

pub fn call<'a>(name: &str, mut given: Vec<Value<'a>>) -> Outcome<Value<'a>> {
    let owned = |text: String| Value::String(Cow::Owned(text));
    let integer = |value: i64| Value::Int(value.into());
    Ok(match name {
        "day" => integer(civil(&given[0]).2),
        "month" => integer(civil(&given[0]).1),
        "year" => integer(civil(&given[0]).0),
        "hour" => integer(clock(&given[0]) / HOUR),
        "minute" => integer(clock(&given[0]) / MINUTE % 60),
        "second" => integer(clock(&given[0]) / SECOND % 60),
        "length" => match &given[0] {
            Value::Bytes(bytes) => Value::Int(bytes.len() as i128),
            value => Value::Int(text(value).chars().count() as i128),
        },
        "instr" => {
            let (text, wanted) = (text(&given[0]), text(&given[1]));
            let found = text.find(wanted).map(|at| text[..at].chars().count() + 1);
            Value::Int(found.unwrap_or(0) as i128)
        }
        "lower" => owned(crate::text::lower(text(&given[0]))),
        "upper" => owned(crate::text::upper(text(&given[0]))),
        "ltrim" => stripped(&given, true, false),
        "rtrim" => stripped(&given, false, true),
        "trim" => stripped(&given, true, true),
        "replace" if text(&given[1]).is_empty() => given.swap_remove(0),
        "replace" => owned(text(&given[0]).replace(text(&given[1]), text(&given[2]))),
        "power" => Value::Float(power(&given[0], &given[1])?),
        "sqrt" => {
            let value = number(&given[0]);
            if value < 0.0 {
                return Err(Failure::data(format!(
                    "sqrt requires a number from 0: {}",
                    shown(&given[0])
                )));
            }
            Value::Float(value.sqrt())
        }
        "substr" => {
            let (start, count) = (int(&given[1]), given.get(2).map(int));
            substr(given.swap_remove(0), start, count)?
        }
        "date_trunc" => {
            let value = given.swap_remove(1);
            date_trunc(text(&given[0]), value)?
        }
        "round" => {
            let places = given.get(1).map_or(0, int);
            round(given.swap_remove(0), places)?
        }
        "ceil" => whole(given.swap_remove(0), Rounding::Ceiling),
        "floor" => whole(given.swap_remove(0), Rounding::Floor),
        "trunc" => whole(given.swap_remove(0), Rounding::Down),
        "abs" => match given.swap_remove(0) {
            Value::Int(value) => Value::Int(value.abs()),
            Value::Float(value) => Value::Float(value.abs()),
            Value::Decimal(value) => Value::Decimal(value.magnitude()),
            value => value,
        },
        "sign" => match given.swap_remove(0) {
            Value::Int(value) => Value::Int(value.signum()),
            Value::Float(value) if value.is_nan() => Value::Float(value),
            Value::Float(value) => {
                Value::Float(f64::from(i8::from(value > 0.0) - i8::from(value < 0.0)))
            }
            Value::Decimal(value) => Value::Decimal(value.sign()),
            value => value,
        },
        _ => return Err(Failure::data(format!("Unknown function: {name}"))),
    })
}
