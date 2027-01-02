mod check;
mod read;
mod run;
mod service;
mod wit;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

pub use check::{Signature, check_class_use, checked_class, checked_wasm};
pub use read::{Interface, interfaces};
pub use run::{Budget, Call, Change, Host, HostError, Hosted, Inserting, Output, Stopped, run};
pub use service::{
    Argument, CLOCK, CLOCK_NAME, Caller, Service, ServiceDef, ServiceFunction, Shape,
};
pub use wit::{classes_wit, kebab, table_wit};

use crate::catalog::Column;
use crate::value::{Type, Value};
use crate::{Result, invalid};

const TYPES: &str = "torva-db:trigger/types@1.0.0";
const DATABASE: &str = "torva-db:trigger/database@1.0.0";
const CLASS: &str = "class-";
const SERVICE: &str = "service-";
const TEXTS: [&str; 4] = ["decimal", "date", "time", "timestamp"];
const KEYWORDS: [&str; 43] = [
    "as",
    "async",
    "bool",
    "borrow",
    "char",
    "constructor",
    "enum",
    "error-context",
    "export",
    "f32",
    "f64",
    "flags",
    "from",
    "func",
    "future",
    "import",
    "include",
    "interface",
    "list",
    "map",
    "option",
    "own",
    "package",
    "record",
    "resource",
    "result",
    "s16",
    "s32",
    "s64",
    "s8",
    "static",
    "stream",
    "string",
    "tuple",
    "type",
    "u16",
    "u32",
    "u64",
    "u8",
    "use",
    "variant",
    "with",
    "world",
];

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Event {
    Insert,
    Update,
    Delete,
}

pub const EVENTS: [Event; 3] = [Event::Insert, Event::Update, Event::Delete];

impl Event {
    pub fn text(self) -> &'static str {
        match self {
            Event::Insert => "insert",
            Event::Update => "update",
            Event::Delete => "delete",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Timing {
    Before,
    After,
}

impl Timing {
    pub fn read(text: &str) -> Result<Self> {
        match text {
            "before" => Ok(Timing::Before),
            "after" => Ok(Timing::After),
            _ => invalid(format!("A trigger runs before or after a change: {text}")),
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Timing::Before => "before",
            Timing::After => "after",
        }
    }
}

pub fn checked_events(given: &[String]) -> Result<Vec<Event>> {
    let is_given = |event: &Event| given.iter().filter(|name| *name == event.text()).count();
    let found: Vec<_> = EVENTS.into_iter().filter(|e| is_given(e) == 1).collect();
    if found.is_empty() || found.len() != given.len() {
        return invalid("A trigger needs one or more of: insert, update, delete");
    }
    Ok(found)
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct InsertDef {
    pub table: u32,
    pub fields: Vec<u64>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ClassDef {
    pub name: String,
    pub wasm: Arc<[u8]>,
    pub imports: Vec<String>,
}

impl fmt::Debug for ClassDef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClassDef({}, {:?})", self.name, self.imports)
    }
}

impl ClassDef {
    pub fn interface(&self) -> String {
        class_interface(&self.name)
    }

    pub fn functions(&self) -> Result<Vec<(String, Signature)>> {
        check::class_functions(&self.interface(), &self.wasm)
    }
}

fn class_interface(name: &str) -> String {
    format!("{CLASS}{}", kebab(name))
}

fn versioned(interface: &str) -> String {
    format!("torva-db:trigger/{interface}@1.0.0")
}

#[derive(Clone, Debug)]
pub struct Target {
    pub id: u32,
    pub name: String,
    pub columns: Vec<Column>,
    pub filled: BTreeSet<u64>,
}

impl Target {
    fn package(&self) -> Option<String> {
        let (schema, table) = self.name.rsplit_once('.')?;
        let (package, _) = table.rsplit_once("__")?;
        Some(format!("{schema}:{}", wit::label('p', package)))
    }

    pub fn interface(&self) -> String {
        if let Some(package) = self.package() {
            let table = self.name.rsplit("__").next().unwrap_or_default();
            return format!("{package}/{}", wit::label('t', table));
        }
        let parts: Vec<_> = self.name.split('.').map(kebab).collect();
        format!("table-{}", parts.join("-"))
    }

    fn module(&self) -> String {
        let interface = self.interface();
        if interface.contains('/') {
            interface
        } else {
            versioned(&interface)
        }
    }

    fn is_optional(&self, column: &Column) -> bool {
        column.field.nullable || self.filled.contains(&column.field.id)
    }

    fn type_of(&self, column: &Column, plain: bool) -> String {
        wit::type_of(column, self.is_optional(column), plain)
    }
}

pub fn by_wit_name(columns: &[Column]) -> Result<BTreeMap<String, &Column>> {
    let mut found: BTreeMap<String, &Column> = BTreeMap::new();
    for column in columns {
        let name = wit::label('c', column.name());
        if let Some(other) = found.get(&name) {
            return invalid(format!(
                "{} and {} have the same name in WIT: {name}",
                other.name(),
                column.name()
            ));
        }
        found.insert(name, column);
    }
    Ok(found)
}

fn text_kind(ty: Type) -> Option<&'static str> {
    match ty {
        Type::Decimal { .. } => Some("decimal"),
        Type::Date => Some("date"),
        Type::Time => Some("time"),
        Type::Timestamp => Some("timestamp"),
        _ => None,
    }
}

fn repr(text: &str) -> String {
    Value::String(text.into()).repr()
}
