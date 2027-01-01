use std::fmt;
use std::sync::{Arc, LazyLock};

use serde_json::{Value as Json, json};

use super::check::Signature;
use super::run::{Hosted, parse, plain_text};
use super::wit::kebab;
use super::{SERVICE, text_kind};
use crate::sql::expression::Datum;
use crate::value::{Type, Value};
use crate::{Result, invalid};

pub const CLOCK_NAME: &str = "Clock";

const DECIMAL: Type = Type::Decimal {
    precision: 38,
    scale: 0,
};
const KINDS: [(&str, Type); 9] = [
    ("bool", Type::Bool),
    (
        "s64",
        Type::Int {
            bytes: 8,
            signed: true,
        },
    ),
    ("f64", Type::Float64),
    ("string", Type::String),
    ("list<u8>", Type::Bytes),
    ("decimal", DECIMAL),
    ("date", Type::Date),
    ("time", Type::Time),
    ("timestamp", Type::Timestamp),
];

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Shape {
    pub ty: Type,
    pub nullable: bool,
    pub list: bool,
    name: &'static str,
}

fn inner<'a>(text: &'a str, outer: &str) -> Option<&'a str> {
    let rest = text.strip_prefix(outer)?.strip_prefix('<')?;
    rest.strip_suffix('>')
}

impl Shape {
    pub fn read(text: &str) -> Result<Self> {
        let is_known = |text: &str| KINDS.iter().any(|(name, _)| *name == text);
        let element = inner(text, "list").filter(|_| !is_known(text));
        let element = element.unwrap_or(text);
        let kind = inner(element, "option").unwrap_or(element);
        match KINDS.iter().find(|(name, _)| *name == kind) {
            Some((name, ty)) => Ok(Shape {
                ty: *ty,
                nullable: kind != element,
                list: element != text,
                name,
            }),
            None => invalid(format!("A service cannot have the type {text}")),
        }
    }
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let element = if self.nullable {
            format!("option<{}>", self.name)
        } else {
            self.name.into()
        };
        if self.list {
            write!(f, "list<{element}>")
        } else {
            f.write_str(&element)
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum Argument {
    One(Datum),
    Many(Vec<Datum>),
}

#[derive(Clone, PartialEq, Debug)]
pub struct ServiceFunction {
    pub name: String,
    pub parameters: Vec<(String, Shape)>,
    pub result: Option<Shape>,
    pub after_commit: bool,
}

impl ServiceFunction {
    pub fn label(&self) -> String {
        kebab(&self.name)
    }

    pub fn signature(&self) -> Signature {
        let given = self.parameters.iter();
        let given = given.map(|(name, shape)| (kebab(name), shape.to_string()));
        let result = self.result.map_or("_".into(), |shape| shape.to_string());
        Signature {
            parameters: given.collect(),
            result: Some(format!("result<{result}, string>")),
        }
    }

    pub fn saved(&self, given: &[Argument]) -> String {
        let saved = self
            .parameters
            .iter()
            .zip(given)
            .map(|((_, shape), given)| {
                let value = match given {
                    Argument::One(value) => to_json(value),
                    Argument::Many(values) => values.iter().map(to_json).collect(),
                };
                json!({ shape.to_string(): value })
            });
        Json::Array(saved.collect()).to_string()
    }

    pub fn restored(&self, saved: &str) -> Result<Vec<Argument>> {
        let wrong = || crate::Error::Value(format!("Invalid arguments: {saved}"));
        let saved: Vec<Json> = serde_json::from_str(saved).map_err(|_| wrong())?;
        if saved.len() != self.parameters.len() {
            return invalid(format!(
                "{} takes {} arguments, but {} were saved",
                self.name,
                self.parameters.len(),
                saved.len()
            ));
        }
        let read = self.parameters.iter().zip(saved);
        let read = read.map(|((name, shape), saved)| {
            let mut saved = saved.as_object().into_iter().flatten();
            let (ty, value) = saved.next().ok_or_else(wrong)?;
            if *ty != shape.to_string() {
                return invalid(format!("{name} was saved as {ty}, but it is now {shape}"));
            }
            let one = |value| from_json(shape, value).ok_or_else(wrong);
            if !shape.list {
                return Ok(Argument::One(one(value)?));
            }
            let values = value.as_array().ok_or_else(wrong)?.iter().map(one);
            Ok(Argument::Many(values.collect::<Result<_>>()?))
        });
        read.collect()
    }
}

fn to_json(value: &Datum) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(value) => json!(value),
        Value::Int(value) => json!(*value as i64),
        Value::Float(value) => json!(format!("{value:?}")),
        Value::String(text) => json!(text),
        Value::Bytes(data) => json!(torva_base::text::hex(data)),
        value => json!(plain_text(value)),
    }
}

fn from_json(shape: &Shape, value: &Json) -> Option<Datum> {
    if value.is_null() {
        return shape.nullable.then_some(Value::Null);
    }
    if let Some(kind) = text_kind(shape.ty) {
        return parse(kind, value.as_str()?).ok();
    }
    Some(match shape.ty {
        Type::Bool => Value::Bool(value.as_bool()?),
        Type::Int { .. } => Value::Int(value.as_i64()?.into()),
        Type::Float64 => Value::Float(value.as_str()?.parse().ok()?),
        Type::Bytes => Value::Bytes(torva_base::text::from_hex(value.as_str()?).ok()?.into()),
        _ => Value::String(value.as_str()?.to_string().into()),
    })
}

pub trait Service: Send + Sync {
    fn call(&self, function: &ServiceFunction, given: Vec<Argument>) -> Hosted<Option<Argument>>;
}

pub struct ServiceDef {
    pub name: String,
    pub functions: Vec<ServiceFunction>,
    pub service: Option<Arc<dyn Service>>,
}

impl ServiceDef {
    pub fn interface(&self) -> String {
        format!("{SERVICE}{}", kebab(&self.name))
    }

    pub fn signatures(&self) -> Vec<(String, Signature)> {
        let functions = self.functions.iter();
        functions.map(|f| (f.label(), f.signature())).collect()
    }

    pub fn function(&self, name: &str) -> Option<&ServiceFunction> {
        self.functions.iter().find(|f| f.name == name)
    }
}

pub static CLOCK: LazyLock<Arc<ServiceDef>> = LazyLock::new(|| {
    let now = ServiceFunction {
        name: "now".into(),
        parameters: Vec::new(),
        result: Shape::read("timestamp").ok(),
        after_commit: false,
    };
    Arc::new(ServiceDef {
        name: CLOCK_NAME.into(),
        functions: vec![now],
        service: None,
    })
});

pub trait Caller: Send + Sync {
    fn call(
        &self,
        service: &ServiceDef,
        function: &ServiceFunction,
        given: Vec<Argument>,
    ) -> Hosted<Option<Argument>>;
}
