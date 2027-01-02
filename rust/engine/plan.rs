use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

use super::fire::{Changed, check_unchanged, chosen, fire, fire_deletes};
use super::keys::KeyMap;
use super::report::Report;
use super::state::{Decoder, Found, TableState, World, deleted};
use super::writing::Writing;
use crate::catalog::{ForeignKeyDef, OnDelete, TriggerDef};
use crate::errors::{Failure, Kind, Outcome};
use crate::storage::{DELETED, Entry, Key};
use crate::trigger::{EVENTS, Event, Timing};
use crate::value::{Value, shown_key};

pub struct Fired {
    pub table: u32,
    pub event: Event,
    pub trigger: TriggerDef,
    pub changes: Vec<Changed>,
}

#[derive(Default)]
struct Planned(Vec<(u32, KeyMap<Entry>)>);

impl Planned {
    fn get(&self, table: u32) -> Option<&KeyMap<Entry>> {
        let found = self.0.iter().find(|(id, _)| *id == table);
        found.map(|(_, entries)| entries)
    }

    fn put(&mut self, table: u32, entry: Entry) {
        let place = self.0.iter().position(|(id, _)| *id == table);
        let place = place.unwrap_or_else(|| {
            self.0.push((table, KeyMap::default()));
            self.0.len() - 1
        });
        self.0[place].1.insert(entry.key.clone(), entry);
    }

    fn has(&self, table: u32, key: &Key) -> bool {
        self.get(table).is_some_and(|entries| entries.contains(key))
    }
}

pub struct Plan<'a> {
    world: World,
    report: RefCell<&'a mut Report>,
    causes: RefCell<BTreeMap<u32, KeyMap<BTreeSet<usize>>>>,
    changes: Planned,
    affected: RefCell<Planned>,
    pub writing: Option<&'a Writing>,
    pub moved: &'a KeyMap<Key>,
}

static NOT_MOVED: LazyLock<KeyMap<Key>> = LazyLock::new(KeyMap::default);

impl<'a> Plan<'a> {
    pub fn new(world: World, report: &'a mut Report) -> Self {
        Plan {
            world,
            report: RefCell::new(report),
            causes: RefCell::default(),
            changes: Planned::default(),
            affected: RefCell::default(),
            writing: None,
            moved: &NOT_MOVED,
        }
    }

    pub fn world(&self) -> &World {
        &self.world
    }

    pub fn has(&self, table: u32, key: &Key) -> bool {
        self.changes.has(table, key)
    }

    pub fn present(&self, table: u32) -> impl Iterator<Item = &Entry> {
        let entries = self.changes.get(table).into_iter().flat_map(KeyMap::values);
        entries.filter(|entry| entry.version != DELETED)
    }

    pub fn put(&mut self, table: u32, entries: impl IntoIterator<Item = Entry>) {
        for entry in entries {
            self.changes.put(table, entry);
        }
    }

    pub fn rows_behind(&self, table: u32, key: &Key) -> Vec<usize> {
        let causes = self.causes.borrow();
        let found = causes.get(&table).and_then(|rows| rows.get(key));
        found.into_iter().flatten().copied().collect()
    }

    pub fn caused(&self, table: u32, key: &Key, rows: &[usize]) {
        let mut causes = self.causes.borrow_mut();
        let known = causes.entry(table).or_default();
        known.entry(key, BTreeSet::new).extend(rows);
    }

    pub fn fail(&self, table: u32, key: &Key, error: Failure, winner: Option<&Key>) -> Outcome<()> {
        let winners = winner.map(|key| self.rows_behind(table, key));
        let rows = self.rows_behind(table, key);
        let mut report = self.report.borrow_mut();
        report.add(&rows, error, &winners.unwrap_or_default())
    }

    pub fn rejected(&self, table: u32, keys: &[Key], error: Failure) -> Outcome<()> {
        let rows = |change: usize| self.rows_behind(table, &keys[change]);
        self.report.borrow_mut().rejected(error, rows)
    }

    pub fn check_report(&self, saved: bool) -> Outcome<()> {
        self.report.borrow().check(saved)
    }

    pub fn find(&self, table: u32, key: &Key) -> Outcome<Option<Found>> {
        match self.changes.get(table).and_then(|entries| entries.get(key)) {
            Some(entry) if entry.version == DELETED => Ok(None),
            Some(entry) => Ok(Some((entry.version, entry.value.clone()))),
            None => self.world.live(table, key),
        }
    }

    pub fn rows(&self) -> Vec<(u32, Vec<Entry>)> {
        let changes = self.changes.0.iter();
        let made = changes.map(|(id, entries)| (*id, entries.values().cloned().collect()));
        made.collect()
    }

    pub fn index_changes(&self) -> Outcome<BTreeMap<u32, Vec<Entry>>> {
        let affected = self.affected.borrow();
        let tables = self.changes.0.iter().chain(&affected.0);
        let tables: BTreeSet<u32> = tables.map(|(id, _)| *id).collect();
        let mut changes = BTreeMap::new();
        for id in tables {
            let both = [affected.get(id), self.changes.get(id)];
            let mut entries: KeyMap<&Entry> = KeyMap::default();
            for (key, entry) in both.into_iter().flatten().flat_map(KeyMap::iter) {
                entries.insert(key.clone(), entry);
            }
            let entries: Vec<_> = entries.values().copied().collect();
            changes.extend(self.world.index_changes(
                self.world.state(id)?,
                &entries,
                &|table, key| self.find(table, key),
                &mut |key, error, winner| self.fail(id, key, error, winner),
            )?);
        }
        Ok(changes)
    }

    pub fn events(&self) -> Outcome<Vec<Fired>> {
        let moved = self.moved;
        let sources: super::keys::KeySet = moved.values().map(|key| (key.clone(), ())).collect();
        let mut found = Vec::new();
        for (table, entries) in &self.changes.0 {
            let state = self.world.state(*table)?;
            if !EVENTS
                .iter()
                .any(|event| state.table.fires(*event, Timing::After))
            {
                continue;
            }
            let (mut inserts, mut updates, mut deletes) = (vec![], vec![], vec![]);
            for (key, entry) in entries.iter() {
                let source = moved.get(key).unwrap_or(key);
                let old = match state.find(source)? {
                    Some(before) => Some(state.decode(&before)?),
                    None => None,
                };
                if entry.version != DELETED {
                    let new = Some(state.decode(entry)?);
                    if old.is_none() {
                        inserts.push((old, new));
                    } else {
                        updates.push((old, new));
                    }
                } else if !sources.contains(key) {
                    deletes.push((old, None));
                }
            }
            for (event, rows) in EVENTS.into_iter().zip([inserts, updates, deletes]) {
                for trigger in state.table.fired(event, Timing::After) {
                    let chosen = chosen(state, trigger, event, &rows).into_iter();
                    let changes: Vec<_> = chosen.map(|i| rows[i].clone()).collect();
                    if !changes.is_empty() {
                        found.push(Fired {
                            table: *table,
                            event,
                            trigger: trigger.clone(),
                            changes,
                        });
                    }
                }
            }
        }
        Ok(found)
    }

    pub fn cascade(&mut self, table: u32, keys: Vec<Key>) -> Outcome<()> {
        let mut gone = vec![(table, keys)];
        let world = self.world.clone();
        while let Some((parent, keys)) = gone.pop() {
            for (child, key) in world.catalog.references(parent) {
                if key.on_delete == OnDelete::Restrict {
                    continue;
                }
                let state = world.state(child.id)?;
                let found = self.referencing(state, key, &keys)?;
                if found.is_empty() {
                    continue;
                }
                if key.on_delete == OnDelete::SetNull {
                    self.set_null(state, key, found)?;
                    continue;
                }
                let keys: Vec<_> = found.iter().map(|entry| entry.key.clone()).collect();
                if let Err(e) = fire_deletes(&world, state, &found) {
                    self.rejected(child.id, &keys, e)?;
                }
                self.put(child.id, keys.iter().cloned().map(deleted));
                gone.push((child.id, keys));
            }
        }
        self.check_report(false)
    }

    fn referencing(
        &self,
        state: &TableState,
        foreign_key: &ForeignKeyDef,
        keys: &[Key],
    ) -> Outcome<Vec<Entry>> {
        let planned = self.changes.get(state.id());
        let mut found: KeyMap<Entry> = KeyMap::default();
        for key in keys {
            for entry in state.referencing(foreign_key, key)? {
                let changed = planned.and_then(|entries| entries.get(&entry.key));
                let entry = changed.cloned().unwrap_or(entry);
                if entry.version != DELETED
                    && state.reference(foreign_key, &entry)?.as_ref() == Some(key)
                {
                    let causes = self.rows_behind(foreign_key.table, key);
                    self.caused(state.id(), &entry.key, &causes);
                    found.insert(entry.key.clone(), entry);
                }
            }
        }
        Ok(found.values().cloned().collect())
    }

    fn set_null(
        &mut self,
        state: &Arc<TableState>,
        foreign_key: &ForeignKeyDef,
        entries: Vec<Entry>,
    ) -> Outcome<()> {
        let table = state.id();
        let mut changes = Vec::new();
        for entry in &entries {
            let old = state.decode(entry)?;
            let mut new = old.clone();
            for place in foreign_key.fields.iter().filter_map(|id| state.place(*id)) {
                new[place] = Value::Null;
            }
            changes.push((Some(old), Some(new)));
        }
        let world = self.world.clone();
        let returned = match fire(&world, state, Event::Update, changes.clone()) {
            Ok(returned) => returned,
            Err(e) => {
                let keys: Vec<_> = entries.into_iter().map(|entry| entry.key).collect();
                return self.rejected(table, &keys, e);
            }
        };
        for ((old, (_, new)), changed) in entries.iter().zip(changes).zip(returned) {
            check_unchanged(state, &new.unwrap_or_default(), &changed)?;
            match state.encode(&changed.into()) {
                Ok(entry) => self.put(table, [entry]),
                Err(e) => self.fail(table, &old.key, e.into(), None)?,
            }
        }
        Ok(())
    }

    pub fn check(&self) -> Outcome<()> {
        for (table, entries) in &self.changes.0 {
            let state = self.world.state(*table)?;
            for (key, entry) in entries.iter() {
                if entry.version == DELETED {
                    self.check_deleted(state, key)?;
                } else {
                    self.check_present(state, entry)?;
                }
            }
        }
        self.check_report(false)?;
        for (table, entries) in &self.changes.0 {
            let state = self.world.state(*table)?;
            let present = entries.values().filter(|entry| entry.version != DELETED);
            let present: Vec<_> = present.collect();
            self.check_computed(state, present.iter().map(|entry| Ok((*entry).clone())))?;
            for (child, key) in self.world.catalog.references(*table) {
                self.check_children(state, &present, self.world.state(child.id)?, key)?;
            }
        }
        self.check_report(false)
    }

    pub fn check_computed(
        &self,
        state: &Arc<TableState>,
        entries: impl IntoIterator<Item = Outcome<Entry>>,
    ) -> Outcome<()> {
        if state.computed.is_empty() {
            return Ok(());
        }
        let columns = state.computed.iter().map(|c| c.column().name().to_string());
        let decoder = Decoder::new(&self.world, state, &columns.collect::<Vec<_>>())?;
        for entry in entries {
            let entry = entry?;
            match decoder.decode(&entry, &|table, key| self.find(table, key)) {
                Ok(_) => {}
                Err(e @ Failure::Value(_)) => self.fail(state.id(), &entry.key, e, None)?,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn check_children(
        &self,
        state: &TableState,
        entries: &[&Entry],
        child: &Arc<TableState>,
        foreign_key: &ForeignKeyDef,
    ) -> Outcome<()> {
        let sources = child.computed.iter().flat_map(|computed| &computed.sources);
        let used = sources.filter(|(alias, _)| *alias == foreign_key.name);
        let used = used.flat_map(|(_, names)| names);
        let used: BTreeSet<_> = used.filter_map(|name| state.named(name)).collect();
        if used.is_empty() {
            return Ok(());
        }
        for entry in entries {
            let Some(old) = state.find(&entry.key)? else {
                continue;
            };
            let (old, new) = (state.decode(&old)?, state.decode(entry)?);
            if used.iter().all(|place| old[*place] == new[*place]) {
                continue;
            }
            let causes = self.rows_behind(state.id(), &entry.key);
            for changed in child.referencing(foreign_key, &entry.key)? {
                if !self.changes.has(child.id(), &changed.key) {
                    self.caused(child.id(), &changed.key, &causes);
                    self.affected.borrow_mut().put(child.id(), changed);
                }
            }
        }
        let affected = self.affected.borrow();
        let affected = affected
            .get(child.id())
            .map(|e| e.values().cloned().collect());
        let affected: Vec<Entry> = affected.unwrap_or_default();
        self.check_computed(child, affected.into_iter().map(Ok))
    }

    fn check_deleted(&self, state: &TableState, key: &Key) -> Outcome<()> {
        for (child, foreign_key) in self.world.catalog.references(state.id()) {
            let referencing = self.world.state(child.id)?.referencing(foreign_key, key)?;
            let left = |entry: &Entry| !self.changes.has(child.id, &entry.key);
            if referencing.iter().any(left) {
                let shown = shown_key(&state.shown_key(key));
                let by = match self.writing {
                    Some(_) => "other rows".into(),
                    None => format!("{}.{}", child.name, foreign_key.name),
                };
                let message = format!("{} {shown} is referenced by {by}", state.table.name);
                let error = Failure::new(Kind::ForeignKeyViolation, message);
                self.fail(state.id(), key, error, None)?;
            }
        }
        Ok(())
    }

    pub fn check_present(&self, state: &TableState, entry: &Entry) -> Outcome<()> {
        for foreign_key in &state.table.foreign_keys {
            let Some(key) = state.reference(foreign_key, entry)? else {
                continue;
            };
            if self.find(foreign_key.table, &key)?.is_none()
                || self.hides(state, &entry.key, foreign_key, &key)?
            {
                let parent = self.world.state(foreign_key.table)?;
                let message = format!(
                    "{}.{} refers to a missing row: {} {}",
                    state.table.name,
                    foreign_key.name,
                    parent.table.name,
                    shown_key(&parent.shown_key(&key))
                );
                let error = Failure::new(Kind::ForeignKeyViolation, message);
                self.fail(state.id(), &entry.key, error, None)?;
            }
        }
        Ok(())
    }
}
