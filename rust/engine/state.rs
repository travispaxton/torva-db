use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::database::Database;
use super::index::{IndexState, between, no_index, removed_keys};
use super::keys::{Fail, KeyMap, KeySet, has_null, key_set};
use crate::access::Rules;
use crate::catalog::{Catalog, Column, ForeignKeyDef, Schema, TableDef};
use crate::codec::{Field, RecordCodec, normal};
use crate::computed::Computed;
use crate::errors::{Failure, Kind, Outcome};
use crate::settings::{Step, reached};
use crate::sql::expression::{Datum, stored};
use crate::storage::{DELETED, Entry, Key, Range, Snapshot, Tree};
use crate::value::{Value, shown_key};
use crate::{Error, Result, invalid};

pub const PRESENT: u32 = 1;

pub type Record = Vec<Datum>;
pub type Found = (u32, Arc<[u8]>);
pub type Find<'a> = &'a dyn Fn(u32, &Key) -> Outcome<Option<Found>>;
pub type States = BTreeMap<u32, Arc<TableState>>;
pub type Trees = BTreeMap<u32, Arc<Tree>>;
pub type Slot = Result<Datum>;

#[derive(Clone, Debug, Default)]
pub struct Given {
    pub slots: Vec<Option<Slot>>,
    pub computed: Vec<String>,
    pub unknown: BTreeSet<String>,
    pub wrong: Option<Error>,
}

impl Given {
    pub fn wrong(e: Error) -> Self {
        Given {
            wrong: Some(e),
            ..Given::default()
        }
    }

    pub fn over(mut self, record: Record) -> Self {
        let slots = record.into_iter().zip(self.slots.drain(..));
        self.slots = slots.map(|(old, new)| new.or(Some(Ok(old)))).collect();
        self
    }
}

impl From<Record> for Given {
    fn from(record: Record) -> Self {
        Given {
            slots: record.into_iter().map(|value| Some(Ok(value))).collect(),
            ..Given::default()
        }
    }
}

struct Version {
    codec: RecordCodec,
    places: Vec<Option<usize>>,
}

pub struct TableState {
    pub table: Arc<TableDef>,
    pub full_name: String,
    pub tree: Arc<Tree>,
    pub indexes: Vec<Arc<IndexState>>,
    pub stored: Vec<Column>,
    pub computed: Vec<Computed>,
    pub key: Vec<usize>,
    pub key_columns: Vec<Column>,
    pub rules: Option<Rules>,
    packed: RecordCodec,
    fields: Vec<Field>,
    values: Vec<usize>,
    codec: RecordCodec,
    versions: Vec<Version>,
}

fn value_columns(schema: &Schema) -> Vec<&Column> {
    let columns = schema.columns.iter();
    let kept = columns.filter(|c| !c.is_computed() && !schema.primary_key.contains(&c.field.id));
    kept.collect()
}

fn value_codec(schema: &Schema) -> Result<RecordCodec> {
    let columns = value_columns(schema).into_iter();
    RecordCodec::new(columns.map(Column::stored).collect())
}

pub fn check_bound(count: usize, limit: usize) -> Result<()> {
    if (1..=limit).contains(&count) {
        return Ok(());
    }
    invalid(format!("A key bound requires 1 to {limit} values"))
}

fn missing_row(what: String, key: &[Datum]) -> Failure {
    let message = format!("{what} refers to a missing row: {}", shown_key(key));
    Failure::new(Kind::CorruptionError, message)
}

impl TableState {
    pub fn new(table: &Arc<TableDef>, trees: &Trees, catalog: &Catalog) -> Outcome<Self> {
        let schema = table.schema();
        let tree = |id: u32| match trees.get(&id) {
            Some(tree) => Ok(tree.clone()),
            None => {
                let message = format!("{} has no files", table.name);
                Err(Failure::new(Kind::CorruptionError, message))
            }
        };
        let indexes = table.indexes.iter().map(|index| {
            let made = IndexState::new(index, schema, tree(index.id)?)?;
            Ok(Arc::new(made))
        });
        let stored = schema.columns.iter().filter(|c| !c.is_computed());
        let stored: Vec<_> = stored.cloned().collect();
        let place = |id: u64| stored.iter().position(|c| c.field.id == id);
        let versions = table.schemas.iter().map(|old| {
            let columns = value_columns(old);
            let place = |c: &Column| columns.iter().position(|o| o.field.id == c.field.id);
            Ok(Version {
                codec: value_codec(old)?,
                places: stored.iter().map(place).collect(),
            })
        });
        let values = value_columns(schema).into_iter();
        Ok(TableState {
            tree: tree(table.id)?,
            full_name: catalog.full_name(table),
            indexes: indexes.collect::<Outcome<_>>()?,
            computed: catalog.computed(table)?,
            key: schema
                .primary_key
                .iter()
                .filter_map(|id| place(*id))
                .collect(),
            key_columns: schema.key_columns().into_iter().cloned().collect(),
            rules: catalog.rules(table)?,
            packed: RecordCodec::new(
                schema
                    .key_columns()
                    .into_iter()
                    .map(Column::stored)
                    .collect(),
            )?,
            fields: stored.iter().map(Column::stored).collect(),
            values: values.filter_map(|c| place(c.field.id)).collect(),
            codec: value_codec(schema)?,
            versions: versions.collect::<Result<_>>()?,
            table: table.clone(),
            stored,
        })
    }

    pub fn id(&self) -> u32 {
        self.table.id
    }

    pub fn schema(&self) -> &Schema {
        self.table.schema()
    }

    pub fn place(&self, id: u64) -> Option<usize> {
        self.stored.iter().position(|c| c.field.id == id)
    }

    pub fn named(&self, name: &str) -> Option<usize> {
        self.stored.iter().position(|c| c.name() == name)
    }

    pub fn key_of(&self, values: &[Datum]) -> Result<Key> {
        if values.len() != self.key_columns.len() {
            return invalid("Incorrect composite key arity");
        }
        let pairs = self.key_columns.iter().zip(values);
        pairs.map(|(c, value)| normal(&c.stored(), value)).collect()
    }

    pub fn packed_key(&self, key: &[Datum]) -> Result<Vec<u8>> {
        self.packed.encode(key)
    }

    pub fn unpacked_key(&self, key: &[u8]) -> Result<Key> {
        let values = self.packed.decode(key)?;
        let values: Vec<_> = values.into_iter().map(Value::into_owned).collect();
        self.key_of(&values)
    }

    pub fn shown_key(&self, key: &[Datum]) -> Vec<Datum> {
        let pairs = self.key_columns.iter().zip(key);
        pairs.map(|(c, value)| c.shown(value.clone())).collect()
    }

    pub fn bound(&self, values: &[Datum]) -> Result<Key> {
        check_bound(values.len(), self.key_columns.len())?;
        let pairs = self.key_columns.iter().zip(values);
        pairs.map(|(c, value)| normal(&c.stored(), value)).collect()
    }

    pub fn shown(&self, record: &[Datum]) -> Record {
        let pairs = self.stored.iter().zip(record);
        pairs.map(|(c, value)| c.shown(value.clone())).collect()
    }

    fn filled(&self, given: &Given) -> Result<Vec<Slot>> {
        if let Some(e) = &given.wrong {
            return Err(e.clone());
        }
        let mut slots = given.slots.iter();
        let mut values = Vec::new();
        for column in self.schema().columns.iter() {
            let (name, id) = (column.name(), column.field.id);
            if column.is_computed() {
                if given.computed.iter().any(|other| other == name) {
                    return invalid(format!("{name} is computed and cannot be set"));
                }
                continue;
            }
            values.push(match (slots.next(), self.table.defaults.get(&id)) {
                (Some(Some(slot)), _) => slot.clone(),
                (_, Some(default)) => Ok(default.clone()),
                (_, None) if column.field.nullable => Ok(Value::Null),
                (_, None) => return invalid(format!("Missing value for column: {name}")),
            });
        }
        if !given.unknown.is_empty() {
            let unknown: Vec<_> = given.unknown.iter().cloned().collect();
            return invalid(format!("Unknown columns: {}", unknown.join(", ")));
        }
        Ok(values)
    }

    pub fn completed(&self, given: &Given) -> Result<Record> {
        let values = self.fields.iter().zip(self.filled(given)?);
        let made = values.map(|(field, slot)| match slot? {
            Value::Null if field.nullable => Ok(Value::Null),
            Value::Null => invalid(format!("{} cannot be null", field.name)),
            value => stored(field, value),
        });
        made.collect()
    }

    pub fn encode(&self, given: &Given) -> Result<Entry> {
        let mut slots = self.filled(given)?;
        let mut take = |place: &usize| std::mem::replace(&mut slots[*place], Ok(Value::Null));
        let key = self.key.iter().map(&mut take).collect::<Result<Vec<_>>>()?;
        let key = self.key_of(&key)?;
        let values = self.values.iter().map(&mut take);
        let values = values.collect::<Result<Vec<_>>>()?;
        Ok(Entry {
            key,
            version: self.schema().id,
            value: self.codec.encode(&values)?.into(),
        })
    }

    pub fn row_key(&self, record: &[Datum]) -> Result<Key> {
        let values = self.key.iter().map(|place| record[*place].clone());
        self.key_of(&values.collect::<Vec<_>>())
    }

    fn read(&self, entry: &Entry, needed: impl Fn(usize) -> bool) -> Outcome<Record> {
        let version = self.versions.get((entry.version as usize).wrapping_sub(1));
        let Some(version) = version else {
            let message = format!("Unknown schema version of {}", self.table.name);
            return Err(Failure::new(Kind::CorruptionError, message));
        };
        let mut record = vec![Value::Null; self.stored.len()];
        for (value, place) in entry.key.iter().zip(&self.key) {
            record[*place] = value.clone();
        }
        for place in self.values.iter().copied().filter(|place| needed(*place)) {
            let field = &self.fields[place];
            let value = match version.places[place] {
                Some(i) => version.codec.get(&entry.value, i)?.into_owned(),
                None => {
                    let default = self.table.defaults.get(&field.id);
                    default.cloned().unwrap_or(Value::Null)
                }
            };
            if value.is_null() && !field.nullable {
                return Err(Failure::Value(format!("{} cannot be null", field.name)));
            }
            record[place] = value;
        }
        Ok(record)
    }

    pub fn decode(&self, entry: &Entry) -> Outcome<Record> {
        self.read(entry, |_| true)
    }

    pub fn required(&self, entry: &Entry, places: &[usize]) -> Outcome<()> {
        self.read(entry, |place| places.contains(&place))?;
        Ok(())
    }

    pub fn upgrade(&self, entry: Entry) -> Outcome<Entry> {
        if entry.version == DELETED || entry.version == self.schema().id {
            return Ok(entry);
        }
        Ok(self.encode(&self.decode(&entry)?.into())?)
    }

    pub fn any_index(&self, name: &str) -> Outcome<&Arc<IndexState>> {
        let found = self.indexes.iter().find(|index| index.name == name);
        found.map_or_else(|| no_index(name), Ok)
    }

    pub fn index(&self, name: &str) -> Outcome<&Arc<IndexState>> {
        let index = self.any_index(name)?;
        if index.text {
            return no_index(format!("{name} is a text index; use search"));
        }
        index.check_version()?;
        Ok(index)
    }

    pub fn text_index(&self, name: &str) -> Outcome<&Arc<IndexState>> {
        let index = self.any_index(name)?;
        if index.text {
            return Ok(index);
        }
        no_index(format!("{name} is not a text index"))
    }

    pub fn foreign_key_index(&self, key: &ForeignKeyDef) -> Outcome<Option<&Arc<IndexState>>> {
        let id = self.table.lookup_tree(&key.fields);
        if id == Some(self.id()) {
            return Ok(None);
        }
        let mut indexes = self.indexes.iter();
        match indexes.find(|index| !index.text && Some(index.tree.id()) == id) {
            Some(index) => Ok(Some(index)),
            None => {
                let message = format!("{}.{} has no index", self.table.name, key.name);
                Err(Failure::new(Kind::CorruptionError, message))
            }
        }
    }

    pub fn reference_of(&self, key: &ForeignKeyDef, record: &[Datum]) -> Option<Key> {
        let places = key.fields.iter().filter_map(|id| self.place(*id));
        let values: Key = places.map(|place| record[place].clone()).collect();
        (!has_null(&values)).then_some(values)
    }

    pub fn reference(&self, key: &ForeignKeyDef, entry: &Entry) -> Outcome<Option<Key>> {
        let places = key.fields.iter().filter_map(|id| self.place(*id));
        let places: Vec<_> = places.collect();
        let record = self.read(entry, |place| places.contains(&place))?;
        Ok(self.reference_of(key, &record))
    }

    pub fn referencing(&self, foreign_key: &ForeignKeyDef, key: &Key) -> Outcome<Vec<Entry>> {
        reached(Step::Reference)?;
        let Some(index) = self.foreign_key_index(foreign_key)? else {
            let prefix = self.bound(key)?;
            let found = self.tree.snapshot().scan(between(prefix.clone(), prefix));
            return Ok(found.collect::<crate::storage::Result<_>>()?);
        };
        let (prefix, live) = (index.bound(key)?, self.tree.snapshot());
        let mut entries = Vec::new();
        for found in index.tree.snapshot().scan(between(prefix.clone(), prefix)) {
            let child = index.row_key(&index.row(&found?.key));
            let Some((version, value)) = live.find(&child)? else {
                return Err(missing_row(format!("Index {}", index.name), &child));
            };
            entries.push(Entry {
                key: child,
                version,
                value,
            });
        }
        Ok(entries)
    }

    pub fn find(&self, key: &Key) -> Outcome<Option<Entry>> {
        let found = self.tree.snapshot().find(key)?;
        Ok(found.map(|(version, value)| Entry {
            key: key.clone(),
            version,
            value,
        }))
    }
}

pub fn deleted(key: Key) -> Entry {
    Entry {
        key,
        version: DELETED,
        value: Arc::from([]),
    }
}

fn present(key: Key) -> Entry {
    Entry {
        key,
        version: PRESENT,
        value: Arc::from([]),
    }
}

#[derive(Clone)]
pub struct World {
    pub database: Database,
    pub catalog: Arc<Catalog>,
    pub states: Arc<States>,
}

pub struct Frozen(BTreeMap<u32, Snapshot>);

impl Frozen {
    pub fn find(&self, table: u32, key: &Key) -> Outcome<Option<Found>> {
        match self.0.get(&table) {
            Some(snapshot) => Ok(snapshot.find(key)?),
            None => Ok(None),
        }
    }
}

impl World {
    pub fn state(&self, id: u32) -> Outcome<&Arc<TableState>> {
        let found = self.states.get(&id);
        found.ok_or_else(|| Failure::new(Kind::TableNotFound, "The table was dropped"))
    }

    pub fn live(&self, table: u32, key: &Key) -> Outcome<Option<Found>> {
        Ok(self.state(table)?.tree.snapshot().find(key)?)
    }

    pub fn frozen(&self, tables: impl IntoIterator<Item = u32>) -> Outcome<Frozen> {
        let snapshots = tables.into_iter().map(|id| {
            let snapshot = self.state(id)?.tree.snapshot();
            Ok((id, snapshot))
        });
        Ok(Frozen(snapshots.collect::<Outcome<_>>()?))
    }

    pub fn index_changes(
        &self,
        state: &Arc<TableState>,
        entries: &[&Entry],
        find: Find,
        fail: Fail,
    ) -> Outcome<BTreeMap<u32, Vec<Entry>>> {
        let mut changes = BTreeMap::new();
        if state.indexes.is_empty() {
            return Ok(changes);
        }
        let mut columns: Vec<String> = Vec::new();
        for column in state.indexes.iter().flat_map(|index| &index.fields) {
            if !columns.iter().any(|name| name == column.name()) {
                columns.push(column.name().into());
            }
        }
        let decoder = Decoder::new(self, state, &columns)?;
        let (mut old, mut new): (Vec<Record>, KeyMap<Record>) = Default::default();
        for entry in entries {
            if let Some(found) = state.find(&entry.key)? {
                old.push(decoder.decode(&found, &|id, key| self.live(id, key))?);
            }
            if entry.version != DELETED {
                new.insert(entry.key.clone(), decoder.decode(entry, find)?);
            }
        }
        for index in &state.indexes {
            let places = index
                .fields
                .iter()
                .filter_map(|column| columns.iter().position(|name| name == column.name()));
            let places: Vec<_> = places.collect();
            let values = |row: &Record| -> Record {
                places.iter().map(|place| row[*place].clone()).collect()
            };
            let mut before = KeySet::default();
            for row in &old {
                for key in index.row_keys(&values(row))? {
                    before.insert(key, ());
                }
            }
            let mut after: KeyMap<Key> = KeyMap::default();
            for (row_key, row) in new.iter() {
                match index.row_keys(&values(row)) {
                    Ok(keys) => {
                        for key in keys {
                            after.insert(key, row_key.clone());
                        }
                    }
                    Err(e @ Failure::Value(_)) => fail(row_key, e, None)?,
                    Err(e) => return Err(e),
                }
            }
            let added = after.iter().filter(|(key, _)| !before.contains(key));
            let added: KeyMap<Key> = added.map(|(k, row)| (k.clone(), row.clone())).collect();
            let removed = removed_keys(&before, &after);
            if index.unique {
                index.check_added(&added, &removed, fail)?;
            }
            let removed = removed.keys().cloned().map(deleted);
            let added = added.keys().cloned().map(present);
            changes.insert(index.tree.id(), removed.chain(added).collect());
        }
        Ok(changes)
    }

    pub fn index_entries(
        &self,
        state: &Arc<TableState>,
        index: &IndexState,
    ) -> Outcome<Vec<Entry>> {
        self.index_keys(state, index, |keys| {
            index.tree.put(keys.into_iter().map(present));
        })?;
        let made = index.tree.snapshot().changed();
        Ok(made.collect::<crate::storage::Result<_>>()?)
    }

    pub fn index_keys(
        &self,
        state: &Arc<TableState>,
        index: &IndexState,
        mut each: impl FnMut(Vec<Key>),
    ) -> Outcome<()> {
        let columns = index.fields.iter().map(|c| c.name().to_string());
        let decoder = Decoder::new(self, state, &columns.collect::<Vec<_>>())?;
        for entry in state.tree.snapshot().scan(Range::default()) {
            let row = decoder.decode(&entry?, &|id, key| self.live(id, key))?;
            each(index.row_keys(&row)?);
        }
        Ok(())
    }
}

enum Source {
    Stored(usize),
    Computed(usize),
}

struct ParentRow {
    alias: String,
    own: Vec<usize>,
    table: u32,
    names: Vec<String>,
    decoder: Decoder,
}

type Places = Vec<(Option<usize>, Vec<usize>)>;

pub struct Decoder {
    state: Arc<TableState>,
    columns: Vec<Source>,
    needed: Vec<bool>,
    parents: Vec<ParentRow>,
    computed: Vec<(usize, Places)>,
}

impl Decoder {
    pub fn new(world: &World, state: &Arc<TableState>, columns: &[String]) -> Outcome<Self> {
        let mut made = Decoder {
            state: state.clone(),
            columns: Vec::new(),
            needed: vec![false; state.stored.len()],
            parents: Vec::new(),
            computed: Vec::new(),
        };
        let mut used: BTreeMap<&str, BTreeSet<&String>> = BTreeMap::new();
        for name in columns {
            if let Some(place) = state.named(name) {
                made.needed[place] = true;
                made.columns.push(Source::Stored(place));
                continue;
            }
            let mut computed = state.computed.iter();
            let Some(place) = computed.position(|c| c.column().name() == name) else {
                return Err(Failure::Value(format!("Unknown column: {name}")));
            };
            for (alias, names) in &state.computed[place].sources {
                used.entry(alias).or_default().extend(names);
            }
            let known = made.computed.iter().position(|(other, _)| *other == place);
            made.columns.push(Source::Computed(known.unwrap_or_else(|| {
                made.computed.push((place, Vec::new()));
                made.computed.len() - 1
            })));
        }
        for (alias, names) in used {
            if alias.is_empty() {
                let places = names.into_iter().filter_map(|name| state.named(name));
                places.for_each(|place| made.needed[place] = true);
                continue;
            }
            let key = state.table.foreign_key(alias)?;
            let own = key.fields.iter().filter_map(|id| state.place(*id));
            let own: Vec<_> = own.collect();
            own.iter().for_each(|place| made.needed[*place] = true);
            let names: Vec<_> = names.into_iter().cloned().collect();
            made.parents.push(ParentRow {
                alias: alias.into(),
                own,
                table: key.table,
                decoder: Decoder::new(world, world.state(key.table)?, &names)?,
                names,
            });
        }
        for (place, sources) in &mut made.computed {
            for (alias, names) in &state.computed[*place].sources {
                let parent = made
                    .parents
                    .iter()
                    .position(|parent| parent.alias == *alias);
                let find = |name: &String| match parent {
                    None => state.named(name),
                    Some(at) => made.parents[at].names.iter().position(|n| n == name),
                };
                sources.push((parent, names.iter().filter_map(find).collect()));
            }
        }
        Ok(made)
    }

    pub fn tables(&self) -> impl Iterator<Item = u32> {
        self.parents.iter().map(|parent| parent.table)
    }

    fn parent(&self, parent: &ParentRow, record: &[Datum], find: Find) -> Outcome<Option<Record>> {
        let key: Key = parent
            .own
            .iter()
            .map(|place| record[*place].clone())
            .collect();
        if has_null(&key) {
            return Ok(None);
        }
        let Some((version, value)) = find(parent.table, &key)? else {
            let what = format!("{}.{}", self.state.table.name, parent.alias);
            return Err(missing_row(what, &key));
        };
        let entry = Entry {
            key,
            version,
            value,
        };
        let row = parent.decoder.decode(&entry, find)?;
        let columns = &parent.decoder;
        Ok(Some(columns.shown(row)))
    }

    fn column(&self, source: &Source) -> &Column {
        match source {
            Source::Stored(place) => &self.state.stored[*place],
            Source::Computed(at) => self.state.computed[self.computed[*at].0].column(),
        }
    }

    pub fn shown(&self, row: Record) -> Record {
        let pairs = self.columns.iter().zip(row);
        pairs
            .map(|(c, value)| self.column(c).shown(value))
            .collect()
    }

    pub fn decode(&self, entry: &Entry, find: Find) -> Outcome<Record> {
        let record = self.state.read(entry, |place| self.needed[place])?;
        let mut parents = Vec::new();
        for parent in &self.parents {
            parents.push(self.parent(parent, &record, find)?);
        }
        let own = if self.computed.is_empty() {
            Vec::new()
        } else {
            self.state.shown(&record)
        };
        let mut computed = Vec::new();
        for (place, sources) in &self.computed {
            let rows = sources.iter().map(|(parent, places)| {
                let row = match parent {
                    None => &own,
                    Some(at) => parents[*at].as_ref()?,
                };
                Some(places.iter().map(|place| row[*place].clone()).collect())
            });
            computed.push(self.state.computed[*place].value(rows.collect())?);
        }
        let made = self.columns.iter().map(|source| match source {
            Source::Stored(place) => record[*place].clone(),
            Source::Computed(at) => computed[*at].clone(),
        });
        Ok(made.collect())
    }
}

pub fn keys_of(entries: &[Entry]) -> KeySet {
    key_set(entries.iter().map(|entry| entry.key.clone()))
}
