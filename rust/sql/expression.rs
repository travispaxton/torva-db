use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use num_bigint::BigInt;

use super::functions::{self, NUMBERS, Returns, big_in_range, in_range, too_long};
use crate::codec::{Field, RecordCodec};
use crate::errors::{Failure, Outcome};
use crate::moment::{self, Read};
use crate::number::{Number, Rounding};
use crate::text::{Pattern, unmasked, words};
use crate::value::{self, DATES, DAY, TIMESTAMPS, Value};

pub type Datum = Value<'static>;
pub type Row = Arc<[Datum]>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Kind {
    Null,
    Bool,
    Integer,
    Decimal,
    Float,
    String,
    Bytes,
    Date,
    Time,
    Timestamp,
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Kind::Null => "null",
            Kind::Bool => "bool",
            Kind::Integer => "integer",
            Kind::Decimal => "decimal",
            Kind::Float => "float",
            Kind::String => "string",
            Kind::Bytes => "bytes",
            Kind::Date => "date",
            Kind::Time => "time",
            Kind::Timestamp => "timestamp",
        })
    }
}

impl From<value::Type> for Kind {
    fn from(ty: value::Type) -> Self {
        match ty {
            value::Type::Bool => Kind::Bool,
            value::Type::Int { .. } => Kind::Integer,
            value::Type::Float32 | value::Type::Float64 => Kind::Float,
            value::Type::Decimal { .. } => Kind::Decimal,
            value::Type::Date => Kind::Date,
            value::Type::Time => Kind::Time,
            value::Type::Timestamp => Kind::Timestamp,
            value::Type::String => Kind::String,
            value::Type::Bytes => Kind::Bytes,
        }
    }
}

impl Kind {
    pub fn of(value: &Value) -> Self {
        match value {
            Value::Null => Kind::Null,
            Value::Bool(_) => Kind::Bool,
            Value::Int(_) => Kind::Integer,
            Value::Float(_) => Kind::Float,
            Value::Decimal(_) => Kind::Decimal,
            Value::Date(_) => Kind::Date,
            Value::Time(_) => Kind::Time,
            Value::Timestamp(_) => Kind::Timestamp,
            Value::String(_) => Kind::String,
            Value::Bytes(_) => Kind::Bytes,
        }
    }

    pub fn is_number(self) -> bool {
        NUMBERS.contains(&self)
    }

    pub fn is_moment(self) -> bool {
        matches!(self, Kind::Date | Kind::Time | Kind::Timestamp)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Type {
    pub kind: Kind,
    pub mask: Arc<str>,
}

impl From<Kind> for Type {
    fn from(kind: Kind) -> Self {
        Type {
            kind,
            mask: "".into(),
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.kind.fmt(f)?;
        if self.mask.is_empty() {
            return Ok(());
        }
        write!(f, " with mask {}", self.mask)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Comparison {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

impl Comparison {
    pub fn read(text: &str) -> Option<Self> {
        Some(match text {
            "=" => Comparison::Equal,
            "<>" => Comparison::NotEqual,
            "<" => Comparison::Less,
            "<=" => Comparison::LessEqual,
            ">" => Comparison::Greater,
            ">=" => Comparison::GreaterEqual,
            _ => return None,
        })
    }

    pub fn text(self) -> &'static str {
        match self {
            Comparison::Equal => "=",
            Comparison::NotEqual => "<>",
            Comparison::Less => "<",
            Comparison::LessEqual => "<=",
            Comparison::Greater => ">",
            Comparison::GreaterEqual => ">=",
        }
    }

    pub fn flipped(self) -> Self {
        match self {
            Comparison::Less => Comparison::Greater,
            Comparison::LessEqual => Comparison::GreaterEqual,
            Comparison::Greater => Comparison::Less,
            Comparison::GreaterEqual => Comparison::LessEqual,
            same => same,
        }
    }

    fn holds(self, order: Ordering) -> bool {
        match self {
            Comparison::Equal => order.is_eq(),
            Comparison::NotEqual => order.is_ne(),
            Comparison::Less => order.is_lt(),
            Comparison::LessEqual => order.is_le(),
            Comparison::Greater => order.is_gt(),
            Comparison::GreaterEqual => order.is_ge(),
        }
    }
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Ignored<T>(pub T);

impl<T> PartialEq for Ignored<T> {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

#[derive(Clone, Debug)]
pub struct Constant(pub Datum);

impl PartialEq for Constant {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Value::Float(a), Value::Float(b)) => {
                a.is_nan() && b.is_nan() || a.to_bits() == b.to_bits()
            }
            (a, b) => a == b,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Node {
    Const(Constant, Ignored<bool>),
    Column {
        source: String,
        name: String,
        place: Ignored<(usize, usize)>,
    },
    Slot(usize, Ignored<String>),
    Not(Box<Expression>),
    Logic {
        or: bool,
        left: Box<Expression>,
        right: Box<Expression>,
    },
    Compare(Box<Test>),
    IsNull(Box<Expression>),
    In(Vec<Test>),
    Like {
        operand: Box<Expression>,
        pattern: Box<Expression>,
        caseless: bool,
        compiled: Ignored<Option<Arc<Pattern>>>,
    },
    Match {
        source: String,
        index: String,
        columns: Vec<String>,
        text: String,
        places: Ignored<(usize, Vec<usize>)>,
        words: Ignored<Vec<String>>,
    },
    Negate(Box<Expression>),
    Arithmetic {
        operator: char,
        left: Box<Expression>,
        right: Box<Expression>,
    },
    Concat(Box<Expression>, Box<Expression>),
    Case {
        branches: Vec<(Expression, Expression)>,
        otherwise: Box<Expression>,
    },
    Convert(Box<Expression>),
    Cast {
        operand: Box<Expression>,
        target: value::Type,
    },
    Function {
        name: &'static str,
        arguments: Vec<Expression>,
    },
    Aggregate {
        name: &'static str,
        argument: Option<Box<Expression>>,
        distinct: bool,
    },
}

#[derive(Clone, PartialEq, Debug)]
pub struct Test {
    pub operator: Comparison,
    pub left: Expression,
    pub right: Expression,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Expression {
    pub ty: Type,
    pub node: Node,
}

#[derive(Clone, Default, Debug)]
pub struct Env {
    pub rows: Vec<Option<Row>>,
    pub slots: Vec<Datum>,
}

#[derive(Debug)]
pub enum Refused {
    Invalid(String),
    Failed(Failure),
}

impl From<Failure> for Refused {
    fn from(e: Failure) -> Self {
        Refused::Failed(e)
    }
}

pub type Bound<T> = Result<T, Refused>;

pub fn invalid<T>(message: impl Into<String>) -> Bound<T> {
    Err(Refused::Invalid(message.into()))
}

fn float_order(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

fn int_float_order(a: i128, b: f64) -> Ordering {
    if b.is_nan() || b == f64::INFINITY {
        return Ordering::Less;
    }
    if b == f64::NEG_INFINITY {
        return Ordering::Greater;
    }
    Number::from(a).cmp(&Number::exact(b))
}

pub fn compared(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => float_order(*a, *b),
        (Value::Int(a), Value::Float(b)) => int_float_order(*a, *b),
        (Value::Float(a), Value::Int(b)) => int_float_order(*b, *a).reverse(),
        (Value::Int(a), Value::Decimal(b)) => Number::from(*a).cmp(b),
        (Value::Decimal(a), Value::Int(b)) => a.cmp(&Number::from(*b)),
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Less,
        (_, Value::Null) => Ordering::Greater,
        _ => a.partial_cmp(b).unwrap_or(Ordering::Equal),
    }
}

pub fn ordered(ty: &Type, a: &Value, b: &Value) -> Outcome<Ordering> {
    if ty.mask.is_empty() || a.is_null() || b.is_null() {
        return Ok(compared(a, b));
    }
    let number = |value: &Value| match value {
        Value::String(text) => Ok(unmasked("The value", &ty.mask, text)?),
        value => Err(Failure::Type(format!(
            "The value requires a string, not {}",
            Kind::of(value)
        ))),
    };
    Ok(number(a)?.cmp(&number(b)?))
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Distinct {
    Null,
    Bool(bool),
    Whole(i128),
    Number(bool, String, i64),
    Float(u64),
    NotANumber,
    Date(i32),
    Moment(i64),
    Text(String),
    Bytes(Vec<u8>),
}

pub fn distinct(ty: &Type, value: &Value) -> Outcome<Distinct> {
    Ok(match value {
        Value::Null => Distinct::Null,
        Value::Bool(value) => Distinct::Bool(*value),
        Value::Int(value) => {
            let (negative, digits, exponent) = Number::from(*value).key();
            if ty.kind == Kind::Integer {
                Distinct::Whole(*value)
            } else if ty.kind == Kind::Float && *value as f64 as i128 == *value {
                Distinct::Float((*value as f64 + 0.0).to_bits())
            } else {
                Distinct::Number(negative, digits, exponent)
            }
        }
        Value::Decimal(value) => {
            let (negative, digits, exponent) = value.key();
            Distinct::Number(negative, digits, exponent)
        }
        Value::Float(value) if value.is_nan() => Distinct::NotANumber,
        Value::Float(value) => Distinct::Float((value + 0.0).to_bits()),
        Value::Date(days) => Distinct::Date(*days),
        Value::Time(at) | Value::Timestamp(at) => Distinct::Moment(*at),
        Value::String(text) if ty.mask.is_empty() => Distinct::Text(text.to_string()),
        Value::String(text) => Distinct::Whole(unmasked("The value", &ty.mask, text)?),
        Value::Bytes(bytes) => Distinct::Bytes(bytes.to_vec()),
    })
}

pub fn shown(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Bytes(bytes) => format!("x'{}'", torva_base::text::hex(bytes)),
        Value::Int(value) => value.to_string(),
        Value::Float(value) => torva_base::text::float_repr(*value),
        Value::Decimal(value) => value.to_string(),
        value => format!("'{}'", as_text(value).replace('\'', "''")),
    }
}

fn as_text(value: &Value) -> String {
    match value {
        Value::Bool(value) => value.to_string(),
        Value::Int(value) => value.to_string(),
        Value::Float(value) => torva_base::text::float_repr(*value),
        Value::Decimal(value) => value.plain(),
        Value::Date(days) => moment::date_text(*days),
        Value::Time(time) => moment::time_text(*time),
        Value::Timestamp(at) => moment::timestamp_text(*at),
        Value::String(text) => text.to_string(),
        Value::Null | Value::Bytes(_) => String::new(),
    }
}

fn integers(operator: char, a: i128, b: i128) -> Outcome<i128> {
    let made = match operator {
        '+' => a.checked_add(b),
        '-' => a.checked_sub(b),
        '*' => a.checked_mul(b),
        '/' => a.checked_div(b),
        _ => a.checked_rem(b),
    };
    match made {
        Some(made) => in_range(made),
        None => big_in_range(&(BigInt::from(a) * BigInt::from(b))),
    }
}

fn decimals(operator: char, a: &Number, b: &Number) -> Outcome<Number> {
    let made = match operator {
        '+' => a.plus(b),
        '-' => a.minus(b),
        '*' => a.times(b),
        '/' => a.over(b),
        _ => a.remainder(b),
    };
    made.map_err(too_long)
}

fn floats(operator: char, a: f64, b: f64) -> f64 {
    match operator {
        '+' => a + b,
        '-' => a - b,
        '*' => a * b,
        '/' => a / b,
        _ => a % b,
    }
}

fn as_float(value: &Value) -> f64 {
    match value {
        Value::Int(value) => *value as f64,
        Value::Float(value) => *value,
        Value::Decimal(value) => value.to_float(),
        _ => f64::NAN,
    }
}

fn as_decimal(value: &Value) -> Number {
    match value {
        Value::Int(value) => Number::from(*value),
        Value::Decimal(value) => value.clone(),
        Value::Float(value) => Number::exact(*value),
        _ => Number::from(0),
    }
}

fn is_zero(value: &Value) -> bool {
    match value {
        Value::Int(value) => *value == 0,
        Value::Float(value) => *value == 0.0,
        Value::Decimal(value) => value.is_zero(),
        _ => false,
    }
}

fn is_true(value: &Value) -> bool {
    *value == Value::Bool(true)
}

impl Expression {
    pub fn new(kind: impl Into<Type>, node: Node) -> Self {
        Expression {
            ty: kind.into(),
            node,
        }
    }

    pub fn constant(value: Datum, literal: bool) -> Self {
        let ty = Kind::of(&value);
        Expression::typed(ty, value, literal)
    }

    pub fn typed(ty: impl Into<Type>, value: Datum, literal: bool) -> Self {
        Expression::new(ty, Node::Const(Constant(value), Ignored(literal)))
    }

    pub fn as_constant(&self) -> Option<&Datum> {
        match &self.node {
            Node::Const(Constant(value), _) => Some(value),
            _ => None,
        }
    }

    pub fn is_null_constant(&self) -> bool {
        self.as_constant().is_some_and(Value::is_null)
    }

    pub fn is_aggregate(&self) -> bool {
        matches!(self.node, Node::Aggregate { .. })
    }

    pub fn value<'a>(&'a self, env: &'a Env) -> Outcome<Value<'a>> {
        Ok(match &self.node {
            Node::Const(Constant(value), _) => value.borrow(),
            Node::Column {
                place: Ignored((row, column)),
                ..
            } => match &env.rows[*row] {
                Some(row) => row[*column].borrow(),
                None => Value::Null,
            },
            Node::Slot(index, _) => env.slots[*index].borrow(),
            Node::Not(operand) => match operand.value(env)? {
                Value::Bool(value) => Value::Bool(!value),
                _ => Value::Null,
            },
            Node::Logic { or, left, right } => {
                let left = left.value(env)?;
                if left == Value::Bool(*or) {
                    return Ok(left);
                }
                let right = right.value(env)?;
                if right == Value::Bool(*or) {
                    return Ok(right);
                }
                if left.is_null() || right.is_null() {
                    Value::Null
                } else {
                    Value::Bool(!or)
                }
            }
            Node::Compare(test) => test.value(env)?.map_or(Value::Null, Value::Bool),
            Node::IsNull(operand) => Value::Bool(operand.value(env)?.is_null()),
            Node::In(tests) => {
                let mut unknown = false;
                for test in tests {
                    match test.value(env)? {
                        Some(true) => return Ok(Value::Bool(true)),
                        Some(false) => {}
                        None => unknown = true,
                    }
                }
                if unknown {
                    Value::Null
                } else {
                    Value::Bool(false)
                }
            }
            Node::Like {
                operand,
                pattern,
                caseless,
                compiled,
            } => {
                let (value, pattern) = (operand.value(env)?, pattern.value(env)?);
                let (Value::String(value), Value::String(pattern)) = (value, pattern) else {
                    return Ok(Value::Null);
                };
                Value::Bool(match &compiled.0 {
                    Some(compiled) => compiled.matches(&value),
                    None => pattern_of(&pattern, *caseless)?.matches(&value),
                })
            }
            Node::Match {
                places: Ignored((row, columns)),
                words: Ignored(wanted),
                ..
            } => match &env.rows[*row] {
                None => Value::Null,
                Some(row) => {
                    let mut found = HashSet::new();
                    for column in columns {
                        if let Value::String(text) = &row[*column] {
                            found.extend(words(text));
                        }
                    }
                    Value::Bool(wanted.iter().all(|word| found.contains(word)))
                }
            },
            Node::Negate(operand) => match operand.value(env)? {
                Value::Int(value) => Value::Int(in_range(-value)?),
                Value::Float(value) => Value::Float(-value),
                Value::Decimal(value) => Value::Decimal(value.negated()),
                _ => Value::Null,
            },
            Node::Arithmetic {
                operator,
                left,
                right,
            } => {
                let (left, right) = (left.value(env)?, right.value(env)?);
                if left.is_null() || right.is_null() {
                    return Ok(Value::Null);
                }
                if matches!(operator, '/' | '%') && is_zero(&right) {
                    let message = format!("Division by zero: {}", self.show());
                    return Err(Failure::data(message));
                }
                match (self.ty.kind, &left, &right) {
                    (Kind::Integer, Value::Int(a), Value::Int(b)) => {
                        Value::Int(integers(*operator, *a, *b)?)
                    }
                    (Kind::Decimal, a, b) => {
                        Value::Decimal(decimals(*operator, &as_decimal(a), &as_decimal(b))?)
                    }
                    (_, a, b) => Value::Float(floats(*operator, as_float(a), as_float(b))),
                }
            }
            Node::Concat(left, right) => {
                let (left, right) = (left.value(env)?, right.value(env)?);
                let (Value::String(left), Value::String(right)) = (left, right) else {
                    return Ok(Value::Null);
                };
                Value::String(left + right)
            }
            Node::Case {
                branches,
                otherwise,
            } => {
                for (condition, result) in branches {
                    if is_true(&condition.value(env)?) {
                        return result.value(env);
                    }
                }
                otherwise.value(env)?
            }
            Node::Convert(operand) => {
                let value = operand.value(env)?;
                if value.is_null() {
                    Value::Null
                } else if self.ty.kind == Kind::Float {
                    Value::Float(as_float(&value))
                } else {
                    Value::Decimal(as_decimal(&value))
                }
            }
            Node::Cast { operand, target } => {
                let value = operand.value(env)?;
                if value.is_null() {
                    return Ok(Value::Null);
                }
                cast_value(value, *target)?
            }
            Node::Function { name, arguments } => self.called(name, arguments, env)?,
            Node::Aggregate { .. } => {
                return Err(Failure::data("An aggregate is not allowed here"));
            }
        })
    }

    fn called<'a>(
        &'a self,
        name: &str,
        arguments: &'a [Expression],
        env: &'a Env,
    ) -> Outcome<Value<'a>> {
        let values = arguments.iter().map(|argument| argument.value(env));
        let values = values.collect::<Outcome<Vec<_>>>()?;
        let picked = match name {
            "coalesce" => {
                let found = values.into_iter().find(|value| !value.is_null());
                return Ok(found.unwrap_or(Value::Null));
            }
            "greatest" => Ordering::Greater,
            "least" => Ordering::Less,
            _ if values.iter().any(Value::is_null) => return Ok(Value::Null),
            name => return functions::call(name, values),
        };
        let mut best = Value::Null;
        for value in values {
            if value.is_null() {
                continue;
            }
            if best.is_null() || ordered(&self.ty, &value, &best)? == picked {
                best = value;
            }
        }
        Ok(best)
    }

    pub fn holds(&self, env: &Env) -> Outcome<bool> {
        Ok(is_true(&self.value(env)?))
    }

    pub fn aggregated(&self, envs: &[Env]) -> Outcome<Datum> {
        let Node::Aggregate {
            name,
            argument,
            distinct: only_distinct,
        } = &self.node
        else {
            return Ok(Value::Null);
        };
        let Some(argument) = argument else {
            return Ok(Value::Int(envs.len() as i128));
        };
        let (mut values, mut seen) = (Vec::new(), HashSet::new());
        for env in envs {
            let value = argument.value(env)?;
            if value.is_null() || *only_distinct && !seen.insert(distinct(&argument.ty, &value)?) {
                continue;
            }
            values.push(value);
        }
        if *name == "count" {
            return Ok(Value::Int(values.len() as i128));
        }
        if values.is_empty() {
            return Ok(Value::Null);
        }
        if matches!(*name, "min" | "max") {
            let wanted = if *name == "min" {
                Ordering::Less
            } else {
                Ordering::Greater
            };
            let mut best = Value::Null;
            for value in values {
                if best.is_null() || ordered(&argument.ty, &value, &best)? == wanted {
                    best = value;
                }
            }
            return Ok(best.into_owned());
        }
        let count = values.len();
        let total = total(argument.ty.kind, &values)?;
        if *name == "sum" {
            return match total {
                Total::Whole(total) => Ok(Value::Int(big_in_range(&total)?)),
                Total::Decimal(total) => Ok(Value::Decimal(total)),
                Total::Float(total) => Ok(Value::Float(total)),
            };
        }
        let total = match total {
            Total::Float(total) => return Ok(Value::Float(total / count as f64)),
            Total::Whole(total) => Number::from(total),
            Total::Decimal(total) => total,
        };
        let average = decimals('/', &total, &Number::from(count as i128))?;
        Ok(Value::Decimal(average))
    }

    pub fn parts(&self) -> Vec<&Expression> {
        match &self.node {
            Node::Const(..) | Node::Column { .. } | Node::Slot(..) | Node::Match { .. } => vec![],
            Node::Not(e) | Node::IsNull(e) | Node::Negate(e) | Node::Convert(e) => vec![e],
            Node::Cast { operand, .. } => vec![operand],
            Node::Logic { left, right, .. }
            | Node::Arithmetic { left, right, .. }
            | Node::Concat(left, right) => vec![left, right],
            Node::Like {
                operand, pattern, ..
            } => vec![operand, pattern],
            Node::Compare(test) => vec![&test.left, &test.right],
            Node::In(tests) => tests.iter().flat_map(|t| [&t.left, &t.right]).collect(),
            Node::Case {
                branches,
                otherwise,
            } => {
                let inner = branches.iter().flat_map(|(when, then)| [when, then]);
                inner.chain([&**otherwise]).collect()
            }
            Node::Function { arguments, .. } => arguments.iter().collect(),
            Node::Aggregate { argument, .. } => argument.iter().map(|e| &**e).collect(),
        }
    }

    pub fn change<E>(
        &mut self,
        change: &mut dyn FnMut(&mut Expression) -> Result<(), E>,
    ) -> Result<(), E> {
        match &mut self.node {
            Node::Const(..) | Node::Column { .. } | Node::Slot(..) | Node::Match { .. } => Ok(()),
            Node::Not(e) | Node::IsNull(e) | Node::Negate(e) | Node::Convert(e) => change(e),
            Node::Cast { operand, .. } => change(operand),
            Node::Logic { left, right, .. }
            | Node::Arithmetic { left, right, .. }
            | Node::Concat(left, right) => {
                change(left)?;
                change(right)
            }
            Node::Like {
                operand, pattern, ..
            } => {
                change(operand)?;
                change(pattern)
            }
            Node::Compare(test) => {
                change(&mut test.left)?;
                change(&mut test.right)
            }
            Node::In(tests) => tests.iter_mut().try_for_each(|test| {
                change(&mut test.left)?;
                change(&mut test.right)
            }),
            Node::Case {
                branches,
                otherwise,
            } => {
                for (when, then) in branches {
                    change(when)?;
                    change(then)?;
                }
                change(otherwise)
            }
            Node::Function { arguments, .. } => arguments.iter_mut().try_for_each(change),
            Node::Aggregate { argument, .. } => match argument {
                Some(argument) => change(argument),
                None => Ok(()),
            },
        }
    }

    pub fn walk<'a>(&'a self, visit: &mut dyn FnMut(&'a Expression)) {
        visit(self);
        for part in self.parts() {
            part.walk(visit);
        }
    }

    pub fn any(&self, test: &dyn Fn(&Expression) -> bool) -> bool {
        test(self) || self.parts().into_iter().any(|part| part.any(test))
    }

    pub fn place(&mut self, find: &dyn Fn(&str, &str) -> (usize, usize)) {
        match &mut self.node {
            Node::Column {
                source,
                name,
                place,
            } => place.0 = find(source, name),
            Node::Match {
                source,
                columns,
                places,
                ..
            } => {
                let found: Vec<_> = columns.iter().map(|name| find(source, name)).collect();
                let row = found.first().map_or(0, |(row, _)| *row);
                places.0 = (row, found.iter().map(|(_, column)| *column).collect());
            }
            _ => {}
        }
        let done = self.change::<()>(&mut |part| {
            part.place(find);
            Ok(())
        });
        done.unwrap_or(());
    }

    pub fn is_safe(&self) -> bool {
        let safe = |part: &Expression| match &part.node {
            Node::Like { pattern, .. } => pattern.as_constant().is_some(),
            Node::Function { name, .. } => {
                functions::signature(name).is_none_or(|signature| !signature.can_fail)
            }
            Node::Negate(_)
            | Node::Arithmetic { .. }
            | Node::Cast { .. }
            | Node::Aggregate { .. } => false,
            _ => true,
        };
        !self.any(&|part| !safe(part))
    }

    pub fn conjuncts(self) -> Vec<Expression> {
        match self.node {
            Node::Logic {
                or: false,
                left,
                right,
            } => {
                let mut found = left.conjuncts();
                found.extend(right.conjuncts());
                found
            }
            _ => vec![self],
        }
    }

    pub fn folded(self) -> Self {
        let inner = self.parts();
        let constant = !inner.is_empty() && inner.iter().all(|e| e.as_constant().is_some());
        if !constant || matches!(self.node, Node::Aggregate { .. } | Node::In(_)) {
            return self;
        }
        match self.value(&Env::default()).map(Value::into_owned) {
            Ok(value) => Expression::typed(self.ty.clone(), value, false),
            Err(_) => self,
        }
    }

    fn inner(&self) -> String {
        let simple = matches!(
            self.node,
            Node::Const(..)
                | Node::Column { .. }
                | Node::Slot(..)
                | Node::Match { .. }
                | Node::Case { .. }
                | Node::Cast { .. }
                | Node::Function { .. }
                | Node::Aggregate { .. }
        );
        if simple {
            self.show()
        } else {
            format!("({})", self.show())
        }
    }

    pub fn show(&self) -> String {
        let listed = |parts: &mut dyn Iterator<Item = &Expression>| {
            parts.map(Expression::show).collect::<Vec<_>>().join(", ")
        };
        match &self.node {
            Node::Const(Constant(value), _) => shown(value),
            Node::Column { source, name, .. } if source.is_empty() => name.clone(),
            Node::Column { source, name, .. } => format!("{source}.{name}"),
            Node::Slot(_, Ignored(shown)) => shown.clone(),
            Node::Not(operand) => format!("not {}", operand.inner()),
            Node::Logic { or, left, right } => {
                let word = if *or { "or" } else { "and" };
                format!("{} {word} {}", left.inner(), right.inner())
            }
            Node::Compare(test) => format!(
                "{} {} {}",
                test.left.inner(),
                test.operator.text(),
                test.right.inner()
            ),
            Node::IsNull(operand) => format!("{} is null", operand.inner()),
            Node::In(tests) => format!(
                "{} in ({})",
                tests[0].left.inner(),
                listed(&mut tests.iter().map(|test| &test.right))
            ),
            Node::Like {
                operand,
                pattern,
                caseless,
                ..
            } => {
                let word = if *caseless { "ilike" } else { "like" };
                format!("{} {word} {}", operand.inner(), pattern.inner())
            }
            Node::Match {
                source,
                index,
                text,
                ..
            } => {
                let text = Value::String(text.as_str().into()).repr();
                format!("match({source}.{index}, {text})")
            }
            Node::Negate(operand) => format!("-{}", operand.inner()),
            Node::Arithmetic {
                operator,
                left,
                right,
            } => format!("{} {operator} {}", left.inner(), right.inner()),
            Node::Concat(left, right) => format!("{} || {}", left.inner(), right.inner()),
            Node::Case {
                branches,
                otherwise,
            } => {
                let branches = branches
                    .iter()
                    .map(|(when, then)| format!("when {} then {}", when.show(), then.show()));
                let branches: Vec<_> = branches.collect();
                format!("case {} else {} end", branches.join(" "), otherwise.show())
            }
            Node::Convert(operand) => operand.show(),
            Node::Cast { operand, target } => format!("cast({} as {target})", operand.show()),
            Node::Function { name, arguments } => {
                format!("{name}({})", listed(&mut arguments.iter()))
            }
            Node::Aggregate {
                name,
                argument,
                distinct,
            } => {
                let argument = argument.as_ref().map_or("*".into(), |e| e.show());
                let distinct = if *distinct { "distinct " } else { "" };
                format!("{name}({distinct}{argument})")
            }
        }
    }
}

impl Test {
    pub fn value(&self, env: &Env) -> Outcome<Option<bool>> {
        let (left, right) = (self.left.value(env)?, self.right.value(env)?);
        if left.is_null() || right.is_null() {
            return Ok(None);
        }
        let order = if self.right.ty.kind == Kind::Float {
            compared(&left, &right)
        } else {
            ordered(&self.left.ty, &left, &right)?
        };
        Ok(Some(self.operator.holds(order)))
    }
}

enum Total {
    Whole(BigInt),
    Decimal(Number),
    Float(f64),
}

fn total(kind: Kind, values: &[Value]) -> Outcome<Total> {
    match kind {
        Kind::Integer => {
            let numbers = values.iter().map(|value| match value {
                Value::Int(value) => BigInt::from(*value),
                _ => BigInt::ZERO,
            });
            Ok(Total::Whole(numbers.sum()))
        }
        Kind::Decimal => {
            let mut total = Number::from(0);
            for value in values {
                total = decimals('+', &total, &as_decimal(value))?;
            }
            Ok(Total::Decimal(total))
        }
        _ => {
            let values: Vec<_> = values.iter().map(as_float).collect();
            exact_sum(&values).map(Total::Float)
        }
    }
}

fn exact_sum(values: &[f64]) -> Outcome<f64> {
    if values.iter().any(|value| !value.is_finite()) {
        return Ok(values.iter().filter(|value| !value.is_finite()).sum());
    }
    const LOWEST: i32 = 1074;
    let mut total = BigInt::ZERO;
    for value in values {
        let bits = value.to_bits();
        let power = (bits >> 52 & 0x7ff) as i32;
        let fraction = (bits & ((1 << 52) - 1)) as i64;
        let (digits, power) = match power {
            0 => (fraction, 0),
            power => (fraction | 1 << 52, power - 1),
        };
        let part = BigInt::from(digits) << power;
        if value.is_sign_negative() {
            total -= part;
        } else {
            total += part;
        }
    }
    if total == BigInt::ZERO {
        return Ok(0.0);
    }
    let bits = total.bits();
    let extra = bits.saturating_sub(54);
    let sticky = extra > 0 && total.magnitude().trailing_zeros().unwrap_or(0) < extra;
    let top: BigInt = &total >> extra;
    let mut top = i64::try_from(top.magnitude().clone()).unwrap_or(i64::MAX);
    if total.sign() == num_bigint::Sign::Minus && sticky {
        top -= 1;
    }
    let rest = extra as i32 - LOWEST;
    let odd = top % 2 == 1;
    let mut half = top;
    let mut power = rest;
    if bits > 53 {
        half = top / 2;
        power = rest + if extra > 0 || bits == 54 { 1 } else { 0 };
        if odd && (sticky || half % 2 == 1) {
            half += 1;
        }
    }
    let made = scaled_float(half, power);
    if made.is_infinite() {
        return Err(Failure::data("A float result is out of range"));
    }
    Ok(if total.sign() == num_bigint::Sign::Minus {
        -made
    } else {
        made
    })
}

fn scaled_float(digits: i64, mut power: i32) -> f64 {
    let mut made = digits as f64;
    while power > 1000 {
        made *= 2_f64.powi(1000);
        power -= 1000;
    }
    while power < -1000 {
        made *= 2_f64.powi(-1000);
        power += 1000;
    }
    made * 2_f64.powi(power)
}

pub fn pattern_of(pattern: &str, caseless: bool) -> Outcome<Pattern> {
    let shown = || Value::String(pattern.into()).repr();
    Pattern::like(pattern, caseless).map_err(|e| Failure::data(format!("{e}: {}", shown())))
}

pub fn read_moment(text: &str, kind: Kind) -> crate::Result<Datum> {
    let wrong = || {
        let shown = Value::String(text.into()).repr();
        crate::invalid(format!("Not a valid {kind}: {shown}"))
    };
    match kind {
        Kind::Date => match moment::read_date(text) {
            Some(days) => Ok(Value::Date(days)),
            None => wrong(),
        },
        Kind::Time => match moment::read_time(text) {
            Some((time, false)) => Ok(Value::Time(time)),
            Some((_, true)) => crate::invalid("A time cannot have a time zone"),
            None => wrong(),
        },
        _ => match moment::read_timestamp(text) {
            Some(Read::Aware(at)) if TIMESTAMPS.contains(&at) => Ok(Value::Timestamp(at)),
            Some(Read::Aware(_)) => {
                crate::invalid(format!("The timestamp is out of range: {text}"))
            }
            Some(Read::Naive(at)) => crate::invalid(format!(
                "A timestamp requires a time zone, such as {}",
                moment::timestamp_text(at)
            )),
            None => wrong(),
        },
    }
}

fn read_text(text: &str, kind: Kind) -> crate::Result<Datum> {
    if kind.is_moment() {
        return read_moment(text, kind);
    }
    let wrong = || crate::invalid(format!("Not a valid {kind}"));
    if !text.is_ascii() || text.contains('_') {
        return wrong();
    }
    let lower = text.to_ascii_lowercase();
    let unsigned = lower.strip_prefix(['+', '-']).unwrap_or(&lower);
    let digits = !unsigned.is_empty() && unsigned.bytes().all(|b| b.is_ascii_digit());
    match kind {
        Kind::Integer if digits => match text.parse() {
            Ok(value) => Ok(Value::Int(value)),
            Err(_) => crate::invalid("The value is out of range"),
        },
        Kind::Decimal => match text.parse() {
            Ok(value) => Ok(Value::Decimal(value)),
            Err(()) if matches!(unsigned, "nan" | "snan" | "inf" | "infinity") => {
                crate::invalid("The value requires a finite number")
            }
            Err(()) => wrong(),
        },
        Kind::Float => match (unsigned, text.parse()) {
            (_, Ok(value)) => Ok(Value::Float(value)),
            _ => wrong(),
        },
        Kind::Bool if lower == "true" => Ok(Value::Bool(true)),
        Kind::Bool if lower == "false" => Ok(Value::Bool(false)),
        _ => wrong(),
    }
}

fn converted<'a>(value: Value<'a>, kind: Kind) -> crate::Result<Value<'a>> {
    let given = Kind::of(&value);
    if given == kind {
        return Ok(value);
    }
    if kind == Kind::String {
        return Ok(Value::String(Cow::Owned(as_text(&value))));
    }
    Ok(match (value, kind) {
        (Value::String(text), kind) => {
            read_text(text.trim_matches(torva_base::text::is_space), kind)?
        }
        (value @ (Value::Decimal(_) | Value::Float(_)), Kind::Integer) => {
            let finite = !matches!(value, Value::Float(value) if !value.is_finite());
            let exact = as_decimal(&value);
            let largest = Number::from(functions::LARGEST);
            if !finite || exact.clone().magnitude() > largest {
                return crate::invalid("The value is out of range");
            }
            let whole = exact.whole(Rounding::Down);
            if whole.cmp(&exact).is_ne() {
                return crate::invalid("The value is not whole; use round first");
            }
            Value::Int(whole.to_int().unwrap_or_default())
        }
        (Value::Bool(value), Kind::Integer) => Value::Int(value.into()),
        (Value::Int(value), Kind::Decimal) => Value::Decimal(Number::from(value)),
        (Value::Float(value), Kind::Decimal) => match torva_base::text::float_repr(value).parse() {
            Ok(value) => Value::Decimal(value),
            Err(()) => return crate::invalid("The value requires a finite number"),
        },
        (value, Kind::Float) => Value::Float(as_float(&value)),
        (Value::Int(value), Kind::Bool) => match value {
            0 | 1 => Value::Bool(value == 1),
            _ => return crate::invalid("Only 0 and 1 are bools"),
        },
        (Value::Timestamp(at), Kind::Date) => Value::Date(at.div_euclid(DAY) as i32),
        (Value::Timestamp(at), Kind::Time) => Value::Time(at.rem_euclid(DAY)),
        (Value::Date(days), Kind::Timestamp) if DATES.contains(&days) => {
            Value::Timestamp(i64::from(days) * DAY)
        }
        (value, _) => value,
    })
}

pub fn stored(field: &Field, value: Value) -> crate::Result<Datum> {
    let codec = RecordCodec::new(vec![field.clone()])?;
    let record = codec.encode(&[accepted(field, value)?])?;
    Ok(codec.get(&record, 0)?.into_owned())
}

pub fn accepted<'a>(field: &Field, value: Value<'a>) -> crate::Result<Value<'a>> {
    let name = &field.name;
    Ok(match (field.ty, value) {
        (value::Type::Float32 | value::Type::Float64, Value::Int(value)) => {
            let float = value as f64;
            let kept = if field.ty == value::Type::Float32 {
                f64::from(float as f32)
            } else {
                float
            };
            if !kept.is_finite() || Number::exact(kept).cmp(&Number::from(value)).is_ne() {
                let sign = if value < 0 { "-" } else { "" };
                let size = value.unsigned_abs();
                return crate::invalid(format!("{name} cannot hold {sign}{size:#x} exactly"));
            }
            Value::Float(kept)
        }
        (value::Type::Decimal { .. }, Value::Int(value)) => Value::Decimal(Number::from(value)),
        (_, value) => value,
    })
}

pub fn cast_value<'a>(value: Value<'a>, target: value::Type) -> Outcome<Value<'a>> {
    let before = shown(&value);
    let kind = Kind::from(target);
    let made = converted(value, kind).and_then(|value| {
        if matches!(kind, Kind::String | Kind::Bytes) {
            return Ok(value);
        }
        let field = Field {
            id: 0,
            name: "The value".into(),
            ty: target,
            nullable: false,
        };
        stored(&field, value)
    });
    made.map_err(|e| Failure::data(format!("Cannot cast {before} to {target}: {e}")))
}

pub fn adapted(expression: Expression, ty: &Type) -> Bound<Expression> {
    let Node::Const(Constant(value), Ignored(literal)) = &expression.node else {
        return Ok(expression);
    };
    match value {
        Value::String(text) => {
            if !ty.mask.is_empty() && expression.ty.mask.is_empty() {
                let known = unmasked("The value", &ty.mask, text);
                known.map_err(|e| Failure::data(e.to_string()))?;
                let node = expression.node;
                return Ok(Expression::new(ty.clone(), node));
            }
            if *literal && ty.kind.is_moment() {
                let read = read_moment(text, ty.kind);
                let value = read.map_err(|e| Failure::data(e.to_string()))?;
                return Ok(Expression::typed(ty.clone(), value, false));
            }
        }
        Value::Decimal(value) if *literal && ty.kind == Kind::Float => {
            let value = Value::Float(value.to_float());
            return Ok(Expression::typed(Kind::Float, value, true));
        }
        _ => {}
    }
    Ok(expression)
}

fn numeric(what: &str, types: &[&Type]) -> Bound<Type> {
    let mut kinds: Vec<_> = types.iter().map(|ty| ty.kind).collect();
    kinds.retain(|kind| *kind != Kind::Null);
    if kinds.iter().any(|kind| !kind.is_number()) {
        let mut names: Vec<_> = kinds.iter().map(Kind::to_string).collect();
        names.sort();
        names.dedup();
        let names = names.join(" and ");
        return invalid(format!("{what} requires numbers, not {names}"));
    }
    if kinds.contains(&Kind::Float) && kinds.contains(&Kind::Decimal) {
        let message = format!("{what} mixes float and decimal; CAST one of them");
        return invalid(message);
    }
    Ok(kinds.into_iter().max().unwrap_or(Kind::Null).into())
}

pub fn compare(operator: Comparison, left: Expression, right: Expression) -> Bound<Test> {
    let (left_type, right_type) = (left.ty.clone(), right.ty.clone());
    let (left, right) = (adapted(left, &right_type)?, adapted(right, &left_type)?);
    let (a, b) = (&left.ty, &right.ty);
    if a.kind != Kind::Null && b.kind != Kind::Null {
        if a.kind.is_number() && b.kind.is_number() {
            numeric(&format!("The {} comparison", operator.text()), &[a, b])?;
        } else if a != b {
            return invalid(format!("Cannot compare {a} with {b}; CAST one of them"));
        }
    }
    Ok(Test {
        operator,
        left,
        right,
    })
}

pub fn condition(what: &str, expression: Expression) -> Bound<Expression> {
    match expression.ty.kind {
        Kind::Bool | Kind::Null => Ok(expression),
        _ => invalid(format!("{what} requires a bool, not {}", expression.ty)),
    }
}

pub fn logic(or: bool, left: Expression, right: Expression) -> Bound<Expression> {
    let name = if or { "OR" } else { "AND" };
    let (left, right) = (condition(name, left)?, condition(name, right)?);
    let (left, right) = (Box::new(left), Box::new(right));
    Ok(Expression::new(Kind::Bool, Node::Logic { or, left, right }))
}

pub fn like(operand: Expression, pattern: Expression, caseless: bool) -> Bound<Expression> {
    for part in [&operand, &pattern] {
        if !matches!(part.ty.kind, Kind::String | Kind::Null) {
            let word = if caseless { "ILIKE" } else { "LIKE" };
            return invalid(format!("{word} requires strings, not {}", part.ty));
        }
    }
    let mut compiled = None;
    if let Some(Value::String(text)) = pattern.as_constant() {
        let made = pattern_of(text, caseless).map_err(|e| Refused::Invalid(e.to_string()))?;
        compiled = Some(Arc::new(made));
    }
    let node = Node::Like {
        operand: Box::new(operand),
        pattern: Box::new(pattern),
        caseless,
        compiled: Ignored(compiled),
    };
    Ok(Expression::new(Kind::Bool, node))
}

pub fn negate(operand: Expression) -> Bound<Expression> {
    let ty = numeric("-", &[&operand.ty])?;
    if let Node::Const(Constant(value), Ignored(true)) = &operand.node {
        let negated = match value {
            Value::Int(value) => Some(Value::Int(in_range(-value)?)),
            Value::Float(value) => Some(Value::Float(-value)),
            Value::Decimal(value) => Some(Value::Decimal(value.clone().negated())),
            _ => None,
        };
        if let Some(value) = negated {
            return Ok(Expression::constant(value, true));
        }
    }
    Ok(Expression::new(ty, Node::Negate(Box::new(operand))))
}

pub fn arithmetic(operator: &str, left: Expression, right: Expression) -> Bound<Expression> {
    let boxed = |a, b| (Box::new(a), Box::new(b));
    if operator == "||" {
        for part in [&left, &right] {
            if !matches!(part.ty.kind, Kind::String | Kind::Null) {
                return invalid(format!("|| requires strings, not {}; CAST it", part.ty));
            }
        }
        let (left, right) = boxed(left, right);
        return Ok(Expression::new(Kind::String, Node::Concat(left, right)));
    }
    let (left_type, right_type) = (left.ty.clone(), right.ty.clone());
    let (left, right) = (adapted(left, &right_type)?, adapted(right, &left_type)?);
    let ty = numeric(operator, &[&left.ty, &right.ty])?;
    let (left, right) = boxed(left, right);
    let node = Node::Arithmetic {
        operator: operator.chars().next().unwrap_or('+'),
        left,
        right,
    };
    Ok(Expression::new(ty, node))
}

pub fn unified(what: &str, given: Vec<Expression>) -> Bound<(Type, Vec<Expression>)> {
    let mut expressions = given;
    let types: Vec<_> = expressions.iter().map(|e| e.ty.clone()).collect();
    for ty in &types {
        if ty.kind == Kind::Float || ty.kind.is_moment() {
            let adapt = expressions.into_iter().map(|e| adapted(e, ty));
            expressions = adapt.collect::<Bound<_>>()?;
        }
    }
    let mut types: Vec<_> = expressions.iter().map(|e| e.ty.clone()).collect();
    types.retain(|ty| ty.kind != Kind::Null);
    types.sort();
    types.dedup();
    if types.len() <= 1 {
        let ty = types.pop().unwrap_or_else(|| Kind::Null.into());
        return Ok((ty, expressions));
    }
    if types.iter().all(|ty| ty.kind == Kind::String) {
        return Ok((Kind::String.into(), expressions));
    }
    if !types.iter().all(|ty| ty.kind.is_number()) {
        let mut names: Vec<_> = types.iter().map(|ty| ty.kind.to_string()).collect();
        names.sort();
        names.dedup();
        return invalid(format!("{what} mixes {}; CAST them", names.join(" and ")));
    }
    let ty = numeric(what, &types.iter().collect::<Vec<_>>())?;
    let convert = |e: Expression| {
        if e.ty == ty || e.ty.kind == Kind::Null {
            e
        } else {
            Expression::new(ty.clone(), Node::Convert(Box::new(e))).folded()
        }
    };
    let expressions = expressions.into_iter().map(convert).collect();
    Ok((ty, expressions))
}

pub fn cast(operand: Expression, target: &str) -> Bound<Expression> {
    let target: value::Type = match target.parse() {
        Ok(target) => target,
        Err(e) => return invalid(format!("{e}")),
    };
    let (given, kind) = (operand.ty.kind, Kind::from(target));
    let allowed = given == Kind::Null
        || given == kind
        || match kind {
            Kind::String => given.is_number() || given == Kind::Bool || given.is_moment(),
            Kind::Integer => given.is_number() || matches!(given, Kind::String | Kind::Bool),
            Kind::Decimal | Kind::Float => given.is_number() || given == Kind::String,
            Kind::Bool => matches!(given, Kind::Integer | Kind::String),
            Kind::Date | Kind::Time => matches!(given, Kind::String | Kind::Timestamp),
            Kind::Timestamp => matches!(given, Kind::String | Kind::Date),
            Kind::Bytes | Kind::Null => false,
        };
    if !allowed {
        return invalid(format!("Cannot cast {} to {target}", operand.ty));
    }
    let operand = Box::new(operand);
    Ok(Expression::new(kind, Node::Cast { operand, target }))
}

pub fn function(name: &str, mut arguments: Vec<Expression>) -> Bound<Expression> {
    let name = functions::known_as(name);
    if let Some(name) = ["coalesce", "greatest", "least"]
        .iter()
        .find(|n| **n == name)
    {
        if arguments.is_empty() {
            return invalid(format!("{name} requires an argument"));
        }
        let (ty, arguments) = unified(name, arguments)?;
        return Ok(Expression::new(ty, Node::Function { name, arguments }));
    }
    if matches!(name, "mod" | "nullif") {
        let (Some(right), Some(left), None) = (arguments.pop(), arguments.pop(), arguments.pop())
        else {
            return invalid(format!("{name} requires 2 arguments"));
        };
        if name == "mod" {
            return arithmetic("%", left, right);
        }
        let ty = left.ty.clone();
        let same = compare(Comparison::Equal, left.clone(), right)?;
        let same = Expression::new(Kind::Bool, Node::Compare(Box::new(same)));
        let null = Expression::typed(ty.clone(), Value::Null, false);
        let node = Node::Case {
            branches: vec![(same, null)],
            otherwise: Box::new(left),
        };
        return Ok(Expression::new(ty, node));
    }
    let Some(signature) = functions::signature(name) else {
        return invalid(format!("Unknown function: {name}"));
    };
    let (least, most) = (signature.least, signature.accepts.len());
    if !(least..=most).contains(&arguments.len()) {
        let counts = if least == most {
            least.to_string()
        } else {
            format!("{least} to {most}")
        };
        return invalid(format!("{name} requires {counts} arguments"));
    }
    for (argument, accepted) in arguments.iter().zip(signature.accepts) {
        let kind = argument.ty.kind;
        if kind != Kind::Null && !accepted.contains(&kind) {
            let wanted: Vec<_> = accepted.iter().map(Kind::to_string).collect();
            let wanted = wanted.join(" or ");
            return invalid(format!("{name} requires {wanted}, not {}", argument.ty));
        }
    }
    let ty = match signature.returns {
        Returns::Kind(kind) => kind.into(),
        Returns::Argument(i) => arguments[i].ty.clone(),
    };
    let name = signature.name;
    Ok(Expression::new(ty, Node::Function { name, arguments }))
}

pub const AGGREGATES: [&str; 5] = ["count", "sum", "avg", "min", "max"];

pub fn aggregate(name: &str, argument: Option<Expression>, distinct: bool) -> Bound<Expression> {
    let known = AGGREGATES.iter().find(|known| **known == name);
    let name = known.copied().unwrap_or("count");
    let ty = match (name, &argument) {
        ("count", _) => Kind::Integer.into(),
        (_, None) => {
            return invalid(format!("{name} requires a column or an expression"));
        }
        ("min" | "max", Some(argument)) => argument.ty.clone(),
        (_, Some(argument)) => {
            let ty = numeric(name, &[&argument.ty])?;
            if name == "avg" && ty.kind == Kind::Integer {
                Kind::Decimal.into()
            } else {
                ty
            }
        }
    };
    let node = Node::Aggregate {
        name,
        argument: argument.map(Box::new),
        distinct,
    };
    Ok(Expression::new(ty, node))
}
