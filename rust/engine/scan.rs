use std::sync::Arc;

use super::guard::{Guard, Reading, denied};
use super::index::{IndexState, Search, between};
use super::state::{Decoder, Frozen, Record, TableState, World};
use crate::catalog::Column;
use crate::errors::{Failure, Kind, Outcome};
use crate::settings::{Step, interrupted, reached};
use crate::sql::expression::Datum;
use crate::storage::{Entry, Key, Point, Range, Scan, Side, compare};
use crate::text::{Pattern, prefix_end};
use crate::value::{Type, Value, shown_key};
use crate::{Result, invalid};

#[derive(Clone, PartialEq, Debug)]
pub struct KeyRange {
    pub lower: Option<Vec<Datum>>,
    pub upper: Option<Vec<Datum>>,
    pub lower_inclusive: bool,
    pub upper_inclusive: bool,
}

impl Default for KeyRange {
    fn default() -> Self {
        KeyRange {
            lower: None,
            upper: None,
            lower_inclusive: true,
            upper_inclusive: true,
        }
    }
}

impl KeyRange {
    pub fn prefix(values: Vec<Datum>) -> Self {
        KeyRange {
            lower: Some(values.clone()),
            upper: Some(values),
            ..KeyRange::default()
        }
    }

    pub fn starts_with(exact: &[Datum], prefix: &str) -> Self {
        let with = |text: String| {
            let text = Value::String(text.into());
            exact.iter().cloned().chain([text]).collect::<Vec<_>>()
        };
        let end = prefix_end(prefix);
        KeyRange {
            lower: Some(with(prefix.into())),
            upper_inclusive: end.is_none(),
            upper: match end {
                Some(end) => Some(with(end)),
                None => (!exact.is_empty()).then(|| exact.to_vec()),
            },
            ..KeyRange::default()
        }
    }
}

pub type Likes = Vec<(String, Pattern)>;

const HIDDEN_ROWS: usize = 1024;

#[derive(Default)]
pub struct Request {
    pub range: Option<KeyRange>,
    pub columns: Vec<String>,
    pub reverse: bool,
    pub index: Option<String>,
    pub like: Likes,
    pub ilike: Likes,
    pub links: Vec<String>,
    pub by_key: bool,
}

fn cuts(
    range: Option<&KeyRange>,
    fields: &[Column],
    bound: &dyn Fn(&[Datum]) -> Result<Key>,
    like: &[(String, Pattern)],
) -> Result<Range> {
    let side = |after| if after { Side::After } else { Side::Before };
    let point = |values: Option<&Vec<Datum>>, after| {
        let made = values.map(|values| {
            let key = bound(values)?;
            Ok(Point {
                key,
                side: side(after),
            })
        });
        made.transpose()
    };
    let lower = point(
        range.and_then(|r| r.lower.as_ref()),
        range.is_some_and(|r| !r.lower_inclusive),
    )?;
    let upper = point(
        range.and_then(|r| r.upper.as_ref()),
        range.is_none_or(|r| r.upper_inclusive),
    )?;
    let exact = match (&lower, &upper) {
        (None, None) => Some(&[][..]),
        (Some(first), Some(last))
            if (first.side, last.side) == (Side::Before, Side::After) && first.key == last.key =>
        {
            range.and_then(|r| r.lower.as_deref())
        }
        _ => None,
    };
    if let Some(exact) = exact
        && let Some(following) = fields.get(exact.len()).filter(|c| c.mask.is_empty())
        && let Some((_, pattern)) = like.iter().find(|(name, _)| name == following.name())
    {
        let range = KeyRange::starts_with(exact, &pattern.prefix);
        return cuts(Some(&range), fields, bound, &[]);
    }
    Ok(Range {
        lower,
        upper,
        reverse: false,
    })
}

pub struct Fetch {
    state: Arc<TableState>,
    index: String,
    decoder: Decoder,
    frozen: Frozen,
}

impl Fetch {
    fn new(world: &World, state: &Arc<TableState>, index: &str, names: &[String]) -> Outcome<Self> {
        reached(Step::Fetch)?;
        let decoder = Decoder::new(world, state, names)?;
        Ok(Fetch {
            frozen: world.frozen(decoder.tables().chain([state.id()]))?,
            state: state.clone(),
            index: index.into(),
            decoder,
        })
    }

    fn entry(&self, key: Key) -> Outcome<Entry> {
        let Some((version, value)) = self.frozen.find(self.state.id(), &key)? else {
            let shown = shown_key(&key);
            let message = format!("Index {} refers to a missing row: {shown}", self.index);
            return Err(Failure::new(Kind::CorruptionError, message));
        };
        Ok(Entry {
            key,
            version,
            value,
        })
    }

    fn decode(&self, entry: &Entry) -> Outcome<Record> {
        let find = |table, key: &Key| self.frozen.find(table, key);
        let row = self.decoder.decode(entry, &find)?;
        Ok(self.decoder.shown(row))
    }
}

enum Source {
    Table(Scan, Fetch),
    Index(Scan, Arc<IndexState>, Fetch),
    Covered(Scan, Arc<IndexState>, Vec<usize>),
    Listed(std::vec::IntoIter<Key>, Fetch),
    Search(Search, Fetch),
}

enum Next {
    Entry(Entry),
    Row(Record),
}

pub struct Rows {
    source: Source,
    reading: Option<Reading>,
    hidden: usize,
    tests: Vec<(usize, Pattern)>,
    kept: usize,
}

impl Source {
    fn fetch(&self) -> Option<&Fetch> {
        match self {
            Source::Table(_, fetch)
            | Source::Index(_, _, fetch)
            | Source::Search(_, fetch)
            | Source::Listed(_, fetch) => Some(fetch),
            Source::Covered(..) => None,
        }
    }

    fn next(&mut self) -> Outcome<Option<Next>> {
        let entry = match self {
            Source::Search(found, fetch) => {
                let key = found.next().transpose()?;
                let entry = key.map(|key| fetch.entry(key)).transpose()?;
                return Ok(entry.map(Next::Entry));
            }
            Source::Listed(keys, fetch) => {
                let entry = keys.next().map(|key| fetch.entry(key)).transpose()?;
                return Ok(entry.map(Next::Entry));
            }
            Source::Table(scan, _) | Source::Index(scan, ..) | Source::Covered(scan, ..) => {
                scan.next().transpose()?
            }
        };
        let Some(entry) = entry else { return Ok(None) };
        if !matches!(self, Source::Table(..)) {
            reached(Step::Entry)?;
        }
        Ok(Some(match self {
            Source::Table(..) | Source::Search(..) | Source::Listed(..) => Next::Entry(entry),
            Source::Index(_, index, fetch) => {
                Next::Entry(fetch.entry(index.row_key(&index.row(&entry.key)))?)
            }
            Source::Covered(_, index, places) => {
                let row = index.row(&entry.key);
                let shown = |at: &usize| index.fields[*at].shown(row[*at].clone());
                Next::Row(places.iter().map(shown).collect())
            }
        }))
    }
}

impl Rows {
    fn row(&mut self) -> Outcome<Option<Record>> {
        loop {
            let entry = match self.source.next()? {
                None => return Ok(None),
                Some(Next::Row(row)) => return Ok(Some(row)),
                Some(Next::Entry(entry)) => entry,
            };
            let Some(fetch) = self.source.fetch() else {
                continue;
            };
            let Some(reading) = &self.reading else {
                return fetch.decode(&entry).map(Some);
            };
            if reading.sees(&entry)? {
                let mut row = fetch.decode(&entry)?;
                reading.mask(&entry, &mut row)?;
                return Ok(Some(row));
            }
            self.hidden += 1;
            if self.hidden.is_multiple_of(HIDDEN_ROWS) {
                interrupted()?;
            }
        }
    }
}

impl Iterator for Rows {
    type Item = Outcome<Record>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let mut row = match self.row() {
                Ok(Some(row)) => row,
                Ok(None) => return None,
                Err(e) => return Some(Err(e)),
            };
            let passes = self
                .tests
                .iter()
                .all(|(place, pattern)| match &row[*place] {
                    Value::String(text) => pattern.matches(text),
                    _ => false,
                });
            if passes {
                row.truncate(self.kept);
                return Some(Ok(row));
            }
        }
    }
}

pub fn checked_columns(state: &TableState, names: Option<Vec<String>>) -> Result<Vec<String>> {
    let known = || state.schema().columns.iter().map(Column::name);
    let Some(names) = names else {
        return Ok(known().map(Into::into).collect());
    };
    match names
        .iter()
        .find(|name| !known().any(|other| other == *name))
    {
        Some(name) => invalid(format!("Unknown column: {name}")),
        None => Ok(names),
    }
}

pub fn patterns(state: &TableState, option: &str, given: &[(String, String)]) -> Result<Likes> {
    let names = given.iter().map(|(name, _)| name.clone()).collect();
    for name in checked_columns(state, Some(names))? {
        let column = state.schema().named(&name);
        if column.is_some_and(|column| column.field.ty != Type::String) {
            return invalid(format!("{option} requires a string column: {name}"));
        }
    }
    let made = given.iter().map(|(name, pattern)| {
        let pattern = Pattern::like(pattern, option == "ilike")?;
        Ok((name.clone(), pattern))
    });
    made.collect()
}

fn check_open(guard: Option<&Guard>, index: &IndexState, links: &[String]) -> Outcome<()> {
    let Some(guard) = guard else { return Ok(()) };
    let mut others = index.indexed.iter().map(Column::name);
    match others.find(|name| guard.is_ruled(name) && !links.iter().any(|link| link == name)) {
        Some(name) => Err(denied(format!(
            "The index {} holds {name}, which has its own access rule",
            index.name
        ))),
        None => Ok(()),
    }
}

pub fn scan(
    world: &World,
    state: &Arc<TableState>,
    request: Request,
    guard: Option<&Guard>,
) -> Outcome<Rows> {
    let Request {
        links,
        by_key,
        range,
        columns,
        reverse,
        index,
        like,
        ilike,
    } = request;
    let mut names = columns;
    let kept = names.len();
    let mut tests = Vec::new();
    for (name, pattern) in like.iter().chain(&ilike) {
        let place = names.iter().position(|other| other == name);
        tests.push((place.unwrap_or(names.len()), pattern.clone()));
        if place.is_none() {
            names.push(name.clone());
        }
    }
    let source = match index {
        None => {
            let bound = |values: &[Datum]| state.bound(values);
            let mut cut = cuts(range.as_ref(), &state.key_columns, &bound, &like)?;
            cut.reverse = reverse;
            let fetch = Fetch::new(world, state, "", &names)?;
            Source::Table(state.tree.snapshot().scan(cut), fetch)
        }
        Some(index) => {
            let index = state.index(&index)?.clone();
            if !by_key {
                check_open(guard, &index, &links)?;
            }
            let bound = |values: &[Datum]| index.bound(values);
            let mut cut = cuts(range.as_ref(), &index.fields, &bound, &like)?;
            cut.reverse = reverse;
            let entries = index.tree.snapshot().scan(cut);
            if guard.is_none() && names.iter().all(|name| index.covers(name)) {
                let place = |name: &String| index.fields.iter().position(|c| c.name() == name);
                let places = names.iter().filter_map(place).collect();
                Source::Covered(entries, index, places)
            } else {
                let fetch = Fetch::new(world, state, &index.name, &names)?;
                if by_key {
                    let keys = entries.map(|entry| Ok(index.row_key(&index.row(&entry?.key))));
                    let mut keys = keys.collect::<Outcome<Vec<Key>>>()?;
                    keys.sort_by(|a, b| {
                        if reverse {
                            compare(b, a)
                        } else {
                            compare(a, b)
                        }
                    });
                    Source::Listed(keys.into_iter(), fetch)
                } else {
                    Source::Index(entries, index, fetch)
                }
            }
        }
    };
    Ok(Rows {
        source,
        hidden: 0,
        reading: guard
            .map(|guard| guard.reading(&names, &links))
            .transpose()?,
        tests,
        kept,
    })
}

pub fn search(
    world: &World,
    state: &Arc<TableState>,
    index: &str,
    text: &str,
    names: &[String],
    guard: Option<&Guard>,
) -> Outcome<Rows> {
    let index_state = state.text_index(index)?;
    check_open(guard, index_state, &[])?;
    let found = index_state.search(text)?;
    let fetch = Fetch::new(world, state, index, names)?;
    Ok(Rows {
        source: Source::Search(found, fetch),
        hidden: 0,
        reading: guard.map(|guard| guard.reading(names, &[])).transpose()?,
        tests: Vec::new(),
        kept: names.len(),
    })
}

pub fn expired(state: &TableState, until: i64) -> Outcome<Vec<Key>> {
    let Some(ttl) = state.table.ttl else {
        return Ok(Vec::new());
    };
    let tree = state.table.lookup_tree(&[ttl.field]);
    let bounds = [Value::Timestamp(until)];
    let upper = |key: Key| Range {
        lower: None,
        ..between(key.clone(), key)
    };
    let index = state.indexes.iter().find(|i| Some(i.tree.id()) == tree);
    let mut keys = Vec::new();
    match index {
        None => {
            for entry in state.tree.snapshot().scan(upper(state.bound(&bounds)?)) {
                keys.push(entry?.key);
            }
        }
        Some(index) => {
            match index.check_version() {
                Err(e) if e.is_a(Kind::IndexOutdated) => return Ok(keys),
                checked => checked?,
            }
            for entry in index.tree.snapshot().scan(upper(index.bound(&bounds)?)) {
                keys.push(index.row_key(&index.row(&entry?.key)));
            }
        }
    }
    Ok(keys)
}
