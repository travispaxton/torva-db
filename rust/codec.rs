use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;

use crate::value::{DATES, DAY, TIMESTAMPS, Type, Value, scaled, unscaled};
use crate::{Error, Result, invalid};

const OFFSET: usize = 4;

#[derive(Clone, PartialEq, Debug)]
pub struct Field {
    pub id: u64,
    pub name: String,
    pub ty: Type,
    pub nullable: bool,
}

fn checked(fields: Vec<Field>) -> Result<Vec<Field>> {
    let ids: HashSet<_> = fields.iter().map(|f| f.id).collect();
    if ids.len() != fields.len() {
        return invalid("Duplicate field IDs");
    }
    let names: HashSet<_> = fields.iter().map(|f| &f.name).collect();
    if names.len() != fields.len() {
        return invalid("Duplicate field names");
    }
    Ok(fields)
}

fn offset(data: &[u8], at: usize) -> usize {
    u32::from_le_bytes(data[at..at + OFFSET].try_into().expect("4 bytes")) as usize
}

fn end(data: &[u8]) -> Result<[u8; OFFSET]> {
    match u32::try_from(data.len()) {
        Ok(end) => Ok(end.to_le_bytes()),
        Err(_) => invalid("A value is too large"),
    }
}

fn pack(field: &Field, value: &Value, to: &mut Vec<u8>) -> Result<()> {
    let name = &field.name;
    match (field.ty, value) {
        (Type::Bool, Value::Bool(value)) => to.push((*value).into()),
        (Type::Int { bytes, signed }, Value::Int(value)) => {
            let bits = u32::from(bytes) * 8;
            let (low, high) = if signed {
                (-(1_i128 << (bits - 1)), (1_i128 << (bits - 1)) - 1)
            } else {
                (0, (1_i128 << bits) - 1)
            };
            if !(low..=high).contains(value) {
                return invalid(format!("{name} is out of range for {}: {value}", field.ty));
            }
            to.extend(&value.to_le_bytes()[..bytes.into()]);
        }
        (Type::Float32, Value::Float(value)) => {
            let short = *value as f32;
            if short.is_infinite() && value.is_finite() {
                return invalid(format!("{name} is out of range for float32"));
            }
            to.extend(short.to_le_bytes());
        }
        (Type::Float64, Value::Float(value)) => to.extend(value.to_le_bytes()),
        (Type::Decimal { precision, scale }, Value::Decimal(value)) => {
            to.extend(unscaled(name, field.ty, value, precision, scale)?.to_le_bytes());
        }
        (Type::Date, Value::Date(days)) => to.extend(days.to_le_bytes()),
        (Type::Time, Value::Time(value)) | (Type::Timestamp, Value::Timestamp(value)) => {
            to.extend(value.to_le_bytes());
        }
        (Type::String, Value::String(value)) => to.extend(value.as_bytes()),
        (Type::Bytes, Value::Bytes(value)) => to.extend(&value[..]),
        _ => return Err(Error::Type(format!("{name} requires a {}", field.ty))),
    }
    Ok(())
}

fn unpack<'a>(field: &Field, data: &'a [u8]) -> Result<Value<'a>> {
    let wrong = || Error::Value(format!("Invalid {}: {}", field.ty, field.name));
    let long = || data.try_into().map(i64::from_le_bytes).map_err(|_| wrong());
    let short = || data.try_into().map_err(|_| wrong());
    Ok(match field.ty {
        Type::Bool => Value::Bool(data.iter().any(|b| *b != 0)),
        Type::Int { signed, .. } => {
            let negative = signed && data.last().is_some_and(|b| *b >= 0x80);
            let mut wide = if negative { [0xff; 16] } else { [0; 16] };
            wide[..data.len()].copy_from_slice(data);
            Value::Int(i128::from_le_bytes(wide))
        }
        Type::Float32 => Value::Float(f32::from_le_bytes(short()?).into()),
        Type::Float64 => Value::Float(f64::from_bits(long()? as u64)),
        Type::Decimal { precision, scale } => {
            let number = i128::from_le_bytes(data.try_into().map_err(|_| wrong())?);
            Value::Decimal(scaled(&field.name, field.ty, number, precision, scale)?)
        }
        Type::Date => {
            let days = i32::from_le_bytes(short()?);
            Value::Date(Some(days).filter(|d| DATES.contains(d)).ok_or_else(wrong)?)
        }
        Type::Time => {
            let time = Some(long()?).filter(|t| (0..DAY).contains(t));
            Value::Time(time.ok_or_else(wrong)?)
        }
        Type::Timestamp => {
            let time = Some(long()?).filter(|t| TIMESTAMPS.contains(t));
            Value::Timestamp(time.ok_or_else(wrong)?)
        }
        Type::String => match std::str::from_utf8(data) {
            Ok(text) => Value::String(Cow::Borrowed(text)),
            Err(e) => return invalid(format!("Invalid string: {}: {e}", field.name)),
        },
        Type::Bytes => Value::Bytes(Cow::Borrowed(data)),
    })
}

fn check_key(value: &Value) -> Result<()> {
    match value {
        Value::Null => invalid("Primary keys cannot be null"),
        Value::Float(value) if value.is_nan() => invalid("NaN keys are not supported"),
        _ => Ok(()),
    }
}

pub fn normal(field: &Field, value: &Value) -> Result<Value<'static>> {
    check_key(value)?;
    let mut data = Vec::new();
    pack(field, value, &mut data)?;
    Ok(unpack(field, &data)?.into_owned())
}

#[derive(Clone, Copy, Debug)]
enum Place {
    Fixed(usize),
    Variable(usize),
}

#[derive(Clone, Debug)]
pub struct RecordCodec {
    fields: Vec<Field>,
    places: Vec<Place>,
    nulls: bool,
    offsets: usize,
    variable: usize,
    start: usize,
}

impl RecordCodec {
    pub fn new(fields: Vec<Field>) -> Result<Self> {
        let fields = checked(fields)?;
        let nulls = fields.iter().any(|f| f.nullable);
        let mut offsets = if nulls { fields.len().div_ceil(8) } else { 0 };
        let mut variable = 0;
        let places = fields
            .iter()
            .map(|field| match field.ty.size() {
                Some(size) => {
                    offsets += size;
                    Place::Fixed(offsets - size)
                }
                None => {
                    variable += 1;
                    Place::Variable(variable - 1)
                }
            })
            .collect();
        Ok(RecordCodec {
            fields,
            places,
            nulls,
            offsets,
            variable,
            start: offsets + variable * OFFSET,
        })
    }

    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    pub fn encode(&self, values: &[Value]) -> Result<Vec<u8>> {
        if values.len() != self.fields.len() {
            return invalid("Record fields must match schema exactly");
        }
        let mut header = vec![0; self.start];
        let (mut data, mut packed) = (Vec::new(), Vec::new());
        for (i, ((field, place), value)) in
            self.fields.iter().zip(&self.places).zip(values).enumerate()
        {
            if *value == Value::Null {
                if !field.nullable {
                    return invalid(format!("{} cannot be null", field.name));
                }
                header[i / 8] |= 1 << (i % 8);
            } else if let Place::Fixed(at) = place {
                packed.clear();
                pack(field, value, &mut packed)?;
                header[*at..at + packed.len()].copy_from_slice(&packed);
            } else {
                pack(field, value, &mut data)?;
            }
            if let Place::Variable(n) = place {
                let at = self.offsets + n * OFFSET;
                header[at..at + OFFSET].copy_from_slice(&end(&data)?);
            }
        }
        header.append(&mut data);
        Ok(header)
    }

    pub fn get<'a>(&self, record: &'a [u8], i: usize) -> Result<Value<'a>> {
        let field = self.fields.get(i).ok_or(Error::Index(i))?;
        if record.len() < self.start {
            return invalid("Truncated record");
        }
        if self.nulls && record[i / 8] & (1 << (i % 8)) != 0 {
            if !field.nullable {
                return invalid("Invalid null bit");
            }
            return Ok(Value::Null);
        }
        match self.places[i] {
            Place::Fixed(at) => {
                let size = field.ty.size().unwrap_or_default();
                unpack(field, &record[at..at + size])
            }
            Place::Variable(n) => {
                let at = self.offsets + n * OFFSET;
                let start = if n > 0 {
                    offset(record, at - OFFSET)
                } else {
                    0
                };
                let data = record[self.start..].get(start..offset(record, at));
                unpack(
                    field,
                    data.ok_or_else(|| Error::Value("Invalid field offsets".into()))?,
                )
            }
        }
    }

    pub fn validate(&self, record: &[u8]) -> Result<()> {
        if record.len() < self.start {
            return invalid("Truncated record");
        }
        let (size, mut previous) = (record.len() - self.start, 0);
        for n in 0..self.variable {
            let end = offset(record, self.offsets + n * OFFSET);
            if !(previous..=size).contains(&end) {
                return invalid("Invalid record offsets");
            }
            previous = end;
        }
        if previous != size {
            return invalid("Unexpected trailing data");
        }
        (0..self.fields.len()).try_for_each(|i| self.get(record, i).map(|_| ()))
    }

    pub fn decode<'a>(&self, record: &'a [u8]) -> Result<Vec<Value<'a>>> {
        (0..self.fields.len())
            .map(|i| self.get(record, i))
            .collect()
    }
}

#[derive(Clone, Default, Debug)]
struct Column {
    offsets: Vec<u8>,
    data: Vec<u8>,
}

impl Column {
    fn push(&mut self, field: &Field, value: &Value) -> Result<()> {
        check_key(value)?;
        pack(field, value, &mut self.data)?;
        if field.ty.size().is_none() {
            self.offsets.extend(end(&self.data)?);
        }
        Ok(())
    }

    fn get(&self, field: &Field, index: usize) -> Result<Value<'_>> {
        let (start, end) = match field.ty.size() {
            Some(size) => (index * size, (index + 1) * size),
            None => {
                let at = index * OFFSET;
                let start = if index > 0 {
                    offset(&self.offsets, at - OFFSET)
                } else {
                    0
                };
                (start, offset(&self.offsets, at))
            }
        };
        match self.data.get(start..end) {
            Some(data) => unpack(field, data),
            None => invalid("Invalid key offsets"),
        }
    }

    fn read<'a>(field: &Field, count: usize, data: &'a [u8]) -> Result<(Self, &'a [u8])> {
        let truncated = || Error::Value("Truncated key column".into());
        let split = |data: &'a [u8], size: Option<usize>| {
            size.and_then(|size| data.split_at_checked(size))
                .ok_or_else(truncated)
        };
        if let Some(size) = field.ty.size() {
            let (data, rest) = split(data, count.checked_mul(size))?;
            let offsets = Vec::new();
            return Ok((
                Column {
                    offsets,
                    data: data.into(),
                },
                rest,
            ));
        }
        let (offsets, rest) = split(data, count.checked_mul(OFFSET))?;
        let size = if count > 0 {
            offset(offsets, offsets.len() - OFFSET)
        } else {
            0
        };
        let (data, rest) = split(rest, Some(size))?;
        let (offsets, data) = (offsets.into(), data.into());
        Ok((Column { offsets, data }, rest))
    }
}

pub type Key<'a> = Vec<Value<'a>>;

fn compare(a: &[Value], b: &[Value]) -> Option<Ordering> {
    let different = a.iter().zip(b).find(|(a, b)| a != b);
    different.map_or(Some(Ordering::Equal), |(a, b)| a.partial_cmp(b))
}

#[derive(Clone, Debug)]
pub struct KeyCodec {
    fields: Vec<Field>,
    count: usize,
    columns: Vec<Column>,
}

impl KeyCodec {
    fn empty(fields: Vec<Field>) -> Result<Self> {
        let fields = checked(fields)?;
        if fields.is_empty() || fields.iter().any(|f| f.nullable) {
            return invalid("Keys require at least one non-nullable field");
        }
        let columns = vec![Column::default(); fields.len()];
        Ok(KeyCodec {
            fields,
            count: 0,
            columns,
        })
    }

    fn push(&mut self, key: &[Value]) -> Result<()> {
        if key.len() != self.fields.len() {
            return invalid("Incorrect composite key arity");
        }
        for ((column, field), value) in self.columns.iter_mut().zip(&self.fields).zip(key) {
            column.push(field, value)?;
        }
        self.count += 1;
        Ok(())
    }

    pub fn new<'a>(fields: Vec<Field>, keys: impl IntoIterator<Item = Key<'a>>) -> Result<Self> {
        let mut codec = Self::empty(fields)?;
        for key in keys {
            codec.push(&key)?;
        }
        for i in 1..codec.count {
            if compare(&codec.get(i - 1)?, &codec.get(i)?) == Some(Ordering::Greater) {
                return invalid("Keys must be sorted");
            }
        }
        Ok(codec)
    }

    pub fn from_bytes(fields: Vec<Field>, count: usize, mut data: &[u8]) -> Result<Self> {
        let mut codec = Self::empty(fields)?;
        for (column, field) in codec.columns.iter_mut().zip(&codec.fields) {
            (*column, data) = Column::read(field, count, data)?;
        }
        if !data.is_empty() {
            return invalid("Unexpected trailing key data");
        }
        codec.count = count;
        Ok(codec)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let parts = self.columns.iter().flat_map(|c| [&c.offsets[..], &c.data]);
        parts.collect::<Vec<_>>().concat()
    }

    pub fn fields(&self) -> &[Field] {
        &self.fields
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn get(&self, index: usize) -> Result<Key<'_>> {
        if index >= self.count {
            return Err(Error::Index(index));
        }
        let columns = self.columns.iter().zip(&self.fields);
        columns.map(|(c, f)| c.get(f, index)).collect()
    }

    fn target(&self, key: &[Value]) -> Result<Self> {
        let mut target = Self::empty(self.fields.clone())?;
        target.push(key)?;
        Ok(target)
    }

    fn position(&self, target: &[Value]) -> Result<usize> {
        let (mut low, mut high) = (0, self.count);
        while low < high {
            let middle = low.midpoint(high);
            if compare(&self.get(middle)?, target) == Some(Ordering::Less) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    pub fn lower_bound(&self, key: &[Value]) -> Result<usize> {
        self.position(&self.target(key)?.get(0)?)
    }

    pub fn find(&self, key: &[Value]) -> Result<Option<usize>> {
        let target = self.target(key)?;
        let target = target.get(0)?;
        let index = self.position(&target)?;
        let found = index < self.count && self.get(index)? == target;
        Ok(found.then_some(index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(id: u64, ty: &str, nullable: bool) -> Field {
        Field {
            id,
            name: format!("f{id}"),
            ty: ty.parse().unwrap(),
            nullable,
        }
    }

    #[test]
    fn records() {
        let fields = vec![
            field(1, "uint8", false),
            field(2, "string", true),
            field(3, "decimal(5,2)", false),
            field(4, "bytes", false),
        ];
        let codec = RecordCodec::new(fields).unwrap();
        let values = [
            Value::Int(25),
            Value::Null,
            Value::Decimal("-1.5".parse().unwrap()),
            Value::Bytes(b"\0\xff".into()),
        ];
        let data = codec.encode(&values).unwrap();
        codec.validate(&data).unwrap();
        let found = codec.decode(&data).unwrap();
        assert_eq!(found[2], Value::Decimal("-1.50".parse().unwrap()));
        assert_eq!((&found[..2], &found[3]), (&values[..2], &values[3]));
        for size in 0..data.len() {
            assert!(codec.validate(&data[..size]).is_err());
        }
    }

    #[test]
    fn damaged_records_never_panic() {
        let types = ["string", "date", "bytes", "decimal(38,0)", "bool", "time"];
        let fields = (0..).zip(types).map(|(i, ty)| field(i, ty, i % 2 == 0));
        let codec = RecordCodec::new(fields.collect()).unwrap();
        let mut seed = 1_u64;
        for size in 0..4000 {
            let data: Vec<u8> = (0..size % 60)
                .map(|_| {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    if seed >> 40 & 3 == 0 {
                        (seed >> 56) as u8
                    } else {
                        0
                    }
                })
                .collect();
            let _ = codec.validate(&data);
            let _ = codec.decode(&data);
            let _ = KeyCodec::from_bytes(vec![field(1, "string", false)], size % 9, &data)
                .map(|keys| (0..keys.len()).filter(|i| keys.get(*i).is_ok()).count());
        }
    }

    #[test]
    fn keys() {
        let fields = || vec![field(1, "int32", false), field(2, "string", false)];
        let key = |n, text: &'static str| vec![Value::Int(n), Value::String(text.into())];
        let sorted = [key(-256, "b"), key(-1, ""), key(-1, "é"), key(256, "a")];
        let codec = KeyCodec::new(fields(), sorted.clone()).unwrap();
        let codec = KeyCodec::from_bytes(fields(), 4, &codec.to_bytes()).unwrap();
        for (i, key) in sorted.iter().enumerate() {
            assert_eq!(codec.get(i).unwrap(), *key);
            assert_eq!(codec.find(key).unwrap(), Some(i));
        }
        assert_eq!(codec.lower_bound(&key(-1, "z")).unwrap(), 2);
        assert_eq!(codec.find(&key(0, "")).unwrap(), None);
        assert!(KeyCodec::new(fields(), [key(1, ""), key(0, "")]).is_err());
    }
}
