use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use super::access::{Member, int, number};
use super::database::Database;
use super::index::between;
use super::keys::{KeyMap, KeySet};
use super::state::{Find, Found, Frozen, TableState, World};
use super::table::Table;
use crate::access::{Rule, VIEW, unknown};
use crate::catalog::{CATALOG, ForeignKeyDef};
use crate::errors::{Failure, Kind, Outcome};
use crate::sql::expression::Datum;
use crate::storage::{Entry, Key, compare};
use crate::system::{GROUP_GRANTS, GROUPS, USER_GRANTS, USERS};
use crate::value::{Value, shown_key};

const DEEPEST: usize = 100;
const MOST_KNOWN: usize = 100_000;
const MOST_STEPS: usize = 100_000;
const ROUNDS: usize = 10;

pub fn denied(message: impl Into<String>) -> Failure {
    Failure::new(Kind::AccessDenied, message)
}

#[derive(Default)]
pub struct Session {
    pub user: i64,
    known: Mutex<Option<(u64, Arc<Checker>)>>,
}

#[derive(Clone)]
pub enum Actor {
    Unset,
    Full,
    User(Arc<Session>),
}

impl Actor {
    pub fn user(id: i64) -> Self {
        Actor::User(Arc::new(Session {
            user: id,
            ..Session::default()
        }))
    }
}

impl Database {
    pub fn check_full(&self) -> Outcome<()> {
        match self.actor() {
            Actor::Full => Ok(()),
            Actor::User(_) => Err(denied("Only full access can do this, not a user")),
            Actor::Unset if self.world().catalog.has_access() => Err(Failure::new(
                Kind::AccessRequired,
                "This database has access rules: name a user, or ask for full access",
            )),
            Actor::Unset => Ok(()),
        }
    }

    pub fn checker(&self) -> Outcome<Option<Arc<Checker>>> {
        let Actor::User(session) = self.actor() else {
            return self.check_full().map(|()| None);
        };
        let edition = self.edition();
        let mut known = session.known.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, checker)) = &*known
            && *at == edition
        {
            return Ok(Some(checker.clone()));
        }
        let checker = Arc::new(Checker::new(self, session.user)?);
        *known = Some((edition, checker.clone()));
        Ok(Some(checker))
    }
}

pub type IsCreated<'a> = &'a dyn Fn(u32, &Key) -> bool;

pub struct At<'a> {
    pub find: Find<'a>,
    pub moved: Option<(u32, &'a KeyMap<Key>)>,
    pub created: Option<(&'a str, IsCreated<'a>)>,
}

impl<'a> At<'a> {
    pub fn new(find: Find<'a>) -> Self {
        At {
            find,
            moved: None,
            created: None,
        }
    }

    fn source<'k>(&self, table: u32, key: &'k Key) -> &'k Key
    where
        'a: 'k,
    {
        match self.moved {
            Some((moved, keys)) if moved == table => keys.get(key).unwrap_or(key),
            _ => key,
        }
    }
}

struct Row<'a> {
    state: &'a Arc<TableState>,
    entry: &'a Entry,
    root: bool,
}

type Place = (u32, Key, String);

#[derive(Default)]
struct Path {
    places: Vec<Place>,
    steps: usize,
}

type Known = BTreeMap<(u32, String), KeyMap<bool>>;
type Answer = (bool, usize);

const SURE: usize = usize::MAX;

pub struct Checker {
    pub world: World,
    pub user: i64,
    active: bool,
    groups: BTreeSet<i64>,
    known: Mutex<(usize, Known)>,
}

impl Checker {
    pub fn new(database: &Database, user: i64) -> Outcome<Self> {
        let found = database.user_row(user)?;
        Ok(Checker {
            world: database.world(),
            user,
            active: !found.disabled,
            groups: database.groups_over(Member::User(user))?,
            known: Mutex::default(),
        })
    }

    pub fn apart(&self) -> Self {
        Checker {
            world: self.world.clone(),
            groups: self.groups.clone(),
            known: Mutex::default(),
            ..*self
        }
    }

    pub fn allows(
        &self,
        at: &At,
        state: &Arc<TableState>,
        entry: &Entry,
        rule: &Rule,
    ) -> Outcome<bool> {
        if !self.active {
            return Ok(false);
        }
        let row = Row {
            state,
            entry,
            root: true,
        };
        Ok(self.eval(at, &row, rule, &mut Path::default())?.0)
    }

    pub fn named_rule(state: &TableState, name: &str) -> Outcome<Rule> {
        let rules = state.rules.as_ref();
        let known = |rule: &crate::access::Rules| {
            rule.permissions.contains_key(name) || rule.granted_by.contains_key(name)
        };
        let mut keys = state.table.foreign_keys.iter();
        let holder = keys.any(|key| key.name == name && [*USERS, *GROUPS].contains(&key.table));
        if holder || rules.is_some_and(known) {
            Ok(Rule::Own(name.into()))
        } else {
            Err(unknown(&state.full_name, name))
        }
    }

    fn recall(&self, table: u32, name: &str, key: &Key) -> Option<bool> {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        known.1.get(&(table, name.into()))?.get(key).copied()
    }

    fn remember(&self, table: u32, name: &str, key: &Key, answer: bool) {
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.0 >= MOST_KNOWN {
            *known = Default::default();
        }
        known.0 += 1;
        let rows = known.1.entry((table, name.into())).or_default();
        rows.insert(key.clone(), answer);
    }

    fn eval(&self, at: &At, row: &Row, rule: &Rule, path: &mut Path) -> Outcome<Answer> {
        Ok(match rule {
            Rule::Always(answer) => (*answer, SURE),
            Rule::Granted(name) => (self.granted(at, row, name)?, SURE),
            Rule::Holder { key, group } => {
                let held = match row.state.reference(key, row.entry)? {
                    Some(held) => number(&held[0]),
                    None => return Ok((false, SURE)),
                };
                let holds = if *group {
                    self.groups.contains(&held)
                } else {
                    held == self.user
                };
                (holds, SURE)
            }
            Rule::Own(name) => self.named(at, row, name, path)?,
            Rule::Parent { key, name } => {
                let check = |parent: &Row, path: &mut Path| self.named(at, parent, name, path);
                self.parent(at, row, key, path, false, check)?
            }
            Rule::ParentField { key, column } => {
                let check = |parent: &Row, path: &mut Path| {
                    let rules = parent.state.rules.as_ref();
                    match rules.and_then(|rules| rules.views.get(column)) {
                        Some(rule) => self.eval(at, parent, rule, path),
                        None => Ok((true, SURE)),
                    }
                };
                self.parent(at, row, key, path, true, check)?
            }
            Rule::Not(inner) => {
                let (answer, lowest) = self.eval(at, row, inner, path)?;
                (!answer, lowest)
            }
            Rule::All(parts) => self.until(false, at, row, parts, path)?,
            Rule::Any(parts) => self.until(true, at, row, parts, path)?,
        })
    }

    fn until(
        &self,
        wanted: bool,
        at: &At,
        row: &Row,
        parts: &[Rule],
        path: &mut Path,
    ) -> Outcome<Answer> {
        let mut lowest = SURE;
        for part in parts {
            let (answer, low) = self.eval(at, row, part, path)?;
            lowest = lowest.min(low);
            if answer == wanted {
                return Ok((wanted, lowest));
            }
        }
        Ok((!wanted, lowest))
    }

    fn parent(
        &self,
        at: &At,
        row: &Row,
        key: &ForeignKeyDef,
        path: &mut Path,
        missing: bool,
        check: impl FnOnce(&Row, &mut Path) -> Outcome<Answer>,
    ) -> Outcome<Answer> {
        let Some(reference) = row.state.reference(key, row.entry)? else {
            return Ok((missing, SURE));
        };
        let Some(entry) = entry_of((at.find)(key.table, &reference)?, reference) else {
            return Ok((missing, SURE));
        };
        let parent = Row {
            state: self.world.state(key.table)?,
            entry: &entry,
            root: false,
        };
        check(&parent, path)
    }

    fn named(&self, at: &At, row: &Row, name: &str, path: &mut Path) -> Outcome<Answer> {
        let (table, key) = (row.state.id(), &row.entry.key);
        let rules = row.state.rules.as_ref();
        let Some(rule) = rules.and_then(|rules| rules.permissions.get(name)) else {
            if rules.is_some_and(|rules| rules.granted_by.contains_key(name)) {
                return Ok((self.granted(at, row, name)?, SURE));
            }
            let key = row.state.table.foreign_key(name)?;
            let rule = Rule::Holder {
                key: key.clone(),
                group: key.table == *GROUPS,
            };
            return self.eval(at, row, &rule, path);
        };
        if !row.root
            && let Some(answer) = self.recall(table, name, key)
        {
            return Ok((answer, SURE));
        }
        let same =
            |(other, known, called): &Place| *other == table && called == name && known == key;
        if let Some(place) = path.places.iter().position(same) {
            return Ok((false, place));
        }
        path.steps += 1;
        if path.places.len() >= DEEPEST || path.steps > MOST_STEPS {
            let table = &row.state.full_name;
            let message = format!("The access rules of {table} go through too many rows");
            return Err(Failure::new(Kind::AccessTooDeep, message));
        }
        let place = path.places.len();
        path.places.push((table, key.clone(), name.into()));
        let made = self.eval(at, row, rule, path);
        path.places.pop();
        let (answer, lowest) = made?;
        let sure = answer || lowest >= place;
        if sure && !row.root {
            self.remember(table, name, key, answer);
        }
        Ok((answer, if sure { SURE } else { lowest }))
    }

    fn granted(&self, at: &At, row: &Row, name: &str) -> Outcome<bool> {
        let (table, key) = (row.state.id(), &row.entry.key);
        if let Some((relation, created)) = &at.created
            && *relation == name
            && created(table, key)
        {
            return Ok(true);
        }
        let own = row.state.packed_key(at.source(table, key))?;
        for object in [own, Vec::new()] {
            let find = |grants: u32, subject: i64| {
                let wanted = grant_key(subject, table, name, &object);
                Ok::<_, Failure>((at.find)(grants, &wanted)?.is_some())
            };
            if find(*USER_GRANTS, self.user)? {
                return Ok(true);
            }
            for group in &self.groups {
                if find(*GROUP_GRANTS, *group)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

pub fn grant_key(subject: i64, table: u32, relation: &str, object: &[u8]) -> Key {
    [
        int(subject),
        Value::Int(table.into()),
        Value::String(relation.to_string().into()),
        Value::Bytes(object.to_vec().into()),
    ]
    .into()
}

fn entry_of(found: Option<Found>, key: Key) -> Option<Entry> {
    found.map(|(version, value)| Entry {
        key,
        version,
        value,
    })
}

#[derive(Clone)]
pub struct Guard {
    pub checker: Arc<Checker>,
    pub state: Arc<TableState>,
}

impl Table {
    pub fn guard(&self) -> Outcome<Option<Guard>> {
        if self.is_owned() {
            return Ok(None);
        }
        let Some(checker) = self.database.checker()? else {
            return Ok(None);
        };
        let state = self.state()?;
        let name = &state.full_name;
        if state.table.namespace == CATALOG {
            return Err(denied(format!("{name} needs full access")));
        }
        if state.rules.is_none() {
            return Err(denied(format!(
                "{name} has no access rules, so it needs full access"
            )));
        }
        Ok(Some(Guard { checker, state }))
    }
}

impl Guard {
    pub fn rule(&self, action: &str) -> Outcome<&Rule> {
        let rules = self.state.rules.as_ref();
        let found = rules.and_then(|rules| rules.permissions.get(action));
        found.ok_or_else(|| {
            let name = &self.state.full_name;
            denied(format!(
                "{name} has no {action} rule, so it needs full access"
            ))
        })
    }

    pub fn view_rule(&self, column: &str) -> Option<&Rule> {
        self.state.rules.as_ref()?.views.get(column)
    }

    pub fn edit_rules(&self) -> impl Iterator<Item = (&String, &Rule)> {
        let rules = self.state.rules.iter();
        rules.flat_map(|rules| &rules.edits)
    }

    pub fn is_ruled(&self, column: &str) -> bool {
        self.view_rule(column).is_some()
    }

    pub fn allows(&self, at: &At, entry: &Entry, rule: &Rule) -> Outcome<bool> {
        self.checker.allows(at, &self.state, entry, rule)
    }

    pub fn sees(&self, at: &At, entry: &Entry) -> Outcome<bool> {
        self.allows(at, entry, self.rule(VIEW)?)
    }

    pub fn refused(&self, action: &str, key: &Key) -> Failure {
        let shown = shown_key(&self.state.shown_key(key));
        denied(format!(
            "{} {shown}: {action} is not allowed",
            self.state.full_name
        ))
    }

    pub fn refused_field(&self, column: &str, key: &Key) -> Failure {
        let shown = shown_key(&self.state.shown_key(key));
        let name = &self.state.full_name;
        denied(format!("{name} {shown}: {column} cannot be changed"))
    }

    pub fn tables(&self) -> Outcome<BTreeSet<u32>> {
        let mut found = BTreeSet::from([*USER_GRANTS, *GROUP_GRANTS]);
        let mut left = vec![self.state.id()];
        while let Some(table) = left.pop() {
            if found.insert(table) {
                let rules = self.checker.world.state(table)?.rules.iter();
                left.extend(rules.flat_map(crate::access::Rules::parents));
            }
        }
        Ok(found)
    }

    pub fn reading(&self, columns: &[String], links: &[String]) -> Outcome<Reading> {
        self.rule(VIEW)?;
        let masks = columns.iter().enumerate();
        let masks = masks.filter_map(|(at, name)| Some((at, self.view_rule(name)?.clone())));
        let links = links.iter().filter_map(|name| self.view_rule(name));
        Ok(Reading {
            masks: masks.collect(),
            links: links.cloned().collect(),
            frozen: self.checker.world.frozen(self.tables()?)?,
            guard: self.clone(),
        })
    }
}

pub struct Reading {
    guard: Guard,
    frozen: Frozen,
    masks: Vec<(usize, Rule)>,
    links: Vec<Rule>,
}

impl Reading {
    pub fn sees(&self, entry: &Entry) -> Outcome<bool> {
        let find = |table, key: &Key| self.frozen.find(table, key);
        let at = At::new(&find);
        if !self.guard.sees(&at, entry)? {
            return Ok(false);
        }
        for rule in &self.links {
            if !self.guard.allows(&at, entry, rule)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn mask(&self, entry: &Entry, row: &mut [Datum]) -> Outcome<()> {
        let find = |table, key: &Key| self.frozen.find(table, key);
        let at = At::new(&find);
        for (place, rule) in &self.masks {
            if !self.guard.allows(&at, entry, rule)? {
                row[*place] = Value::Null;
            }
        }
        Ok(())
    }
}

type Reached = Option<KeySet>;

struct Reach<'a> {
    checker: &'a Checker,
    left: usize,
    changed: bool,
    sets: BTreeMap<(u32, String), Reached>,
}

struct TooMany;

type Limited<T> = Outcome<Result<T, TooMany>>;

impl Guard {
    pub fn reachable(&self, most: usize) -> Outcome<Option<Vec<Key>>> {
        self.rule(VIEW)?;
        if !self.checker.active {
            return Ok(Some(Vec::new()));
        }
        let wanted = (self.state.id(), VIEW.to_string());
        let mut reach = Reach {
            checker: &self.checker,
            left: most.saturating_mul(ROUNDS),
            changed: true,
            sets: BTreeMap::from([(wanted.clone(), Some(KeySet::default()))]),
        };
        while std::mem::take(&mut reach.changed) {
            for place in reach.sets.keys().cloned().collect::<Vec<_>>() {
                let state = self.checker.world.state(place.0)?.clone();
                let Ok(made) = reach.named(&state, &place.1)? else {
                    return Ok(None);
                };
                let size = |set: &Reached| set.as_ref().map(KeySet::len);
                if size(&reach.sets[&place]) != size(&made) {
                    reach.changed = true;
                    reach.sets.insert(place, made);
                }
            }
        }
        let Some(found) = reach.sets.remove(&wanted).flatten() else {
            return Ok(None);
        };
        if found.len() > most {
            return Ok(None);
        }
        let mut keys: Vec<_> = found.keys().cloned().collect();
        keys.sort_by(|a, b| compare(a, b));
        Ok(Some(keys))
    }
}

impl Reach<'_> {
    fn named(&mut self, state: &Arc<TableState>, name: &str) -> Limited<Reached> {
        let rules = state.rules.as_ref();
        if let Some(rule) = rules.and_then(|rules| rules.permissions.get(name)) {
            return self.eval(state, rule);
        }
        if rules.is_some_and(|rules| rules.granted_by.contains_key(name)) {
            return self.granted(state, name);
        }
        let key = state.table.foreign_key(name)?;
        self.held(state, key, key.table == *GROUPS)
    }

    fn known(&mut self, table: u32, name: &str) -> Reached {
        let place = (table, name.to_string());
        if !self.sets.contains_key(&place) {
            self.changed = true;
            self.sets.insert(place, Some(KeySet::default()));
            return Some(KeySet::default());
        }
        self.sets[&place].clone()
    }

    fn eval(&mut self, state: &Arc<TableState>, rule: &Rule) -> Limited<Reached> {
        Ok(Ok(match rule {
            Rule::Always(true) | Rule::Not(_) | Rule::ParentField { .. } => None,
            Rule::Always(false) => Some(KeySet::default()),
            Rule::Granted(name) => return self.granted(state, name),
            Rule::Holder { key, group } => return self.held(state, key, *group),
            Rule::Own(name) => self.known(state.id(), name),
            Rule::Parent { key, name } => match self.known(key.table, name) {
                None => None,
                Some(parents) => {
                    let parents: Vec<_> = parents.keys().cloned().collect();
                    return self.children(state, key, &parents);
                }
            },
            Rule::Any(parts) => {
                let mut every = KeySet::default();
                for part in parts {
                    match self.eval(state, part)? {
                        Ok(Some(found)) => {
                            found.keys().for_each(|key| every.insert(key.clone(), ()));
                        }
                        limited => return Ok(limited),
                    }
                }
                Some(every)
            }
            Rule::All(parts) => {
                let mut both: Reached = None;
                for part in parts {
                    let Ok(found) = self.eval(state, part)? else {
                        return Ok(Err(TooMany));
                    };
                    both = match (both, found) {
                        (Some(known), Some(found)) => {
                            let same = known.keys().filter(|key| found.contains(key));
                            Some(same.map(|key| (key.clone(), ())).collect())
                        }
                        (known, found) => known.or(found),
                    };
                }
                both
            }
        }))
    }

    fn take(&mut self) -> Result<(), TooMany> {
        self.left = self.left.checked_sub(1).ok_or(TooMany)?;
        Ok(())
    }

    fn granted(&mut self, state: &TableState, name: &str) -> Limited<Reached> {
        let mut found = KeySet::default();
        let user = [(*USER_GRANTS, self.checker.user)];
        let groups = self
            .checker
            .groups
            .iter()
            .map(|group| (*GROUP_GRANTS, *group));
        for (grants, subject) in user.into_iter().chain(groups) {
            let grants = self.checker.world.state(grants)?;
            let prefix: Key = grant_key(subject, state.id(), name, &[])[..3].into();
            for entry in grants.tree.snapshot().scan(between(prefix.clone(), prefix)) {
                if self.take().is_err() {
                    return Ok(Err(TooMany));
                }
                match &entry?.key[3] {
                    Value::Bytes(object) if !object.is_empty() => {
                        found.insert(state.unpacked_key(object)?, ());
                    }
                    _ => return Ok(Ok(None)),
                }
            }
        }
        Ok(Ok(Some(found)))
    }

    fn held(&mut self, state: &TableState, key: &ForeignKeyDef, group: bool) -> Limited<Reached> {
        let holders: Vec<Key> = if group {
            let groups = self.checker.groups.iter();
            groups.map(|group| [int(*group)].into()).collect()
        } else {
            vec![[int(self.checker.user)].into()]
        };
        self.children(state, key, &holders)
    }

    fn children(
        &mut self,
        state: &TableState,
        key: &ForeignKeyDef,
        parents: &[Key],
    ) -> Limited<Reached> {
        let mut found = KeySet::default();
        for parent in parents {
            let index = state.foreign_key_index(key)?;
            let (prefix, tree) = match index {
                Some(index) => (index.bound(parent)?, &index.tree),
                None => (state.bound(parent)?, &state.tree),
            };
            for entry in tree.snapshot().scan(between(prefix.clone(), prefix)) {
                if self.take().is_err() {
                    return Ok(Err(TooMany));
                }
                let entry = entry?;
                let row = match index {
                    Some(index) => index.row_key(&index.row(&entry.key)),
                    None => entry.key,
                };
                found.insert(row, ());
            }
        }
        Ok(Ok(Some(found)))
    }
}
