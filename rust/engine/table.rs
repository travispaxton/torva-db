use std::collections::BTreeMap;
use std::sync::Arc;

use super::database::Database;
use super::fire::{check_unchanged, fire, fire_deletes};
use super::guard::At;
use super::keys::{KeyMap, has_null, key_set};
use super::report::Report;
use super::scan::{KeyRange, Request, Rows, expired, scan, search};
use super::state::{Decoder, Given, Record, TableState, World, deleted};
use super::writing::Writing;
use crate::access::{CREATE, DELETE, EDIT, VIEW};
use crate::catalog::{CATALOG, Column, next_number};
use crate::errors::{Failure, Kind, Outcome, RowError};
use crate::sql::expression::Datum;
use crate::storage::{Entry, Key};
use crate::trigger::{Event, Timing};
use crate::value::{TIMESTAMPS, Value, shown_key};

type Prepared = (usize, Option<Record>, Record);

const SAVE_ATTEMPTS: usize = 3;

pub type ShownKey = Vec<Datum>;
pub type Keys = BTreeMap<usize, ShownKey>;
pub type GivenRows = BTreeMap<usize, Given>;
pub type GivenKey = crate::Result<Vec<Datum>>;
type Targets = BTreeMap<usize, (Key, Given)>;
type Last = BTreeMap<u64, i128>;

#[derive(Clone, PartialEq, Debug)]
pub struct Saved {
    pub key: Option<ShownKey>,
    pub errors: Vec<RowError>,
}

#[derive(Clone)]
pub struct Table {
    pub database: Database,
    pub id: u32,
    owned: bool,
}

fn is_refusal(e: &Failure) -> bool {
    e.is_a(Kind::AccessDenied) || e.is_a(Kind::DuplicateKey)
}

fn duplicate(state: &TableState, key: &Key) -> Failure {
    let shown = shown_key(&state.shown_key(key));
    Failure::new(Kind::DuplicateKey, format!("{}: {shown}", state.table.name))
}

fn number(state: &TableState, place: usize, value: &Datum) -> crate::Result<i128> {
    if let Value::Int(value) = value {
        return Ok(*value);
    }
    let column = &state.stored[place];
    let kind = if column.mask.is_empty() {
        "an integer"
    } else {
        "a string"
    };
    Err(crate::Error::Type(format!(
        "{} requires {kind}",
        column.name()
    )))
}

pub fn listed(keys: &Keys) -> Outcome<Vec<ShownKey>> {
    Ok(keys.values().cloned().collect())
}

impl Table {
    pub fn new(database: &Database, id: u32) -> Self {
        Table {
            database: database.clone(),
            id,
            owned: false,
        }
    }

    pub(super) fn owned(database: &Database, id: u32) -> Self {
        Table {
            owned: true,
            ..Table::new(database, id)
        }
    }

    pub(super) fn is_owned(&self) -> bool {
        self.owned
    }

    pub fn state(&self) -> Outcome<Arc<TableState>> {
        Ok(self.opened()?.1)
    }

    pub fn opened(&self) -> Outcome<(World, Arc<TableState>)> {
        self.database.check(false)?;
        let world = self.database.world();
        let state = world.state(self.id)?.clone();
        Ok((world, state))
    }

    pub fn check_writable(&self) -> Outcome<()> {
        self.database.check(true)?;
        let world = self.database.world();
        match world.states.get(&self.id) {
            Some(state) if state.table.namespace == CATALOG && !self.owned => {
                let message = format!("The catalog schema is read-only: {}", state.full_name);
                Err(Failure::new(Kind::ReadOnlyTable, message))
            }
            _ => Ok(()),
        }
    }

    fn writable(&self) -> Outcome<(World, Arc<TableState>)> {
        self.check_writable()?;
        self.opened()
    }

    pub fn estimated_rows(&self) -> Outcome<u64> {
        self.database.managed(|| self.stored_rows())
    }

    pub fn stored_rows(&self) -> Outcome<u64> {
        Ok(self.state()?.tree.snapshot().rows())
    }

    pub fn get(&self, key: &[Datum], columns: &[String]) -> Outcome<Option<Record>> {
        self.database.exclusive(|| {
            let (world, state) = self.opened()?;
            let guard = self.guard()?;
            let reading = guard.map(|guard| guard.reading(columns, &[])).transpose()?;
            let Some(entry) = state.find(&state.key_of(key)?)? else {
                return Ok(None);
            };
            if let Some(reading) = &reading
                && !reading.sees(&entry)?
            {
                return Ok(None);
            }
            let decoder = Decoder::new(&world, &state, columns)?;
            let row = decoder.decode(&entry, &|table, key| world.live(table, key))?;
            let mut row = decoder.shown(row);
            if let Some(reading) = &reading {
                reading.mask(&entry, &mut row)?;
            }
            Ok(Some(row))
        })
    }

    pub fn scan(&self, request: Request) -> Outcome<Rows> {
        self.database.exclusive(|| {
            let (world, state) = self.opened()?;
            scan(&world, &state, request, self.guard()?.as_ref())
        })
    }

    pub fn search(&self, index: &str, text: &str, columns: &[String]) -> Outcome<Rows> {
        self.database.exclusive(|| {
            let (world, state) = self.opened()?;
            search(&world, &state, index, text, columns, self.guard()?.as_ref())
        })
    }

    pub fn parent(
        &self,
        reference: &[Datum],
        foreign_key: &str,
        columns: &[String],
    ) -> Outcome<Option<Record>> {
        self.database.exclusive(|| {
            let state = self.state()?;
            let parent = state.table.foreign_key(foreign_key)?.table;
            if has_null(reference) {
                return Ok(None);
            }
            Table::new(&self.database, parent).get(reference, columns)
        })
    }

    pub fn children(
        &self,
        key: &[Datum],
        child: &Table,
        foreign_key: &str,
        mut request: Request,
    ) -> Outcome<Rows> {
        self.database.exclusive(|| {
            let (state, other) = (self.state()?, child.state()?);
            let definition = other.table.foreign_key(foreign_key)?;
            if definition.table != self.id {
                let (name, parent) = (&other.full_name, &state.table.name);
                let message = format!("{name}.{foreign_key} does not reference {parent}");
                return Err(Failure::new(Kind::ForeignKeyNotFound, message));
            }
            let key = state.key_of(key)?;
            let links = other.schema().names(&definition.fields);
            if let Some(name) = &request.index {
                let index = other.index(name)?;
                let indexed = index.indexed.iter().map(|column| &column.field.id);
                if !indexed.take(definition.fields.len()).eq(&definition.fields) {
                    let message = format!("{name} does not start with {foreign_key}");
                    return Err(Failure::Value(message));
                }
            } else {
                let index = other.foreign_key_index(definition)?;
                if let (Some(index), Some(guard)) = (index, child.guard()?) {
                    let mut others = index.indexed.iter().map(Column::name);
                    request.by_key =
                        others.any(|name| guard.is_ruled(name) && !links.iter().any(|l| l == name));
                }
                request.index = index.map(|index| index.name.clone());
            }
            request.links = links;
            request.range = Some(KeyRange::prefix(key.to_vec()));
            child.scan(request)
        })
    }

    pub(super) fn expired(&self, now: i64) -> Outcome<Vec<Key>> {
        let state = self.state()?;
        let after = state.table.ttl.map_or(0, |ttl| ttl.microseconds);
        match now.checked_sub(after).filter(|at| TIMESTAMPS.contains(at)) {
            Some(until) => expired(&state, until),
            None => Ok(Vec::new()),
        }
    }

    pub(super) fn expire(&self, now: i64, due: &mut Vec<Key>) -> Outcome<bool> {
        let blocked = |e: &Failure| {
            matches!(e, Failure::Value(_) | Failure::Rejected(_))
                || [
                    Kind::ForeignKeyViolation,
                    Kind::DuplicateKey,
                    Kind::IndexOutdated,
                    Kind::TriggerFailed,
                ]
                .into_iter()
                .any(|kind| e.is_a(kind))
        };
        if due.is_empty() {
            return Ok(false);
        }
        let known = key_set(due.iter().cloned());
        let mut keys = self.expired(now)?;
        keys.retain(|key| known.contains(key));
        if keys.is_empty() {
            return Ok(false);
        }
        let before = due.len();
        let delete = |keys: &[Key]| {
            let keys = keys.iter().cloned().enumerate().collect();
            self.database
                .exclusive(|| self.delete_found(&keys, &mut Report::Strict, None))
        };
        let mut gone = Vec::new();
        match delete(&keys) {
            Ok(_) => gone = keys,
            Err(e) if blocked(&e) => {
                for key in keys {
                    match delete(std::slice::from_ref(&key)) {
                        Ok(_) => gone.push(key),
                        Err(e) if blocked(&e) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
            Err(e) => return Err(e),
        }
        let gone = key_set(gone);
        due.retain(|key| !gone.contains(key));
        Ok(due.len() < before)
    }

    fn last_values(&self, world: &World, state: &TableState) -> Last {
        let inner = self.database.inner();
        let last = |id: &u64| {
            let known = |values: &BTreeMap<(u32, u64), u64>| {
                values.get(&(self.id, *id)).copied().unwrap_or_default()
            };
            known(&world.catalog.last_values).max(known(&inner.generated))
        };
        let sequences = state.table.sequences.iter();
        sequences.map(|id| (*id, last(id).into())).collect()
    }

    fn prepared(&self, rows: Vec<Given>, report: &mut Report) -> Outcome<GivenRows> {
        let (world, state) = self.writable()?;
        let mut parsed = GivenRows::new();
        for (i, row) in rows.into_iter().enumerate() {
            let slots = state.stored.iter().zip(&row.slots);
            let refused = slots.filter(|(column, _)| !column.mask.is_empty());
            let refused = refused
                .filter_map(|(_, slot)| slot.as_ref()?.as_ref().err())
                .next();
            match refused {
                Some(e) => report.refused(i, e.clone().into())?,
                None => {
                    parsed.insert(i, row);
                }
            }
        }
        let mut last = self.last_values(&world, &state);
        let mut numbered = GivenRows::new();
        for (i, mut row) in parsed {
            match self.number(&state, &mut row, &mut last) {
                Ok(()) => {
                    numbered.insert(i, row);
                }
                Err(e) => report.refused(i, e)?,
            }
        }
        Ok(numbered)
    }

    fn number(&self, state: &TableState, row: &mut Given, last: &mut Last) -> Outcome<()> {
        if row.wrong.is_some() {
            return Ok(());
        }
        for (id, last) in last {
            let Some(place) = state.place(*id) else {
                continue;
            };
            let slot = &mut row.slots[place];
            let value = match slot {
                Some(slot) => number(state, place, &slot.clone()?)?,
                None => {
                    let next = next_number(&state.stored[place], *last)?;
                    let generated = &mut self.database.inner().generated;
                    generated.insert((self.id, *id), next as u64);
                    *slot = Some(Ok(Value::Int(next)));
                    next
                }
            };
            *last = value.max(*last);
        }
        Ok(())
    }

    fn encoded(
        &self,
        world: &World,
        state: &TableState,
        rows: &GivenRows,
        report: &mut Report,
    ) -> Outcome<(BTreeMap<usize, Entry>, Last)> {
        let mut last = self.last_values(world, state);
        let mut entries = BTreeMap::new();
        let mut encode = |row: &Given| -> crate::Result<Entry> {
            for (id, last) in &mut last {
                if let Some(place) = state.place(*id)
                    && let Some(Some(slot)) = row.slots.get(place)
                {
                    *last = number(state, place, &slot.clone()?)?.max(*last);
                }
            }
            state.encode(row)
        };
        for (i, row) in rows {
            match encode(row) {
                Ok(entry) => {
                    entries.insert(*i, entry);
                }
                Err(e) => report.refused(*i, e.into())?,
            }
        }
        report.check(false)?;
        Ok((entries, last))
    }

    fn before_put(
        &self,
        world: &World,
        state: &TableState,
        mut rows: GivenRows,
        replace: bool,
        report: &mut Report,
    ) -> Outcome<GivenRows> {
        let mut changes: Vec<(Event, Vec<Prepared>)> = Vec::new();
        for (i, given) in &rows {
            let made = state.completed(given).and_then(|row| {
                let key = if replace {
                    Some(state.row_key(&row)?)
                } else {
                    None
                };
                Ok((row, key))
            });
            let (row, key) = match made {
                Ok(made) => made,
                Err(e) => {
                    report.refused(*i, e.into())?;
                    continue;
                }
            };
            let found = match key {
                Some(key) => state.find(&key)?,
                None => None,
            };
            let old = found.map(|entry| state.decode(&entry)).transpose()?;
            let event = if old.is_none() {
                Event::Insert
            } else {
                Event::Update
            };
            match changes.iter_mut().find(|(other, _)| *other == event) {
                Some((_, rows)) => rows.push((*i, old, row)),
                None => changes.push((event, vec![(*i, old, row)])),
            }
        }
        report.check(false)?;
        for (event, found) in changes {
            let given = found
                .iter()
                .map(|(_, old, new)| (old.clone(), Some(new.clone())));
            match fire(world, state, event, given.collect()) {
                Ok(returned) => {
                    for ((i, _, row), new) in found.iter().zip(returned) {
                        if replace {
                            check_unchanged(state, row, &new)?;
                        }
                        rows.insert(*i, new.into());
                    }
                }
                Err(e) => report.rejected(e, |change| vec![found[change].0])?,
            }
        }
        report.check(false)?;
        Ok(rows)
    }

    fn put<R>(
        &self,
        mut rows: GivenRows,
        replace: bool,
        read: impl FnOnce(&Keys) -> Outcome<R>,
        report: &mut Report,
        writing: &mut Option<Writing>,
    ) -> Outcome<R> {
        let (world, state) = self.writable()?;
        if let Some(writing) = writing {
            Self::check_put(&world, &rows, replace, report, writing)?;
        }
        let fires = |event| state.table.fires(event, Timing::Before);
        if fires(Event::Insert) || replace && fires(Event::Update) {
            rows = self.before_put(&world, &state, rows, replace, report)?;
        }
        let (entries, last) = self.encoded(&world, &state, &rows, report)?;
        if !replace {
            let mut seen: KeyMap<usize> = KeyMap::default();
            for (i, entry) in &entries {
                let taken = state.find(&entry.key)?.is_some();
                let first = seen.get(&entry.key).copied();
                if taken || first.is_some() {
                    let winners: Vec<_> = first.filter(|_| !taken).into_iter().collect();
                    report.add(&[*i], duplicate(&state, &entry.key), &winners)?;
                }
                seen.entry(&entry.key, || *i);
            }
            report.check(false)?;
        }
        let shown = entries.iter().map(|(i, e)| (*i, state.shown_key(&e.key)));
        let keys: Keys = shown.collect();
        let causes = entries.iter().map(|(i, e)| (e.key.clone(), vec![*i]));
        self.database.apply(
            self.id,
            entries.values().cloned().collect(),
            &last,
            || read(&keys),
            false,
            &KeyMap::default(),
            &causes.collect(),
            report,
            writing.as_ref(),
        )
    }

    fn check_put(
        world: &World,
        rows: &GivenRows,
        replace: bool,
        report: &mut Report,
        writing: &mut Writing,
    ) -> Outcome<()> {
        let state = writing.state().clone();
        if !replace {
            writing.guard.rule(CREATE)?;
            return Ok(());
        }
        for (i, given) in rows {
            let row = state.completed(given);
            let Ok(key) = row.and_then(|row| state.row_key(&row)) else {
                continue;
            };
            let Some(entry) = state.find(&key)? else {
                continue;
            };
            writing.replaces(*i);
            let find = |table, key: &Key| world.live(table, key);
            let checked = if writing.guard.sees(&At::new(&find), &entry)? {
                writing.check_old(world, &entry, *i)
            } else {
                Err(duplicate(&state, &key))
            };
            match checked {
                Err(e) if is_refusal(&e) => report.add(&[*i], e, &[])?,
                checked => checked?,
            }
        }
        report.check(false)
    }

    fn saved<T: Clone>(
        count: usize,
        given: &BTreeMap<usize, T>,
        report: Report,
        mut save: impl FnMut(BTreeMap<usize, T>, &mut Report) -> Outcome<Keys>,
    ) -> Outcome<Vec<Saved>> {
        let mut errors: BTreeMap<usize, Vec<RowError>> = BTreeMap::new();
        let mut keys = Keys::new();
        let (mut report, mut attempt) = (report, 1);
        loop {
            if let Report::Collected(found) = &report {
                let every: Vec<_> = (0..count).collect();
                let refused = found.rows.keys().copied().collect();
                for i in if found.every_row.is_empty() {
                    refused
                } else {
                    every
                } {
                    let own = found.rows.get(&i).into_iter().flatten();
                    let all = own.chain(&found.every_row);
                    errors.entry(i).or_insert_with(|| all.cloned().collect());
                }
            }
            let left = given.iter().filter(|(i, _)| !errors.contains_key(i));
            let left: BTreeMap<_, _> = left.map(|(i, value)| (*i, value.clone())).collect();
            if left.is_empty() {
                break;
            }
            report = Report::collected();
            let refused = match save(left, &mut report) {
                Ok(saved) => {
                    keys = saved;
                    break;
                }
                Err(e @ Failure::Refused { .. }) => e,
                Err(e) if e.is_a(Kind::TriggerFailed) => e,
                Err(e) => return Err(e),
            };
            if attempt == SAVE_ATTEMPTS {
                let message =
                    format!("Rows were still refused on attempt {attempt}, so nothing was saved");
                return Err(Failure::new(Kind::TooManyRetries, message));
            }
            match refused {
                Failure::Refused { saved } => attempt += usize::from(saved),
                e => report.add(&[], e, &[])?,
            }
        }
        let made = (0..count).map(|i| Saved {
            key: keys.remove(&i),
            errors: errors.remove(&i).unwrap_or_default(),
        });
        Ok(made.collect())
    }

    pub fn put_and_read<R>(
        &self,
        rows: Vec<Given>,
        replace: bool,
        read: impl FnOnce(&Keys) -> Outcome<R>,
    ) -> Outcome<R> {
        self.database.exclusive(|| {
            let mut writing = self.guard()?.map(|guard| Writing::new(guard, &rows));
            let given = self.prepared(rows, &mut Report::Strict)?;
            self.put(given, replace, read, &mut Report::Strict, &mut writing)
        })
    }

    pub fn put_each(&self, rows: Vec<Given>, replace: bool) -> Outcome<Vec<Saved>> {
        self.database.exclusive(|| {
            let (count, mut report) = (rows.len(), Report::collected());
            let mut writing = self.guard()?.map(|guard| Writing::new(guard, &rows));
            let given = self.prepared(rows, &mut report)?;
            Self::saved(count, &given, report, |rows, report| {
                self.put(rows, replace, |keys| Ok(keys.clone()), report, &mut writing)
            })
        })
    }

    pub fn update(&self, changes: Vec<(GivenKey, Given)>) -> Outcome<Vec<ShownKey>> {
        self.database.exclusive(|| {
            let writing = self.updating(&changes)?;
            let targets = self.targets(changes, &mut Report::Strict, writing.as_ref())?;
            let done = self.update_found(&targets, &mut Report::Strict, writing.as_ref());
            listed(&done?)
        })
    }

    pub fn update_each(&self, changes: Vec<(GivenKey, Given)>) -> Outcome<Vec<Saved>> {
        self.database.exclusive(|| {
            let (count, mut report) = (changes.len(), Report::collected());
            let writing = self.updating(&changes)?;
            let targets = self.targets(changes, &mut report, writing.as_ref())?;
            Self::saved(count, &targets, report, |targets, report| {
                self.update_found(&targets, report, writing.as_ref())
            })
        })
    }

    fn updating(&self, changes: &[(GivenKey, Given)]) -> Outcome<Option<Writing>> {
        let guard = self.guard()?;
        if let Some(guard) = &guard {
            guard.rule(VIEW)?;
            guard.rule(EDIT)?;
        }
        Ok(guard.map(|guard| Writing::new(guard, changes.iter().map(|(_, given)| given))))
    }

    fn target(
        &self,
        state: &TableState,
        key: GivenKey,
        row: usize,
        report: &mut Report,
        writing: Option<&Writing>,
    ) -> Outcome<Option<Key>> {
        let key = match key.and_then(|key| state.key_of(&key)) {
            Ok(key) => key,
            Err(e) => return report.refused(row, e.into()).map(|()| None),
        };
        let mut found = state.find(&key)?;
        if let (Some(entry), Some(writing)) = (&found, writing) {
            let world = self.database.world();
            let find = |table, key: &Key| world.live(table, key);
            let at = At::new(&find);
            if !writing.guard.sees(&at, entry)? {
                found = None;
            } else {
                let checked = if writing.deletes {
                    let rule = writing.guard.rule(DELETE)?;
                    match writing.guard.allows(&at, entry, rule)? {
                        true => Ok(()),
                        false => Err(writing.guard.refused(DELETE, &key)),
                    }
                } else {
                    writing.check_old(&world, entry, row)
                };
                match checked {
                    Ok(()) => {}
                    Err(e) if is_refusal(&e) => {
                        return report.add(&[row], e, &[]).map(|()| None);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        if found.is_none() {
            report.missing(row, state.shown_key(&key));
            return Ok(None);
        }
        Ok(Some(key))
    }

    fn targets(
        &self,
        changes: Vec<(GivenKey, Given)>,
        report: &mut Report,
        writing: Option<&Writing>,
    ) -> Outcome<Targets> {
        let (_, state) = self.writable()?;
        let mut targets = Targets::new();
        for (i, (key, changed)) in changes.into_iter().enumerate() {
            let Some(key) = self.target(&state, key, i, report, writing)? else {
                continue;
            };
            let slots = state.stored.iter().zip(&changed.slots);
            let mut masked = slots.filter(|(column, _)| !column.mask.is_empty());
            let refused = masked.find_map(|(_, slot)| slot.as_ref()?.as_ref().err());
            match refused {
                Some(e) => report.refused(i, e.clone().into())?,
                None => {
                    targets.insert(i, (key, changed));
                }
            }
        }
        Ok(targets)
    }

    fn update_found(
        &self,
        targets: &Targets,
        report: &mut Report,
        writing: Option<&Writing>,
    ) -> Outcome<Keys> {
        let (world, state) = self.writable()?;
        let mut sources: KeyMap<usize> = KeyMap::default();
        for (i, (key, _)) in targets {
            let first = *sources.entry(key, || *i);
            if first != *i {
                let shown = shown_key(&state.shown_key(key));
                let error = Failure::Value(format!("A row is updated twice: {shown}"));
                report.add(&[*i], error, &[first])?;
            }
        }
        report.check(false)?;
        let mut olds: BTreeMap<usize, Record> = BTreeMap::new();
        let mut rows = GivenRows::new();
        let fires = state.table.fires(Event::Update, Timing::Before);
        for (i, (key, changed)) in targets {
            let Some(entry) = state.find(key)? else {
                continue;
            };
            let old = state.decode(&entry)?;
            let row = match &changed.wrong {
                Some(e) => Err(e.clone()),
                None => Ok(changed.clone().over(old.clone())),
            };
            olds.insert(*i, old);
            let row = row.and_then(|row| {
                Ok(if fires {
                    state.completed(&row)?.into()
                } else {
                    row
                })
            });
            match row {
                Ok(row) => {
                    rows.insert(*i, row);
                }
                Err(e) => report.refused(*i, e.into())?,
            }
        }
        report.check(false)?;
        if fires {
            let order: Vec<_> = rows.keys().copied().collect();
            let given = rows.iter().map(|(i, row)| {
                let new = state.completed(row)?;
                Ok((olds.get(i).cloned(), Some(new)))
            });
            let given = given.collect::<crate::Result<Vec<_>>>()?;
            match fire(&world, &state, Event::Update, given) {
                Ok(returned) => {
                    let returned = returned.into_iter().map(Given::from);
                    rows = order.into_iter().zip(returned).collect();
                }
                Err(e) => report.rejected(e, |change| vec![order[change]])?,
            }
            report.check(false)?;
        }
        let (entries, last) = self.encoded(&world, &state, &rows, report)?;
        let mut added: KeyMap<usize> = KeyMap::default();
        for (i, entry) in &entries {
            let key = &entry.key;
            let taken = !sources.contains(key) && state.find(key)?.is_some();
            let first = added.get(key).copied();
            if taken || first.is_some() {
                let winners: Vec<_> = first.filter(|_| !taken).into_iter().collect();
                report.add(&[*i], duplicate(&state, key), &winners)?;
            }
            added.entry(key, || *i);
        }
        report.check(false)?;
        let left = sources.iter().filter(|(key, _)| !added.contains(key));
        let left: Vec<_> = left.map(|(key, i)| (key.clone(), *i)).collect();
        let removed = left.iter().map(|(key, _)| deleted(key.clone()));
        let mut moved: KeyMap<Key> = KeyMap::default();
        for (i, entry) in &entries {
            let source = &targets[i].0;
            if entry.key != *source {
                moved.insert(entry.key.clone(), source.clone());
            }
        }
        let shown = entries.iter().map(|(i, e)| (*i, state.shown_key(&e.key)));
        let keys: Keys = shown.collect();
        let changed = entries.iter().map(|(i, e)| (e.key.clone(), vec![*i]));
        let causes = left.iter().map(|(key, i)| (key.clone(), vec![*i]));
        self.database.apply(
            self.id,
            removed.chain(entries.values().cloned()).collect(),
            &last,
            || Ok(keys),
            false,
            &moved,
            &causes.chain(changed).collect(),
            report,
            writing,
        )
    }

    pub fn delete(&self, keys: Vec<GivenKey>) -> Outcome<usize> {
        self.database.exclusive(|| {
            let writing = self.deleting()?;
            let found = self.deleted(keys, &mut Report::Strict, writing.as_ref())?;
            let count = key_set(found.values().cloned()).len();
            self.delete_found(&found, &mut Report::Strict, writing.as_ref())?;
            Ok(count)
        })
    }

    pub fn delete_each(&self, keys: Vec<GivenKey>) -> Outcome<Vec<Saved>> {
        self.database.exclusive(|| {
            let (count, mut report) = (keys.len(), Report::collected());
            let writing = self.deleting()?;
            let found = self.deleted(keys, &mut report, writing.as_ref())?;
            Self::saved(count, &found, report, |found, report| {
                self.delete_found(&found, report, writing.as_ref())
            })
        })
    }

    fn deleting(&self) -> Outcome<Option<Writing>> {
        let guard = self.guard()?;
        if let Some(guard) = &guard {
            guard.rule(VIEW)?;
            guard.rule(DELETE)?;
        }
        Ok(guard.map(Writing::deleting))
    }

    fn deleted(
        &self,
        keys: Vec<GivenKey>,
        report: &mut Report,
        writing: Option<&Writing>,
    ) -> Outcome<BTreeMap<usize, Key>> {
        let (_, state) = self.writable()?;
        let mut found = BTreeMap::new();
        for (i, key) in keys.into_iter().enumerate() {
            if let Some(key) = self.target(&state, key, i, report, writing)? {
                found.insert(i, key);
            }
        }
        Ok(found)
    }

    fn delete_found(
        &self,
        keys: &BTreeMap<usize, Key>,
        report: &mut Report,
        writing: Option<&Writing>,
    ) -> Outcome<Keys> {
        let (world, state) = self.writable()?;
        let mut rows: KeyMap<Vec<usize>> = KeyMap::default();
        for (i, key) in keys {
            rows.entry(key, Vec::new).push(*i);
        }
        let mut found = Vec::new();
        for key in rows.keys() {
            found.extend(state.find(key)?);
        }
        if let Err(e) = fire_deletes(&world, &state, &found) {
            let behind = |change: usize| rows.get(&found[change].key).cloned();
            report.rejected(e, |change| behind(change).unwrap_or_default())?;
        }
        report.check(false)?;
        let shown = keys.iter().map(|(i, key)| (*i, state.shown_key(key)));
        let shown: Keys = shown.collect();
        self.database.apply(
            self.id,
            rows.keys().cloned().map(deleted).collect(),
            &Last::new(),
            || Ok(shown),
            true,
            &KeyMap::default(),
            &rows,
            report,
            writing,
        )
    }
}
