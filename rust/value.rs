use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;
use std::ops::RangeInclusive;
use std::str::FromStr;

use torva_base::time;

use crate::number::{Number, Rounding};
use crate::{Error, Result, invalid, moment};

pub const MAX_PRECISION: u8 = 38;
pub const DATES: RangeInclusive<i32> = time::DATE_MIN as i32..=time::DATE_MAX as i32;
pub const DAY: i64 = 86_400_000_000;
pub const TIMESTAMPS: RangeInclusive<i64> = time::DATETIME_MIN..=time::DATETIME_MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Type {
    Bool,
    Int { bytes: u8, signed: bool },
    Float32,
    Float64,
    Decimal { precision: u8, scale: u8 },
    Date,
    Time,
    Timestamp,
    String,
    Bytes,
}

const NAMES: [(&str, Type); 16] = {
    const fn int(bytes: u8, signed: bool) -> Type {
        Type::Int { bytes, signed }
    }
    [
        ("bool", Type::Bool),
        ("int8", int(1, true)),
        ("uint8", int(1, false)),
        ("int16", int(2, true)),
        ("uint16", int(2, false)),
        ("int32", int(4, true)),
        ("uint32", int(4, false)),
        ("int64", int(8, true)),
        ("uint64", int(8, false)),
        ("float32", Type::Float32),
        ("float64", Type::Float64),
        ("date", Type::Date),
        ("time", Type::Time),
        ("timestamp", Type::Timestamp),
        ("string", Type::String),
        ("bytes", Type::Bytes),
    ]
};

impl Type {
    pub fn size(self) -> Option<usize> {
        match self {
            Type::Bool => Some(1),
            Type::Int { bytes, .. } => Some(bytes.into()),
            Type::Float32 | Type::Date => Some(4),
            Type::Float64 | Type::Time | Type::Timestamp => Some(8),
            Type::Decimal { .. } => Some(16),
            Type::String | Type::Bytes => None,
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, Type::Float32 | Type::Float64)
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Type::Decimal { precision, scale } = self {
            return write!(f, "decimal({precision},{scale})");
        }
        let name = NAMES.iter().find(|(_, ty)| ty == self);
        f.write_str(name.map_or("", |(name, _)| name))
    }
}

impl FromStr for Type {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        if let Some((_, ty)) = NAMES.iter().find(|(name, _)| *name == text) {
            return Ok(*ty);
        }
        decimal(text).ok_or_else(|| Error::Value(format!("Unsupported type: {text}")))
    }
}

fn decimal(text: &str) -> Option<Type> {
    let inner = text.strip_prefix("decimal(")?.strip_suffix(')')?;
    let (precision, scale) = inner.split_once(',')?;
    let number = |text: &str| {
        let plain = text.bytes().all(|b| b.is_ascii_digit());
        let number = text.parse::<u8>().ok()?;
        (plain && (text == "0" || !text.starts_with('0'))).then_some(number)
    };
    let (precision, scale) = (number(precision)?, number(scale)?);
    let valid = precision > 0 && scale <= precision && precision <= MAX_PRECISION;
    valid.then_some(Type::Decimal { precision, scale })
}

#[derive(Clone, PartialEq, Debug)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Int(i128),
    Float(f64),
    Decimal(Number),
    Date(i32),
    Time(i64),
    Timestamp(i64),
    String(Cow<'a, str>),
    Bytes(Cow<'a, [u8]>),
}

impl Value<'_> {
    pub fn into_owned(self) -> Value<'static> {
        match self {
            Value::Null => Value::Null,
            Value::Bool(value) => Value::Bool(value),
            Value::Int(value) => Value::Int(value),
            Value::Float(value) => Value::Float(value),
            Value::Decimal(value) => Value::Decimal(value),
            Value::Date(value) => Value::Date(value),
            Value::Time(value) => Value::Time(value),
            Value::Timestamp(value) => Value::Timestamp(value),
            Value::String(text) => Value::String(Cow::Owned(text.into_owned())),
            Value::Bytes(bytes) => Value::Bytes(Cow::Owned(bytes.into_owned())),
        }
    }
}

impl PartialOrd for Value<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Value::Null, Value::Null) => Some(Ordering::Equal),
            (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
            (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
            (Value::Float(a), Value::Float(b)) => a.partial_cmp(b),
            (Value::Decimal(a), Value::Decimal(b)) => Some(a.cmp(b)),
            (Value::Date(a), Value::Date(b)) => Some(a.cmp(b)),
            (Value::Time(a), Value::Time(b)) | (Value::Timestamp(a), Value::Timestamp(b)) => {
                Some(a.cmp(b))
            }
            (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
            (Value::Bytes(a), Value::Bytes(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

pub fn unscaled(name: &str, ty: Type, value: &Number, precision: u8, scale: u8) -> Result<i128> {
    if value.is_zero() {
        return Ok(0);
    }
    if value.adjusted() >= i64::from(precision) - i64::from(scale) {
        return invalid(format!("{name} is out of range for {ty}"));
    }
    let number = value.rescaled(-i64::from(scale), Rounding::Down);
    let digits = number
        .parts()
        .and_then(|(_, digits, _)| i128::try_from(digits).ok());
    match digits.filter(|_| number == *value) {
        Some(digits) if value.is_negative() => Ok(-digits),
        Some(digits) => Ok(digits),
        None => invalid(format!(
            "{name} has too many decimal places: {}",
            value.normal()
        )),
    }
}

pub fn scaled(name: &str, ty: Type, number: i128, precision: u8, scale: u8) -> Result<Number> {
    let size = number.unsigned_abs();
    if size >= 10_u128.pow(precision.into()) {
        return invalid(format!("Invalid {ty}: {name}"));
    }
    Ok(Number::new(number < 0, size, -i64::from(scale)))
}

fn moment_repr(days: i32, time: i64, zoned: bool) -> String {
    let (year, month, day) = moment::civil(days);
    let mut fields = vec![year, month, day];
    fields.extend(clock_fields(time));
    let zone = if zoned {
        ", tzinfo=datetime.timezone.utc"
    } else {
        ""
    };
    format!("datetime.datetime({}{zone})", joined(&fields))
}

fn clock_fields(time: i64) -> Vec<i64> {
    let parts = [
        time / moment::HOUR,
        time / moment::MINUTE % 60,
        time / moment::SECOND % 60,
        time % moment::SECOND,
    ];
    let kept = parts
        .iter()
        .rposition(|part| *part != 0)
        .map_or(2, |i| i.max(1) + 1);
    parts[..kept].to_vec()
}

fn joined(fields: &[i64]) -> String {
    fields
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

impl Value<'_> {
    pub fn borrow(&self) -> Value<'_> {
        match self {
            Value::Null => Value::Null,
            Value::Bool(value) => Value::Bool(*value),
            Value::Int(value) => Value::Int(*value),
            Value::Float(value) => Value::Float(*value),
            Value::Decimal(value) => Value::Decimal(value.clone()),
            Value::Date(value) => Value::Date(*value),
            Value::Time(value) => Value::Time(*value),
            Value::Timestamp(value) => Value::Timestamp(*value),
            Value::String(text) => Value::String(Cow::Borrowed(text)),
            Value::Bytes(bytes) => Value::Bytes(Cow::Borrowed(bytes)),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NoneType",
            Value::Bool(_) => "bool",
            Value::Int(_) => "int",
            Value::Float(_) => "float",
            Value::Decimal(_) => "Decimal",
            Value::String(_) => "str",
            Value::Bytes(_) => "bytes",
            Value::Date(_) => "date",
            Value::Time(_) => "time",
            Value::Timestamp(_) => "datetime",
        }
    }

    pub fn repr(&self) -> String {
        let mut text = String::new();
        match self {
            Value::Null => "None".into(),
            Value::Bool(true) => "True".into(),
            Value::Bool(false) => "False".into(),
            Value::Int(value) => value.to_string(),
            Value::Float(value) => torva_base::text::float_repr(*value),
            Value::Decimal(value) => format!("Decimal('{value}')"),
            Value::Date(days) => {
                let (year, month, day) = moment::civil(*days);
                format!("datetime.date({year}, {month}, {day})")
            }
            Value::Time(time) => format!("datetime.time({})", joined(&clock_fields(*time))),
            Value::Timestamp(time) => {
                moment_repr(time.div_euclid(DAY) as i32, time.rem_euclid(DAY), true)
            }
            Value::String(value) => {
                torva_base::text::str_repr(value, &mut text, usize::MAX);
                text
            }
            Value::Bytes(value) => {
                torva_base::text::bytes_repr(value, &mut text, usize::MAX);
                text
            }
        }
    }
}

pub fn shown_key(key: &[Value]) -> String {
    let parts: Vec<_> = key.iter().map(Value::repr).collect();
    match &parts[..] {
        [part] => format!("({part},)"),
        parts => format!("({})", parts.join(", ")),
    }
}
