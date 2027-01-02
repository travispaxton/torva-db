use std::collections::BTreeSet;
use std::sync::Arc;

use super::keys::{Fail, KeyMap, KeySet, key_set};
use super::state::check_bound;
use crate::catalog::{Column, IndexDef, Schema};
use crate::codec::{Field, normal};
use crate::computed::function_version;
use crate::errors::{Failure, Kind, Outcome};
use crate::number::Number;
use crate::settings::{Step, reached, settings};
use crate::sql::expression::Datum;
use crate::storage::{Key, Point, Range, Scan, Side, Tree};
use crate::text::words;
use crate::value::{Type, Value, shown_key};
use crate::{Result, invalid};

pub struct IndexState {
    pub name: String,
    pub unique: bool,
    pub text: bool,
    pub tree: Arc<Tree>,
    pub indexed: Vec<Column>,
    pub fields: Vec<Column>,
    outdated: String,
    key: Vec<usize>,
    unique_length: usize,
}

fn index_columns(index: &IndexDef, schema: &Schema) -> Vec<Column> {
    let mut ids: Vec<u64> = Vec::new();
    for id in index.fields.iter().chain(&schema.primary_key) {
        if !ids.contains(id) {
            ids.push(*id);
        }
    }
    let found = ids.iter().filter_map(|id| schema.column(*id));
    found.cloned().collect()
}

fn physical(columns: &[Column]) -> Vec<Type> {
    let mut types = Vec::new();
    for column in columns {
        if column.field.nullable {
            types.push(Type::Bool);
        }
        types.push(column.stored().ty);
    }
    types
}

pub fn tree_fields(index: &IndexDef, schema: &Schema) -> Vec<Field> {
    let types = if index.tokenizer.is_empty() {
        physical(&index_columns(index, schema))
    } else {
        let key: Vec<_> = schema.key_columns().into_iter().cloned().collect();
        let mut types = vec![Type::String];
        types.extend(physical(&key));
        types
    };
    let made = (0..).zip(types).map(|(id, ty): (u64, _)| Field {
        id,
        name: id.to_string(),
        ty,
        nullable: false,
    });
    made.collect()
}

fn outdated(index: &IndexDef, indexed: &[Column]) -> Outcome<String> {
    let functions = function_version(indexed)?;
    let tokenizer = if index.tokenizer.is_empty() {
        String::new()
    } else {
        settings().tokenizer()
    };
    let versions = [(&index.tokenizer, tokenizer), (&index.functions, functions)];
    let changed = versions
        .into_iter()
        .find(|(built, needed)| *built != needed);
    Ok(changed.map_or_else(String::new, |(built, needed)| {
        format!("{} was built with {built}, not {needed}", index.name)
    }))
}

fn zero(ty: Type) -> Datum {
    match ty {
        Type::Bool => Value::Bool(false),
        Type::Int { .. } => Value::Int(0),
        Type::Float32 | Type::Float64 => Value::Float(0.0),
        Type::Decimal { .. } => Value::Decimal(Number::from(0)),
        Type::Date => Value::Date(0),
        Type::Time => Value::Time(0),
        Type::Timestamp => Value::Timestamp(0),
        Type::String => Value::String("".into()),
        Type::Bytes => Value::Bytes(Vec::new().into()),
    }
}

pub fn between(lower: Key, upper: Key) -> Range {
    let point = |key, side| Some(Point { key, side });
    Range {
        lower: point(lower, Side::Before),
        upper: point(upper, Side::After),
        reverse: false,
    }
}

impl IndexState {
    pub fn new(index: &IndexDef, schema: &Schema, tree: Arc<Tree>) -> Outcome<Self> {
        let indexed = index.fields.iter().filter_map(|id| schema.column(*id));
        let indexed: Vec<_> = indexed.cloned().collect();
        let fields = index_columns(index, schema);
        let key = schema.primary_key.iter().map(|id| {
            let place = fields.iter().position(|column| column.field.id == *id);
            place.unwrap_or_default()
        });
        Ok(IndexState {
            name: index.name.clone(),
            unique: index.unique,
            text: !index.tokenizer.is_empty(),
            tree,
            outdated: outdated(index, &indexed)?,
            key: key.collect(),
            unique_length: physical(&indexed).len(),
            indexed,
            fields,
        })
    }

    pub fn check_version(&self) -> Outcome<()> {
        reached(Step::Index)?;
        if self.outdated.is_empty() {
            return Ok(());
        }
        let message = format!("{}; drop and recreate it", self.outdated);
        Err(Failure::new(Kind::IndexOutdated, message))
    }

    pub fn covers(&self, name: &str) -> bool {
        let mut fields = self.fields.iter();
        fields.any(|column| column.name() == name && !column.field.ty.is_float())
    }

    fn key(&self, values: &[Datum]) -> Result<Vec<Datum>> {
        let mut key = Vec::new();
        for (column, value) in self.fields.iter().zip(values) {
            let (name, nullable) = (column.name(), column.field.nullable);
            if value.is_null() && !nullable {
                return invalid(format!("{name} cannot be null"));
            }
            if matches!(value, Value::Float(value) if value.is_nan()) {
                return invalid(format!("NaN cannot be indexed: {name}"));
            }
            if nullable {
                key.push(Value::Bool(!value.is_null()));
            }
            key.push(if value.is_null() {
                zero(column.stored().ty)
            } else {
                value.clone()
            });
        }
        Ok(key)
    }

    pub fn row_keys(&self, values: &[Datum]) -> Outcome<Vec<Key>> {
        self.check_version()?;
        if !self.text {
            return Ok(vec![self.key(values)?.into()]);
        }
        let mut found = BTreeSet::new();
        for value in &values[..self.indexed.len()] {
            if let Value::String(text) = value {
                found.extend(words(text));
            }
        }
        let key = self.key.iter().map(|place| values[*place].clone());
        let key: Vec<_> = key.collect();
        let made = found.into_iter().map(|word| {
            let word = Value::String(word.into());
            [word].into_iter().chain(key.iter().cloned()).collect()
        });
        Ok(made.collect())
    }

    pub fn bound(&self, values: &[Datum]) -> Result<Key> {
        check_bound(values.len(), self.fields.len())?;
        let mut given = Vec::new();
        for (column, value) in self.fields.iter().zip(values) {
            given.push(match value {
                Value::Null => Value::Null,
                Value::Float(number) if number.is_nan() => value.clone(),
                value => normal(&column.stored(), value)?,
            });
        }
        Ok(self.key(&given)?.into())
    }

    pub fn row(&self, key: &Key) -> Vec<Datum> {
        let mut parts = key.iter();
        let mut next = || parts.next().cloned().unwrap_or(Value::Null);
        let mut row = Vec::new();
        for column in &self.fields {
            let present = !column.field.nullable || next() == Value::Bool(true);
            let value = next();
            row.push(if present { value } else { Value::Null });
        }
        row
    }

    pub fn row_key(&self, row: &[Datum]) -> Key {
        self.key.iter().map(|place| row[*place].clone()).collect()
    }

    fn unique_prefix(&self, key: &Key) -> Option<Key> {
        let row = self.row(key);
        let values = &row[..self.indexed.len()];
        let missing = values.iter().any(Datum::is_null);
        (!missing).then(|| key[..self.unique_length].into())
    }

    fn duplicate(&self, key: &Key) -> Failure {
        let row = self.row(key);
        let shown = self.indexed.iter().zip(row);
        let shown: Vec<_> = shown.map(|(column, value)| column.shown(value)).collect();
        let message = format!("{}: {}", self.name, shown_key(&shown));
        Failure::new(Kind::DuplicateKey, message)
    }

    pub fn check_added(&self, added: &KeyMap<Key>, removed: &KeySet, fail: Fail) -> Outcome<()> {
        let mut seen: KeyMap<Key> = KeyMap::default();
        for (key, row) in added.iter() {
            let Some(prefix) = self.unique_prefix(key) else {
                continue;
            };
            let mut taken = false;
            let range = between(prefix.clone(), prefix.clone());
            for existing in self.tree.snapshot().scan(range) {
                if !removed.contains(&existing?.key) {
                    taken = true;
                    break;
                }
            }
            let first = seen.get(&prefix);
            if taken || first.is_some() {
                let winner = if taken { None } else { first };
                fail(row, self.duplicate(key), winner)?;
            }
            seen.entry(&prefix, || row.clone());
        }
        Ok(())
    }

    pub fn check_all(&self) -> Outcome<()> {
        let mut previous: Option<Key> = None;
        for entry in self.tree.snapshot().scan(Range::default()) {
            let key = entry?.key;
            let prefix = self.unique_prefix(&key);
            if prefix.is_some() && prefix == previous {
                return Err(self.duplicate(&key));
            }
            previous = prefix;
        }
        Ok(())
    }

    pub fn search(&self, text: &str) -> Outcome<Search> {
        self.check_version()?;
        let wanted: BTreeSet<_> = words(text).into_iter().collect();
        let mut wanted = wanted.into_iter();
        let Some(first) = wanted.next() else {
            let message = "A search requires at least one word";
            return Err(Failure::Value(message.into()));
        };
        let snapshot = self.tree.snapshot();
        let first: Key = [Value::String(first.into())].into();
        Ok(Search {
            found: snapshot.scan(between(first.clone(), first)),
            snapshot,
            others: wanted.collect(),
        })
    }
}

pub struct Search {
    found: Scan,
    snapshot: crate::storage::Snapshot,
    others: Vec<String>,
}

impl Search {
    fn matches(&self, key: &[Datum]) -> Outcome<bool> {
        for word in &self.others {
            let word = Value::String(word.clone().into());
            let wanted = [word].into_iter().chain(key.iter().cloned());
            if self.snapshot.find(&wanted.collect())?.is_none() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl Iterator for Search {
    type Item = Outcome<Key>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let entry = match self.found.next()? {
                Ok(entry) => entry,
                Err(e) => return Some(Err(e.into())),
            };
            let key = &entry.key[1..];
            match self.matches(key) {
                Ok(true) => return Some(Ok(key.into())),
                Ok(false) => {}
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

pub fn no_index<T>(message: impl Into<String>) -> Outcome<T> {
    Err(Failure::new(Kind::IndexNotFound, message))
}

pub fn removed_keys(before: &KeySet, after: &KeyMap<Key>) -> KeySet {
    let gone = before.keys().filter(|key| !after.contains(key));
    key_set(gone.cloned())
}
