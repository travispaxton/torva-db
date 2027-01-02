use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::access::{int, number};
use super::guard::{At, Guard, IsCreated, grant_key};
use super::index::between;
use super::keys::KeyMap;
use super::plan::Plan;
use super::state::{Given, TableState, World, deleted};
use crate::access::{CREATE, EDIT, VIEW};
use crate::catalog::ForeignKeyDef;
use crate::errors::Outcome;
use crate::sql::expression::Datum;
use crate::storage::{DELETED, Entry, Key};
use crate::system::{GROUP_GRANTS, GROUPS, USER_GRANTS, USERS};
use crate::value::Value;

type Assigned = BTreeSet<usize>;

pub struct Writing {
    pub guard: Guard,
    pub deletes: bool,
    assigned: BTreeMap<usize, Assigned>,
}

impl Writing {
    pub fn new<'a>(guard: Guard, rows: impl IntoIterator<Item = &'a Given>) -> Self {
        let assigned = rows.into_iter().map(|given| {
            let slots = given.slots.iter().enumerate();
            slots
                .filter_map(|(at, slot)| slot.as_ref().map(|_| at))
                .collect()
        });
        Writing {
            guard,
            deletes: false,
            assigned: (0..).zip(assigned).collect(),
        }
    }

    pub fn deleting(guard: Guard) -> Self {
        Writing {
            guard,
            deletes: true,
            assigned: BTreeMap::new(),
        }
    }

    pub fn state(&self) -> &Arc<TableState> {
        &self.guard.state
    }

    pub fn replaces(&mut self, row: usize) {
        let every = 0..self.state().stored.len();
        self.assigned.insert(row, every.collect());
    }

    pub fn has_assigned(&self, row: usize, place: usize) -> bool {
        let assigned = self.assigned.get(&row);
        assigned.is_some_and(|places| places.contains(&place))
    }

    pub fn check_fields(&self, at: &At, entry: &Entry, rows: &[usize]) -> Outcome<Option<String>> {
        for (name, rule) in self.guard.edit_rules() {
            let Some(place) = self.state().named(name) else {
                continue;
            };
            let given = rows.iter().any(|row| self.has_assigned(*row, place));
            if given && !self.guard.allows(at, entry, rule)? {
                return Ok(Some(name.clone()));
            }
        }
        Ok(None)
    }

    pub fn check_old(&self, world: &World, entry: &Entry, row: usize) -> Outcome<()> {
        let find = |table, key: &Key| world.live(table, key);
        let at = At::new(&find);
        if !self.guard.allows(&at, entry, self.guard.rule(EDIT)?)? {
            return Err(self.guard.refused(EDIT, &entry.key));
        }
        match self.check_fields(&at, entry, &[row])? {
            Some(name) => Err(self.guard.refused_field(&name, &entry.key)),
            None => Ok(()),
        }
    }
}

fn is_new(state: &TableState, key: &Key, moved: &KeyMap<Key>) -> Outcome<bool> {
    Ok(!moved.contains(key) && state.find(key)?.is_none())
}

impl Plan<'_> {
    pub fn hides(
        &self,
        state: &TableState,
        row: &Key,
        foreign_key: &ForeignKeyDef,
        parent: &Key,
    ) -> Outcome<bool> {
        let Some(writing) = self.writing.filter(|writing| !writing.deletes) else {
            return Ok(false);
        };
        let table = foreign_key.table;
        if state.id() != writing.state().id() || table == *USERS || table == *GROUPS {
            return Ok(false);
        }
        let places = foreign_key.fields.iter().filter_map(|id| state.place(*id));
        let places: Vec<_> = places.collect();
        let given = |row: &usize| {
            places
                .iter()
                .any(|place| writing.has_assigned(*row, *place))
        };
        if !self.rows_behind(state.id(), row).iter().any(given) {
            return Ok(false);
        }
        let parents = self.world().state(table)?;
        let guard = Guard {
            checker: Arc::new(writing.guard.checker.apart()),
            state: parents.clone(),
        };
        guard.rule(VIEW)?;
        let Some((version, value)) = self.find(table, parent)? else {
            return Ok(true);
        };
        let entry = Entry {
            key: parent.clone(),
            version,
            value,
        };
        self.checking(writing, true, |at| Ok(!guard.sees(at, &entry)?))
    }

    fn checking<R>(
        &self,
        writing: &Writing,
        creates: bool,
        check: impl FnOnce(&At) -> Outcome<R>,
    ) -> Outcome<R> {
        let state = writing.state();
        let find = |table, key: &Key| self.find(table, key);
        let created = |table, key: &Key| {
            table == state.id()
                && self.has(table, key)
                && is_new(state, key, self.moved).unwrap_or(false)
        };
        let creator = state
            .rules
            .as_ref()
            .and_then(|rules| rules.creator.as_deref());
        let creator = creator.filter(|_| creates);
        check(&At {
            find: &find,
            moved: Some((state.id(), self.moved)),
            created: creator.map(|name| (name, &created as IsCreated)),
        })
    }

    pub fn check_access(&self) -> Outcome<()> {
        let Some(writing) = self.writing.filter(|writing| !writing.deletes) else {
            return Ok(());
        };
        let state = writing.state();
        let table = state.id();
        let guard = Guard {
            checker: Arc::new(writing.guard.checker.apart()),
            state: state.clone(),
        };
        for entry in self.present(table) {
            let key = &entry.key;
            let action = if is_new(state, key, self.moved)? {
                CREATE
            } else {
                EDIT
            };
            let rule = guard.rule(action)?;
            if !self.checking(writing, false, |at| guard.allows(at, entry, rule))? {
                self.fail(table, key, guard.refused(action, key), None)?;
            }
        }
        self.check_report(false)?;
        for entry in self.present(table) {
            let (key, rows) = (&entry.key, self.rows_behind(table, &entry.key));
            let check = |at: &At| writing.check_fields(at, entry, &rows);
            if let Some(name) = self.checking(writing, true, check)? {
                self.fail(table, key, guard.refused_field(&name, key), None)?;
            }
        }
        self.check_report(false)
    }

    pub fn change_grants(&mut self, table: u32) -> Outcome<()> {
        if !self.world().catalog.has_access() {
            return Ok(());
        }
        let (mut gone, mut added) = (Vec::new(), Vec::new());
        for (id, entries) in self.rows() {
            let state = self.world().state(id)?;
            let access = state.table.access.as_ref();
            if access.is_none_or(|access| access.relations.is_empty()) {
                continue;
            }
            for entry in entries {
                let key = &entry.key;
                if id == table
                    && let Some(source) = self.moved.get(key)
                {
                    let object = state.packed_key(key)?;
                    for (grants, old) in grants_on(self.world(), state, Some(source))? {
                        let relation = relation_of(&old);
                        let new = grant_key(number(&old[0]), id, &relation, &object);
                        gone.push((grants, deleted(old)));
                        added.push((grants, new));
                    }
                } else if entry.version == DELETED && state.find(key)?.is_some() {
                    for (grants, old) in grants_on(self.world(), state, Some(key))? {
                        gone.push((grants, deleted(old)));
                    }
                }
            }
        }
        if let Some(writing) = self.writing.filter(|writing| !writing.deletes)
            && let Some(rules) = &writing.state().rules
            && let Some(relation) = &rules.creator
        {
            let (state, user) = (writing.state(), writing.guard.checker.user);
            for entry in self.present(state.id()) {
                if is_new(state, &entry.key, self.moved)? {
                    let object = state.packed_key(&entry.key)?;
                    added.push((*USER_GRANTS, grant_key(user, state.id(), relation, &object)));
                }
            }
        }
        for (grants, entry) in gone {
            self.put(grants, [entry]);
        }
        for (grants, key) in added {
            let entry = grant_entry(self.world(), grants, &key)?;
            self.put(grants, [entry]);
        }
        Ok(())
    }
}

pub fn relation_of(grant: &[Datum]) -> String {
    match &grant[2] {
        Value::String(relation) => relation.to_string(),
        _ => String::new(),
    }
}

pub fn grant_entry(world: &World, grants: u32, key: &Key) -> Outcome<Entry> {
    Ok(world.state(grants)?.encode(&key.to_vec().into())?)
}

pub fn grants_on(world: &World, state: &TableState, key: Option<&Key>) -> Outcome<Vec<(u32, Key)>> {
    let object = match key {
        Some(key) => state.packed_key(key)?,
        None => Vec::new(),
    };
    let prefix = [int(state.id().into()), Value::Bytes(object.into())];
    found_grants(world, &prefix)
}

pub fn found_grants(world: &World, prefix: &[Datum]) -> Outcome<Vec<(u32, Key)>> {
    let mut found = Vec::new();
    for grants in [*USER_GRANTS, *GROUP_GRANTS] {
        let index = world.state(grants)?.index("by_object")?.clone();
        let bound = index.bound(prefix)?;
        for entry in index.tree.snapshot().scan(between(bound.clone(), bound)) {
            found.push((grants, index.row_key(&index.row(&entry?.key))));
        }
    }
    Ok(found)
}
