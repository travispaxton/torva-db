use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

use crate::access::AccessDef;
use crate::codec::{Field, RecordCodec};
use crate::computed::{Computed, Parent, checked, compute, function_version};
use crate::errors::{Failure, Kind, Outcome};
use crate::moment;
use crate::settings::settings;
use crate::sql::expression::Datum;
use crate::sql::parser::{rename_column, uses_column};
use crate::system::ACCESS;
use crate::text::{is_mask, unmasked};
use crate::trigger::{self, ClassDef, Event, InsertDef, ServiceDef, Target, Timing};
use crate::value::{Type, Value};
use crate::{Error, Result, invalid};

pub const MASKED: Type = Type::Int {
    bytes: 8,
    signed: false,
};
pub const CATALOG: u32 = 1;
pub const PUBLIC: u32 = 2;
pub const FIRST_ID: u32 = 100;
pub const FIRST_COLUMN_ID: u64 = 1000;
const NESTED_CLASSES: usize = 16;
const LONGEST_NAME: usize = 255;

#[derive(Clone, PartialEq, Debug)]
pub struct Column {
    pub field: Field,
    pub mask: String,
    pub computed: String,
}

impl Column {
    pub fn new(field: Field, mask: String, computed: String) -> Result<Self> {
        let name = &field.name;
        if name.is_empty() {
            return invalid("Field requires a nonnegative ID and a name");
        }
        if !mask.is_empty() {
            if field.ty != Type::String {
                return invalid(format!("Only a string column can have a mask: {name}"));
            }
            if !is_mask(&mask) {
                return invalid(format!("A mask requires 1 to 19 # signs in a row: {name}"));
            }
            if !computed.is_empty() {
                return invalid(format!("A computed column cannot have a mask: {name}"));
            }
        }
        Ok(Column {
            field,
            mask,
            computed,
        })
    }

    pub fn name(&self) -> &str {
        &self.field.name
    }

    pub fn is_computed(&self) -> bool {
        !self.computed.is_empty()
    }

    pub fn stored(&self) -> Field {
        let mut field = self.field.clone();
        if !self.mask.is_empty() {
            field.ty = MASKED;
        }
        field
    }

    pub fn read(&self, value: Datum) -> Result<Datum> {
        if self.mask.is_empty() || value.is_null() {
            return Ok(value);
        }
        match value {
            Value::String(text) => Ok(Value::Int(unmasked(self.name(), &self.mask, &text)?)),
            _ => Err(Error::Type(format!("{} requires a string", self.name()))),
        }
    }

    pub fn shown(&self, value: Datum) -> Datum {
        match value {
            Value::Int(number) if !self.mask.is_empty() => {
                Value::String(crate::text::masked(&self.mask, number).into())
            }
            value => value,
        }
    }

    fn default(&self, value: Datum) -> Result<Datum> {
        let codec = RecordCodec::new(vec![self.stored()])?;
        let record = codec.encode(&[self.read(value)?])?;
        Ok(codec.get(&record, 0)?.into_owned())
    }
}

#[derive(Clone, Debug)]
pub struct NewColumn {
    pub name: String,
    pub ty: String,
    pub nullable: bool,
    pub default: Option<Datum>,
    pub auto: bool,
    pub mask: String,
    pub computed: String,
}

impl NewColumn {
    fn column(&self, id: u64) -> Result<Column> {
        let field = Field {
            id,
            name: self.name.clone(),
            ty: self.ty.parse()?,
            nullable: self.nullable,
        };
        Column::new(field, self.mask.clone(), self.computed.clone())
    }

    fn check_computed(&self) -> Result<()> {
        if !self.computed.is_empty() && (self.auto || self.default.is_some()) {
            return invalid(format!(
                "A computed column cannot be automatic or have a default: {}",
                self.name
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub enum Change {
    Add(NewColumn),
    Drop(String),
    Rename { old: String, new: String },
    SetNullable { name: String, nullable: bool },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OnDelete {
    Restrict,
    Cascade,
    SetNull,
}

impl OnDelete {
    pub fn read(text: &str) -> Result<Self> {
        Ok(match text {
            "restrict" => OnDelete::Restrict,
            "cascade" => OnDelete::Cascade,
            "set null" => OnDelete::SetNull,
            _ => return invalid("on_delete must be one of: restrict, cascade, set null"),
        })
    }

    pub fn text(self) -> &'static str {
        match self {
            OnDelete::Restrict => "restrict",
            OnDelete::Cascade => "cascade",
            OnDelete::SetNull => "set null",
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub table: String,
    pub references: Vec<String>,
    pub on_delete: OnDelete,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Index {
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub text: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Ttl {
    pub column: String,
    pub microseconds: i128,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Schema {
    pub id: u32,
    pub columns: Arc<[Column]>,
    pub primary_key: Vec<u64>,
}

impl Schema {
    pub fn new(id: u32, columns: Vec<Column>, primary_key: Vec<u64>) -> Result<Self> {
        let ids: HashSet<_> = columns.iter().map(|c| c.field.id).collect();
        if ids.len() != columns.len() {
            return invalid("Duplicate field IDs");
        }
        let names: HashSet<_> = columns.iter().map(Column::name).collect();
        if names.len() != columns.len() {
            return invalid("Duplicate field names");
        }
        let keys: HashSet<_> = primary_key.iter().collect();
        if keys.len() != primary_key.len() {
            return invalid("Duplicate primary-key field");
        }
        for id in &primary_key {
            match columns.iter().find(|c| c.field.id == *id) {
                Some(column) if column.field.nullable => {
                    return invalid("Primary-key fields must exist and be non-nullable");
                }
                None => return invalid("Primary-key fields must exist and be non-nullable"),
                Some(column) if column.is_computed() => {
                    return invalid("Primary-key fields cannot be computed");
                }
                Some(_) => {}
            }
        }
        Ok(Schema {
            id,
            columns: columns.into(),
            primary_key,
        })
    }

    pub fn place(&self, id: u64) -> Option<usize> {
        self.columns.iter().position(|c| c.field.id == id)
    }

    pub fn column(&self, id: u64) -> Option<&Column> {
        self.columns.iter().find(|c| c.field.id == id)
    }

    pub fn named(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name() == name)
    }

    pub fn key_columns(&self) -> Vec<&Column> {
        let found = self.primary_key.iter().map(|id| self.column(*id));
        found.flatten().collect()
    }

    pub fn names(&self, ids: &[u64]) -> Vec<String> {
        let found = ids.iter().filter_map(|id| self.column(*id));
        found.map(|c| c.name().to_string()).collect()
    }

    fn ids(&self) -> BTreeSet<u64> {
        self.columns.iter().map(|c| c.field.id).collect()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TtlDef {
    pub field: u64,
    pub microseconds: i64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IndexDef {
    pub id: u32,
    pub name: String,
    pub fields: Vec<u64>,
    pub unique: bool,
    pub tokenizer: String,
    pub functions: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ForeignKeyDef {
    pub name: String,
    pub fields: Vec<u64>,
    pub table: u32,
    pub on_delete: OnDelete,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct TriggerDef {
    pub name: String,
    pub events: Vec<Event>,
    pub timing: Timing,
    pub fields: Vec<u64>,
    pub wasm: Arc<[u8]>,
    pub update_of: Vec<u64>,
    pub inserts: Vec<InsertDef>,
    pub classes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct NewTrigger {
    pub name: String,
    pub wasm: Arc<[u8]>,
    pub events: Vec<String>,
    pub timing: String,
    pub update_of: Vec<String>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct TableDef {
    pub id: u32,
    pub name: String,
    pub schemas: Vec<Schema>,
    pub defaults: BTreeMap<u64, Datum>,
    pub indexes: Vec<IndexDef>,
    pub foreign_keys: Vec<ForeignKeyDef>,
    pub namespace: u32,
    pub sequences: BTreeSet<u64>,
    pub ttl: Option<TtlDef>,
    pub triggers: Vec<TriggerDef>,
    pub access: Option<AccessDef>,
}

fn unknown_column<T>(name: &str) -> Result<T> {
    invalid(format!("Unknown column: {name}"))
}

fn joined<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    names.into_iter().collect::<Vec<_>>().join(", ")
}

fn is_distinct(names: &[String]) -> bool {
    names.iter().collect::<HashSet<_>>().len() == names.len()
}

pub fn check_sequence(column: &Column) -> Result<()> {
    let name = column.name();
    if column.field.ty == Type::String && column.mask.is_empty() {
        return invalid(format!("An auto string column requires a mask: {name}"));
    }
    if !matches!(column.stored().ty, Type::Int { .. }) {
        return invalid(format!(
            "An auto column must be an integer or a string: {name}"
        ));
    }
    if column.field.nullable {
        return invalid(format!("An auto column cannot be nullable: {name}"));
    }
    Ok(())
}

pub fn next_number(column: &Column, last: i128) -> Outcome<i128> {
    let largest = match column.stored().ty {
        Type::Int { bytes, signed } => (1 << (u32::from(bytes) * 8 - u32::from(signed))) - 1,
        _ => 0,
    };
    if last >= largest {
        let message = format!("{} has no values left after {last}", column.name());
        return Err(Failure::new(Kind::SequenceExhausted, message));
    }
    Ok(last + 1)
}

fn check_unused(table: &str, columns: &[Column], parts: &[&str]) -> Outcome<()> {
    for column in columns.iter().filter(|column| column.is_computed()) {
        if uses_column(&column.computed, parts)? {
            let (used, name) = (parts.join("."), column.name());
            return Err(Failure::Value(format!(
                "{used} is used by computed column: {table}.{name}"
            )));
        }
    }
    Ok(())
}

fn rename_uses(columns: &mut [Column], new: &str, old: &[&str]) -> Outcome<()> {
    for column in columns.iter_mut().filter(|column| column.is_computed()) {
        column.computed = rename_column(&column.computed, new, old)?;
    }
    Ok(())
}

impl TableDef {
    pub fn schema(&self) -> &Schema {
        &self.schemas[self.schemas.len() - 1]
    }

    pub fn create(
        id: u32,
        name: &str,
        given: &[NewColumn],
        primary_key: &[String],
        namespace: u32,
        next_column_id: u64,
    ) -> Outcome<Self> {
        for column in given {
            check_name("column", &column.name)?;
        }
        let columns = (next_column_id..)
            .zip(given)
            .map(|(id, column)| column.column(id));
        let columns = columns.collect::<Result<Vec<_>>>()?;
        for (column, new) in columns.iter().zip(given) {
            new.check_computed()?;
            if new.auto {
                check_sequence(column)?;
                if new.default.is_some() {
                    let message = format!("An auto column cannot have a default: {}", new.name);
                    return Err(Failure::Value(message));
                }
            }
        }
        if primary_key.is_empty() {
            return Err(Failure::Value("A table requires a primary key".into()));
        }
        let mut keys = Vec::new();
        for key in primary_key {
            match columns.iter().rfind(|column| column.name() == key) {
                Some(column) => keys.push(column.field.id),
                None => {
                    let message = format!("Unknown primary-key column: {key}");
                    return Err(Failure::Value(message));
                }
            }
        }
        let schema = Schema::new(1, columns, keys)?;
        let mut defaults = BTreeMap::new();
        for (column, new) in schema.columns.iter().zip(given) {
            if let Some(default) = &new.default {
                defaults.insert(column.field.id, column.default(default.clone())?);
            }
        }
        let automatic = schema.columns.iter().zip(given).filter(|(_, new)| new.auto);
        Ok(TableDef {
            id,
            name: name.into(),
            sequences: automatic.map(|(column, _)| column.field.id).collect(),
            schemas: vec![schema],
            defaults,
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            namespace,
            ttl: None,
            triggers: Vec::new(),
            access: None,
        })
    }

    pub fn alter(&self, changes: &[Change], mut next_column_id: u64) -> Outcome<Self> {
        let before = self.schema();
        let mut columns = before.columns.to_vec();
        let mut altered = self.clone();
        let place = |columns: &[Column], name: &str| {
            let found = columns.iter().position(|column| column.name() == name);
            found.map_or_else(|| unknown_column(name), Ok)
        };
        for change in changes {
            match change {
                Change::Add(new) => {
                    check_name("column", &new.name)?;
                    new.check_computed()?;
                    let name = &new.name;
                    if new.auto {
                        let message = format!("An auto column needs a new table: {name}");
                        return Err(Failure::Value(message));
                    }
                    if new.default.is_none() && !new.nullable && new.computed.is_empty() {
                        return Err(Failure::Value(format!(
                            "New column {name} must be nullable or have a default"
                        )));
                    }
                    let added = new.column(next_column_id)?;
                    next_column_id += 1;
                    checked(&added)?;
                    if let Some(default) = &new.default {
                        let default = added.default(default.clone())?;
                        altered.defaults.insert(added.field.id, default);
                    }
                    columns.push(added);
                }
                Change::Drop(name) => {
                    let dropped = columns.remove(place(&columns, name)?);
                    if before.primary_key.contains(&dropped.field.id) {
                        let message = format!("Cannot drop primary-key column: {name}");
                        return Err(Failure::Value(message));
                    }
                    altered.defaults.remove(&dropped.field.id);
                    check_unused(&self.name, &columns, &[name])?;
                }
                Change::Rename { old, new } => {
                    check_name("column", new)?;
                    let i = place(&columns, old)?;
                    columns[i].field.name.clone_from(new);
                    rename_uses(&mut columns, new, &[old])?;
                }
                Change::SetNullable { name, nullable } => {
                    let i = place(&columns, name)?;
                    columns[i].field.nullable = *nullable;
                    if self.sequences.contains(&columns[i].field.id) {
                        check_sequence(&columns[i])?;
                    }
                }
            }
        }
        self.check_uses(&columns)?;
        let remaining: BTreeSet<_> = columns.iter().map(|c| c.field.id).collect();
        altered.sequences.retain(|id| remaining.contains(id));
        if let Some(access) = &mut altered.access {
            access.fields.retain(|rule| remaining.contains(&rule.field));
        }
        let schema = Schema::new(before.id + 1, columns, before.primary_key.clone())?;
        altered.schemas.push(schema);
        Ok(altered)
    }

    fn check_uses(&self, columns: &[Column]) -> Result<()> {
        let find = |id: &u64| columns.iter().find(|c| c.field.id == *id);
        let kept = |fields: &[u64]| fields.iter().all(|id| find(id).is_some());
        for key in &self.foreign_keys {
            if !kept(&key.fields) {
                return invalid(format!("Column is used by foreign key: {}", key.name));
            }
            let required = |id| find(id).is_some_and(|c| !c.field.nullable);
            if key.on_delete == OnDelete::SetNull && key.fields.iter().any(required) {
                return invalid(format!(
                    "{} requires nullable columns for set null",
                    key.name
                ));
            }
        }
        for index in &self.indexes {
            if !kept(&index.fields) {
                return invalid(format!("Column is used by index: {}", index.name));
            }
        }
        let used = |name: &str| invalid(format!("Column is used by trigger: {name}"));
        for before in self.schema().columns.iter() {
            let same = find(&before.field.id).is_some_and(|c| {
                c.name() == before.name() && c.field.nullable == before.field.nullable
            });
            for trigger in &self.triggers {
                if !same && trigger.fields.contains(&before.field.id) {
                    return used(&trigger.name);
                }
            }
        }
        match self.triggers.iter().find(|t| !kept(&t.update_of)) {
            Some(trigger) => used(&trigger.name),
            None => Ok(()),
        }
    }

    fn reindexed(mut self, before: &TableDef, next_id: u32) -> Self {
        let changed = |id: &u64| {
            let nullable = |schema: &Schema| schema.column(*id).map(|c| c.field.nullable);
            let (old, new) = (nullable(before.schema()), nullable(self.schema()));
            old.is_some() && new.is_some() && old != new
        };
        let (mut kept, mut rebuilt) = (Vec::new(), Vec::new());
        for index in &self.indexes {
            if !index.tokenizer.is_empty() || !index.fields.iter().any(changed) {
                kept.push(index.clone());
            } else {
                let id = next_id + rebuilt.len() as u32;
                rebuilt.push(IndexDef {
                    id,
                    ..index.clone()
                });
            }
        }
        kept.extend(rebuilt);
        self.indexes = kept;
        self
    }

    pub fn fired(&self, event: Event, timing: Timing) -> impl Iterator<Item = &TriggerDef> {
        let fires = move |t: &&TriggerDef| t.timing == timing && t.events.contains(&event);
        self.triggers.iter().filter(fires)
    }

    pub fn fires(&self, event: Event, timing: Timing) -> bool {
        self.fired(event, timing).next().is_some()
    }

    pub fn add_trigger(
        &self,
        new: &NewTrigger,
        targets: &[Target],
        classes: &[ClassDef],
        services: &[Arc<ServiceDef>],
    ) -> Outcome<Self> {
        check_name("trigger", &new.name)?;
        if self.triggers.iter().any(|t| t.name == new.name) {
            return Err(Failure::new(Kind::TriggerExists, &new.name));
        }
        let events = trigger::checked_events(&new.events)?;
        let timing = Timing::read(&new.timing)?;
        let update_of = self.update_of(&events, &new.update_of)?;
        let stored = self.schema().columns.iter().filter(|c| !c.is_computed());
        let stored: Vec<_> = stored.cloned().collect();
        let used = trigger::checked_wasm(&new.wasm, timing, &stored, targets, classes, services)?;
        let mut altered = self.clone();
        altered.triggers.push(TriggerDef {
            name: new.name.clone(),
            events,
            timing,
            fields: used.fields,
            wasm: new.wasm.clone(),
            update_of,
            inserts: used.inserts,
            classes: used.classes,
        });
        altered.triggers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(altered)
    }

    fn update_of(&self, events: &[Event], columns: &[String]) -> Result<Vec<u64>> {
        if !columns.is_empty() && !events.contains(&Event::Update) {
            return invalid("update_of needs a trigger on update");
        }
        if !is_distinct(columns) {
            return invalid("update_of requires distinct columns");
        }
        let find = |name: &String| match self.schema().named(name) {
            None => unknown_column(name),
            Some(column) if column.is_computed() => {
                invalid(format!("update_of cannot use a computed column: {name}"))
            }
            Some(column) => Ok(column.field.id),
        };
        columns.iter().map(find).collect()
    }

    pub fn drop_trigger(&self, name: &str) -> Outcome<Self> {
        let mut altered = self.clone();
        altered.triggers.retain(|t| t.name != name);
        if altered.triggers.len() == self.triggers.len() {
            return Err(Failure::new(Kind::TriggerNotFound, name));
        }
        Ok(altered)
    }

    pub fn with_ttl(&self, ttl: &Ttl) -> Result<Self> {
        let microseconds = i64::try_from(ttl.microseconds).ok().filter(|m| *m >= 0);
        let Some(microseconds) = microseconds else {
            let shown = moment::duration_text(ttl.microseconds);
            return invalid(format!("The TTL is out of range: {shown}"));
        };
        let Some(column) = self.schema().named(&ttl.column) else {
            return unknown_column(&ttl.column);
        };
        let mut altered = self.clone();
        altered.ttl = Some(TtlDef {
            field: column.field.id,
            microseconds,
        });
        Ok(altered)
    }

    pub fn check(&self) -> Result<()> {
        self.check_names()?;
        let Some(ttl) = self.ttl else { return Ok(()) };
        let name = &self.name;
        let Some(column) = self.schema().column(ttl.field) else {
            return invalid(format!("The TTL of {name} has no column"));
        };
        let field = &column.field;
        if field.ty != Type::Timestamp {
            let message = format!("The TTL of {name} needs a timestamp: {}", field.name);
            return invalid(message);
        }
        if field.nullable {
            return invalid(format!(
                "The TTL of {name} needs a column that cannot be null: {}",
                field.name
            ));
        }
        if self.lookup_tree(&[field.id]).is_none() {
            return invalid(format!(
                "The TTL of {name} needs an index that starts with {}",
                field.name
            ));
        }
        Ok(())
    }

    fn check_names(&self) -> Result<()> {
        let mut columns: BTreeMap<String, &str> = BTreeMap::new();
        for column in self.schema().columns.iter() {
            let name = column.name();
            let other = columns.entry(name.to_lowercase()).or_insert(name);
            check_case("columns", name, other)?;
        }
        trigger::by_wit_name(&self.schema().columns)?;
        let keys = self.foreign_keys.iter().map(|f| ("a foreign key", &f.name));
        let indexes = self.indexes.iter().map(|i| ("an index", &i.name));
        for (kind, name) in keys.chain(indexes) {
            if let Some(column) = columns.get(name) {
                return invalid(format!(
                    "{column} cannot be both a column and {kind} of {}",
                    self.name
                ));
            }
        }
        Ok(())
    }

    fn follow(&self, foreign_key: &str, changes: &[Change]) -> Outcome<Self> {
        let mut altered = self.clone();
        let last = altered.schemas.len() - 1;
        let mut columns = altered.schemas[last].columns.to_vec();
        for change in changes {
            match change {
                Change::Drop(name) => check_unused(&self.name, &columns, &[foreign_key, name])?,
                Change::Rename { old, new } => {
                    rename_uses(&mut columns, new, &[foreign_key, old])?;
                }
                Change::Add(_) | Change::SetNullable { .. } => {}
            }
        }
        altered.schemas[last].columns = columns.into();
        Ok(altered)
    }

    pub fn add_index(&self, id: u32, index: &Index) -> Outcome<Self> {
        check_name("index", &index.name)?;
        if self.indexes.iter().any(|i| i.name == index.name) {
            return Err(Failure::new(Kind::IndexExists, &index.name));
        }
        if index.columns.is_empty() || !is_distinct(&index.columns) {
            let message = "An index requires one or more distinct columns";
            return Err(Failure::Value(message.into()));
        }
        let mut columns = Vec::new();
        for name in &index.columns {
            let Some(column) = self.schema().named(name) else {
                return Ok(unknown_column(name)?);
            };
            if index.text && column.stored().ty != Type::String {
                let message = format!("A text index requires string columns: {name}");
                return Err(Failure::Value(message));
            }
            columns.push(column);
        }
        let mut altered = self.clone();
        altered.indexes.push(IndexDef {
            id,
            name: index.name.clone(),
            fields: columns.iter().map(|c| c.field.id).collect(),
            unique: index.unique,
            tokenizer: if index.text {
                settings().tokenizer()
            } else {
                String::new()
            },
            functions: function_version(columns)?,
        });
        Ok(altered)
    }

    pub fn drop_index(&self, name: &str) -> Outcome<Self> {
        let mut altered = self.clone();
        altered.indexes.retain(|i| i.name != name);
        if altered.indexes.len() == self.indexes.len() {
            return Err(Failure::new(Kind::IndexNotFound, name));
        }
        for key in &self.foreign_keys {
            if altered.lookup_tree(&key.fields).is_none() {
                let message = format!("Index is used by foreign key: {}", key.name);
                return Err(Failure::Value(message));
            }
        }
        Ok(altered)
    }

    pub fn lookup_tree(&self, fields: &[u64]) -> Option<u32> {
        if self.schema().primary_key.starts_with(fields) {
            return Some(self.id);
        }
        let usable = |i: &&IndexDef| i.tokenizer.is_empty() && i.fields.starts_with(fields);
        self.indexes.iter().find(usable).map(|i| i.id)
    }

    fn add_foreign_key(&self, key: &ForeignKey, parent: &TableDef, index_id: u32) -> Outcome<Self> {
        let name = &key.name;
        let wrong = |message: String| Err(Failure::Value(message));
        check_name("foreign key", name)?;
        if self.foreign_keys.iter().any(|f| f.name == *name) {
            return Err(Failure::new(Kind::ForeignKeyExists, name));
        }
        let mut columns = Vec::new();
        for column in &key.columns {
            match self.schema().named(column) {
                None => return Ok(unknown_column(column)?),
                Some(found) if found.is_computed() => {
                    return wrong(format!(
                        "A foreign key cannot use a computed column: {column}"
                    ));
                }
                Some(found) => columns.push(found),
            }
        }
        if !is_distinct(&key.columns) {
            return wrong("A foreign key requires distinct columns".into());
        }
        let parents = parent.schema().key_columns();
        if !key.references.iter().eq(parents.iter().map(|c| c.name())) {
            return wrong(format!(
                "{name} must reference the primary key of {}: {}",
                parent.name,
                joined(parents.iter().map(|c| c.name()))
            ));
        }
        let kind = |c: &&Column| (c.field.ty, c.mask.clone());
        if !columns.iter().map(kind).eq(parents.iter().map(kind)) {
            let expected = parents.iter().map(|c| {
                let shown = format!("{} {}", c.field.ty, c.mask);
                shown.trim().to_string()
            });
            let expected = expected.collect::<Vec<_>>().join(", ");
            return wrong(format!(
                "{name} must match the primary key types of {}: {expected}",
                parent.name
            ));
        }
        if key.on_delete == OnDelete::SetNull && columns.iter().any(|c| !c.field.nullable) {
            return wrong(format!("{name} requires nullable columns for set null"));
        }
        let fields: Vec<_> = columns.iter().map(|c| c.field.id).collect();
        let mut altered = self.clone();
        altered.foreign_keys.push(ForeignKeyDef {
            name: name.clone(),
            fields: fields.clone(),
            table: parent.id,
            on_delete: key.on_delete,
        });
        altered.foreign_keys.sort_by(|a, b| a.name.cmp(&b.name));
        if altered.lookup_tree(&fields).is_some() {
            return Ok(altered);
        }
        let index = Index {
            name: name.clone(),
            columns: key.columns.clone(),
            unique: false,
            text: false,
        };
        altered.add_index(index_id, &index)
    }

    pub fn drop_foreign_key(&self, name: &str) -> Outcome<Self> {
        let mut altered = self.clone();
        altered.foreign_keys.retain(|f| f.name != name);
        if altered.foreign_keys.len() == self.foreign_keys.len() {
            return Err(Failure::new(Kind::ForeignKeyNotFound, name));
        }
        Ok(altered)
    }

    pub fn trees(&self) -> impl Iterator<Item = u32> {
        [self.id]
            .into_iter()
            .chain(self.indexes.iter().map(|i| i.id))
    }

    pub fn foreign_key(&self, name: &str) -> Outcome<&ForeignKeyDef> {
        let found = self.foreign_keys.iter().find(|f| f.name == name);
        found.ok_or_else(|| Failure::new(Kind::ForeignKeyNotFound, name))
    }
}

pub fn repr(text: &str) -> String {
    Value::String(text.into()).repr()
}

fn is_plain(name: &str, letter: fn(&u8) -> bool, inner: &[u8]) -> bool {
    let bytes = name.as_bytes();
    let first = bytes
        .first()
        .is_some_and(|b| letter(b) || inner.contains(b));
    let rest = |b: &u8| letter(b) || b.is_ascii_digit() || inner.contains(b);
    first && bytes.len() <= LONGEST_NAME && bytes.iter().all(rest)
}

pub fn check_name(kind: &str, name: &str) -> Result<()> {
    let lower = u8::is_ascii_lowercase as fn(&u8) -> bool;
    if kind == "schema" {
        if !is_plain(name, lower, b"") {
            return invalid(format!(
                "Invalid schema name: {}. Use 1 to 255 of the characters a-z and 0-9, \
                 starting with a letter",
                repr(name)
            ));
        }
    } else {
        let packaged = matches!(kind, "table" | "column");
        let (letter, letters) = if packaged || matches!(kind, "class" | "service") {
            (u8::is_ascii_alphabetic as fn(&u8) -> bool, "a-z, A-Z")
        } else {
            (lower, "a-z")
        };
        let parts: Vec<_> = name.split("__").collect();
        let joined = match &parts[..] {
            [_] => true,
            [first, last] => {
                packaged && !first.is_empty() && !last.is_empty() && !last.starts_with('_')
            }
            _ => false,
        };
        if !is_plain(name, letter, b"_") || name == "_" || !joined {
            let unless = if packaged {
                " other than once between two parts"
            } else {
                ""
            };
            return invalid(format!(
                "Invalid {kind} name: {}. Use 1 to 255 of the characters {letters}, 0-9 and _, \
                 starting with a letter or _, not only _, and without __{unless}",
                repr(name)
            ));
        }
    }
    let lower = name.to_lowercase();
    let numbered = |prefix| {
        let rest = lower.strip_prefix(prefix);
        rest.is_some_and(|rest| matches!(rest.as_bytes(), [b'1'..=b'9']))
    };
    if matches!(&lower[..], "con" | "prn" | "aux" | "nul") || numbered("com") || numbered("lpt") {
        return invalid(format!(
            "Invalid {kind} name: {} is a Windows device name",
            repr(name)
        ));
    }
    Ok(())
}

pub fn check_case(kind: &str, name: &str, other: &str) -> Result<()> {
    if name != other && name.to_lowercase() == other.to_lowercase() {
        return invalid(format!(
            "Two {kind} cannot differ only in case: {other} and {name}"
        ));
    }
    Ok(())
}

pub type TableName = (u32, String);

#[derive(Clone, PartialEq, Debug)]
pub struct Catalog {
    pub tables: BTreeMap<u32, Arc<TableDef>>,
    pub next_id: u32,
    pub next_column_id: u64,
    pub namespaces: BTreeMap<u32, String>,
    pub last_values: BTreeMap<(u32, u64), u64>,
    pub classes: BTreeMap<String, ClassDef>,
}

impl Default for Catalog {
    fn default() -> Self {
        ACCESS.clone()
    }
}

impl Catalog {
    pub fn empty(next_id: u32, next_column_id: u64) -> Self {
        let namespaces = [(CATALOG, "catalog".into()), (PUBLIC, "public".into())];
        Catalog {
            tables: BTreeMap::new(),
            next_id,
            next_column_id,
            namespaces: namespaces.into(),
            last_values: BTreeMap::new(),
            classes: BTreeMap::new(),
        }
    }

    pub fn resolve(&self, name: &str) -> Outcome<TableName> {
        let wrong = || Failure::Value(format!("Invalid table name: {}", repr(name)));
        let (schema, table) = match name.split_once('.') {
            None => (PUBLIC, name),
            Some((schema, table)) => {
                if schema.is_empty() || table.is_empty() || table.contains('.') {
                    return Err(wrong());
                }
                (self.namespace(schema)?, table)
            }
        };
        if table.is_empty() {
            return Err(wrong());
        }
        Ok((schema, table.into()))
    }

    pub fn namespace(&self, name: &str) -> Outcome<u32> {
        let found = self.namespaces.iter().find(|(_, known)| *known == name);
        match found {
            Some((id, _)) => Ok(*id),
            None => Err(Failure::new(Kind::SchemaNotFound, name)),
        }
    }

    pub fn find(&self, name: &TableName) -> Option<&Arc<TableDef>> {
        let same = |t: &&Arc<TableDef>| t.namespace == name.0 && t.name == name.1;
        self.tables.values().find(same)
    }

    pub fn full_name(&self, table: &TableDef) -> String {
        match self.namespaces.get(&table.namespace) {
            Some(schema) if table.namespace != PUBLIC => format!("{schema}.{}", table.name),
            _ => table.name.clone(),
        }
    }

    pub fn with_namespace(&self, name: &str) -> Outcome<Self> {
        check_name("schema", name)?;
        let mut catalog = self.clone();
        catalog.namespaces.insert(self.next_id, name.into());
        catalog.next_id += 1;
        Ok(catalog)
    }

    pub fn without_namespace(&self, id: u32) -> Self {
        let mut catalog = self.clone();
        catalog.namespaces.remove(&id);
        catalog
    }

    pub fn with_class(&self, name: &str, wasm: Arc<[u8]>, replaces: bool) -> Outcome<Self> {
        check_name("class", name)?;
        if !replaces && self.classes.contains_key(name) {
            return Err(Failure::new(Kind::ClassExists, name));
        }
        let known: Vec<_> = self.classes.values().cloned().collect();
        let added = trigger::checked_class(name, wasm, &known)?;
        for other in known.iter().filter(|other| other.name != name) {
            check_case("classes", name, &other.name)?;
            if other.interface() == added.interface() {
                return Err(Failure::Value(format!(
                    "{} and {name} have the same name in WIT: {}",
                    other.name,
                    added.interface()
                )));
            }
        }
        for (user, wasm) in self.class_users(name) {
            trigger::check_class_use(&wasm, &added)
                .map_err(|e| Failure::Value(format!("{name} is used by {user}: {e}")))?;
        }
        let mut catalog = self.clone();
        catalog.classes.insert(name.into(), added);
        catalog.linked(catalog.classes.keys())?;
        Ok(catalog)
    }

    pub fn without_class(&self, name: &str) -> Outcome<Self> {
        let mut catalog = self.clone();
        if catalog.classes.remove(name).is_none() {
            return Err(Failure::new(Kind::ClassNotFound, name));
        }
        match self.class_users(name).first() {
            Some((user, _)) => Err(Failure::Value(format!("{name} is used by {user}"))),
            None => Ok(catalog),
        }
    }

    fn class_users(&self, name: &str) -> Vec<(String, Arc<[u8]>)> {
        let mut found = Vec::new();
        for table in self.tables.values() {
            for trigger in &table.triggers {
                if trigger.classes.iter().any(|c| c == name) {
                    let user = format!("trigger: {}.{}", self.full_name(table), trigger.name);
                    found.push((user, trigger.wasm.clone()));
                }
            }
        }
        for class in self.classes.values() {
            if class.imports.iter().any(|c| c == name) {
                found.push((format!("class: {}", class.name), class.wasm.clone()));
            }
        }
        found
    }

    pub fn linked<'a>(
        &self,
        names: impl IntoIterator<Item = &'a String>,
    ) -> Outcome<Vec<ClassDef>> {
        let mut found = Vec::new();
        for name in names {
            self.link(name, &mut Vec::new(), &mut found)?;
        }
        Ok(found.into_iter().map(|(class, _)| class).collect())
    }

    fn link(
        &self,
        name: &str,
        above: &mut Vec<String>,
        found: &mut Vec<(ClassDef, usize)>,
    ) -> Outcome<usize> {
        if let Some(at) = above.iter().position(|other| other == name) {
            let circle = above[at..].iter().map(String::as_str).chain([name]);
            let circle = circle.collect::<Vec<_>>().join(" -> ");
            let message = format!("Classes cannot import each other: {circle}");
            return Err(Failure::Value(message));
        }
        if let Some((_, depth)) = found.iter().find(|(class, _)| class.name == name) {
            return Ok(*depth);
        }
        let Some(class) = self.classes.get(name) else {
            return Err(Failure::new(Kind::ClassNotFound, name));
        };
        above.push(name.into());
        let mut depth = 1;
        for other in &class.imports {
            depth = depth.max(1 + self.link(other, above, found)?);
        }
        above.pop();
        if depth > NESTED_CLASSES {
            return Err(Failure::Value(format!(
                "{name} imports classes more than {NESTED_CLASSES} deep"
            )));
        }
        found.push((class.clone(), depth));
        Ok(depth)
    }

    pub fn with_table(&self, table: TableDef) -> Outcome<Self> {
        table.check()?;
        let mut catalog = self.clone();
        let used = table.trees().max().unwrap_or(table.id);
        catalog.next_id = catalog.next_id.max(used + 1);
        let columns = table.schema().columns.iter();
        let used = columns.map(|column| column.field.id).max().unwrap_or(0);
        catalog.next_column_id = catalog.next_column_id.max(used + 1);
        let numbers = &mut catalog.last_values;
        numbers.retain(|(id, field), _| *id != table.id || table.sequences.contains(field));
        for field in &table.sequences {
            numbers.entry((table.id, *field)).or_insert(0);
        }
        catalog.tables.insert(table.id, Arc::new(table));
        Ok(catalog)
    }

    pub fn altered(&self, table: &TableDef, changes: &[Change]) -> Outcome<Self> {
        let altered = table.alter(changes, self.next_column_id)?;
        let altered = altered.reindexed(table, self.next_id);
        for (owner, trigger, fields) in self.inserting(table.id) {
            for column in table.schema().columns.iter() {
                let (id, before) = (column.field.id, &column.field);
                let after = altered.schema().column(id).map(|c| &c.field);
                let broken = if fields.contains(&id) {
                    after.is_none_or(|f| (&f.name, f.nullable) != (&before.name, before.nullable))
                } else {
                    let missing = !altered.defaults.contains_key(&id);
                    before.nullable && after.is_some_and(|f| !f.nullable) && missing
                };
                if broken {
                    return Err(Failure::Value(format!(
                        "Column is used by trigger: {}.{}",
                        owner.name, trigger.name
                    )));
                }
            }
        }
        let mut catalog = self.with_table(altered)?;
        for (child, key) in catalog.clone().references(table.id) {
            let current = catalog.tables[&child.id].clone();
            catalog = catalog.with_table(current.follow(&key.name, changes)?)?;
        }
        Ok(catalog)
    }

    pub fn computed(&self, table: &TableDef) -> Outcome<Vec<Computed>> {
        let columns = &table.schema().columns;
        if !columns.iter().any(Column::is_computed) {
            return Ok(Vec::new());
        }
        let mut parents = Vec::new();
        for key in &table.foreign_keys {
            let parent = if key.table == table.id {
                table
            } else {
                self.table(key.table)?
            };
            parents.push(Parent {
                alias: &key.name,
                columns: &parent.schema().columns,
            });
        }
        compute(&self.full_name(table), columns, &parents)
    }

    pub fn table(&self, id: u32) -> Outcome<&Arc<TableDef>> {
        let found = self.tables.get(&id);
        found.ok_or_else(|| Failure::new(Kind::TableNotFound, "The table was dropped"))
    }

    pub fn without_table(&self, id: u32) -> Self {
        let mut catalog = self.clone();
        catalog.tables.remove(&id);
        catalog.last_values.retain(|(table, _), _| *table != id);
        catalog
    }

    pub fn add_foreign_key(
        &self,
        table: &TableDef,
        key: &ForeignKey,
        index_id: u32,
    ) -> Outcome<TableDef> {
        let target = self.resolve(&key.table)?;
        if (table.namespace, &table.name) == (target.0, &target.1) {
            return table.add_foreign_key(key, table, index_id);
        }
        match self.find(&target) {
            Some(parent) => table.add_foreign_key(key, parent, index_id),
            None => Err(Failure::new(Kind::TableNotFound, &key.table)),
        }
    }

    pub fn inherit_masks(
        &self,
        target: &TableName,
        columns: &mut [NewColumn],
        keys: &[ForeignKey],
    ) -> Outcome<()> {
        let mut inherited: BTreeMap<String, String> = BTreeMap::new();
        for key in keys {
            let parent = self.resolve(&key.table)?;
            for (name, reference) in key.columns.iter().zip(&key.references) {
                let mask = if parent == *target {
                    let found = columns.iter().rfind(|c| c.name == *reference);
                    found.map(|c| c.mask.clone())
                } else {
                    let table = self.find(&parent);
                    let found = table.and_then(|t| t.schema().named(reference));
                    found.map(|c| c.mask.clone())
                };
                if let Some(mask) = mask.filter(|mask| !mask.is_empty()) {
                    inherited.insert(name.clone(), mask);
                }
            }
        }
        for column in columns {
            if column.ty == "string"
                && column.mask.is_empty()
                && let Some(mask) = inherited.get(&column.name)
            {
                column.mask.clone_from(mask);
            }
        }
        Ok(())
    }

    pub fn target(&self, table: &TableDef) -> Target {
        let stored = table.schema().columns.iter().filter(|c| !c.is_computed());
        let filled = table.sequences.iter().chain(table.defaults.keys());
        Target {
            id: table.id,
            name: self.full_name(table),
            columns: stored.cloned().collect(),
            filled: filled.copied().collect(),
        }
    }

    pub fn targets(&self) -> Vec<Target> {
        let tables = self.tables.values().filter(|t| t.namespace != CATALOG);
        tables.map(|t| self.target(t)).collect()
    }

    pub fn inserting(&self, id: u32) -> Vec<(&TableDef, &TriggerDef, &[u64])> {
        let mut found = Vec::new();
        for table in self.tables.values() {
            for trigger in &table.triggers {
                for insert in trigger.inserts.iter().filter(|insert| insert.table == id) {
                    found.push((&**table, trigger, &insert.fields[..]));
                }
            }
        }
        found
    }

    pub fn references(&self, id: u32) -> Vec<(&TableDef, &ForeignKeyDef)> {
        let mut found = Vec::new();
        for table in self.tables.values() {
            for key in table.foreign_keys.iter().filter(|key| key.table == id) {
                found.push((&**table, key));
            }
        }
        found
    }

    pub fn tree_ids(&self) -> BTreeSet<u32> {
        self.tables.values().flat_map(|t| t.trees()).collect()
    }

    pub fn is_known(table: &TableDef, fields: &[u64]) -> bool {
        let known = table.schema().ids();
        fields.iter().all(|id| known.contains(id))
    }
}
