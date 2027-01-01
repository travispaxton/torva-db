use std::collections::HashMap;
use std::sync::Arc;

use super::binder::{Binder, Delete, Insert, Ordering, Output, Parameter, Query, Source, Update};
use super::expression::{Datum, Distinct, Env, Expression, Kind, Row, accepted, distinct, ordered};
use super::planner::{Access, Plan, Step, plan};
use super::scope::Scope;
use super::syntax::{self, Node, Statement};
use crate::catalog::{Change, Column, ForeignKey, Index, NewColumn, NewTrigger, OnDelete, Ttl};
use crate::codec::Field;
use crate::engine::{Changes, Database, Given, KeyRange, NewTable, Request, Saved, ShownKey};
use crate::errors::{Failure, Kind as Error, Outcome, RowError, Sql};
use crate::settings::interrupted;
use crate::value::Value;

const INTEGRITY: [Error; 3] = [
    Error::DuplicateKey,
    Error::ForeignKeyViolation,
    Error::TriggerRejected,
];
const PROGRAMMING: [Error; 18] = [
    Error::AccessDenied,
    Error::AccessRequired,
    Error::UserNotFound,
    Error::SchemaExists,
    Error::SchemaNotFound,
    Error::SchemaNotEmpty,
    Error::TableExists,
    Error::TableNotFound,
    Error::ReadOnlyTable,
    Error::IndexExists,
    Error::IndexNotFound,
    Error::IndexOutdated,
    Error::ForeignKeyExists,
    Error::ForeignKeyNotFound,
    Error::ClassExists,
    Error::ClassNotFound,
    Error::TriggerExists,
    Error::TriggerNotFound,
];
const REFUSED: [Error; 6] = [
    Error::AccessDenied,
    Error::DuplicateKey,
    Error::ForeignKeyViolation,
    Error::SequenceExhausted,
    Error::TriggerFailed,
    Error::TriggerRejected,
];
const CHECKED_ROWS: usize = 1024;

pub type Chooser<'a> = &'a dyn Fn(&Query) -> Outcome<Plan>;
type Envs<'a> = Box<dyn Iterator<Item = Outcome<Env>> + 'a>;
type Record = Vec<Datum>;

#[derive(Clone, Debug, Default)]
pub struct Done {
    pub outputs: Option<Vec<Output>>,
    pub rows: Vec<Record>,
    pub count: Option<usize>,
    pub keys: Vec<ShownKey>,
    pub errors: Vec<RowError>,
    pub changes: Option<Changes>,
}

pub fn translated(e: Failure, definition: bool) -> Failure {
    let shown = e.to_string();
    let (kind, message) = match (e.kind(), &e) {
        (Some(kind), _) if INTEGRITY.contains(&kind) => (Sql::Integrity, shown),
        (Some(kind), _) if PROGRAMMING.contains(&kind) => {
            (Sql::Programming, format!("{}: {shown}", kind.name()))
        }
        (Some(Error::SequenceExhausted), _) => (Sql::Data, shown),
        (Some(_), _) | (None, Failure::Io(..)) => (Sql::Operational, shown),
        (None, Failure::Value(_) | Failure::Type(_)) if definition => (Sql::Programming, shown),
        (None, Failure::Value(_) | Failure::Type(_)) => (Sql::Data, shown),
        _ => return e,
    };
    Failure::Sql(kind, message, Some(Box::new(e)))
}

pub fn check_count(found: usize, wanted: usize) -> Outcome<()> {
    if found != wanted {
        let message = format!("Expected {wanted} parameters, found {found}");
        return Err(Failure::programming(message));
    }
    Ok(())
}

pub fn execute(
    database: &Database,
    sql: &str,
    statement: &Statement,
    parameters: &[Parameter],
    choose: Chooser,
) -> Outcome<Done> {
    let mut binder = Binder::new(sql, database, parameters);
    let made = match statement {
        Statement::Select(node) => binder.select(node).and_then(|query| {
            let outputs = query.outputs.clone();
            let rows = select(choose(&query)?)?;
            let read = query.sources.iter().map(|source| &source.table);
            Ok(Done {
                changes: Some(database.changes_behind(read)?),
                outputs: Some(outputs),
                count: Some(rows.len()),
                rows,
                ..Done::default()
            })
        }),
        Statement::Insert(node) => binder.insert(node).and_then(|made| insert(made, choose)),
        Statement::Update(node) => binder.update(node).and_then(|made| update(made, choose)),
        Statement::Delete(node) => binder.delete(node).and_then(|made| delete(made, choose)),
        Statement::Explain(explained) => {
            explain(database, &mut binder, explained, choose).map(|lines| {
                let lines = lines
                    .into_iter()
                    .map(|line| vec![Value::String(line.into())]);
                let rows: Vec<_> = lines.collect();
                let shown = Output {
                    name: "plan".into(),
                    expression: Expression::typed(Kind::String, Value::String("".into()), false),
                    nullable: false,
                };
                Done {
                    outputs: Some(vec![shown]),
                    count: Some(rows.len()),
                    rows,
                    ..Done::default()
                }
            })
        }
        statement => {
            let made = define(database, &mut binder, statement);
            return match made {
                Ok(()) => Ok(Done::default()),
                Err(e) => Err(translated(e, true)),
            };
        }
    };
    made.map_err(|e| translated(e, false))
}

fn explain(
    database: &Database,
    binder: &mut Binder,
    statement: &Statement,
    choose: Chooser,
) -> Outcome<Vec<String>> {
    database.check_full()?;
    let (query, last) = match statement {
        Statement::Select(node) => (binder.select(node)?, None),
        Statement::Update(node) => {
            let update = binder.update(node)?;
            let names = update.assigned.join(", ");
            let shown = format!("update {}: {names}", update.source.name);
            (update.query, Some(shown))
        }
        Statement::Delete(node) => {
            let delete = binder.delete(node)?;
            let shown = format!("delete from {}", delete.source.name);
            (delete.query, Some(shown))
        }
        _ => {
            let message = "EXPLAIN requires a SELECT, UPDATE or DELETE";
            return Err(Failure::programming(message));
        }
    };
    let mut lines = choose(&query)?.describe();
    lines.extend(last);
    Ok(lines)
}

fn placed(plan: &mut Plan) -> Vec<Vec<String>> {
    let query = plan.query.clone();
    let needed = query.columns();
    let find = |alias: &str, name: &str| {
        let row = query.place(alias);
        let column = needed[row].iter().position(|other| other == name);
        (row, column.unwrap_or_default())
    };
    let made = &mut plan.query;
    let grouped = made.groups.iter_mut().chain(&mut made.aggregates);
    let outputs = made.outputs.iter_mut().map(|output| &mut output.expression);
    let order = made
        .order
        .iter_mut()
        .map(|ordering| &mut ordering.expression);
    let steps = plan.steps.iter_mut().flat_map(|step| &mut step.filters);
    let filters = plan.filters.iter_mut().chain(steps).chain(&mut plan.last);
    let every = grouped.chain(outputs).chain(order).chain(filters);
    every.for_each(|expression| expression.place(&find));
    needed
}

fn values_of<'a>(
    expressions: impl IntoIterator<Item = &'a Expression>,
    env: &Env,
) -> Outcome<Record> {
    let values = expressions
        .into_iter()
        .map(|e| Ok(e.value(env)?.into_owned()));
    values.collect()
}

fn distinct_key(expressions: &[Expression], values: &[Datum]) -> Outcome<Vec<Distinct>> {
    let pairs = expressions.iter().zip(values);
    pairs.map(|(e, value)| distinct(&e.ty, value)).collect()
}

pub fn select(mut plan: Plan) -> Outcome<Vec<Record>> {
    let needed = placed(&mut plan);
    let query = &plan.query;
    let mut envs = joined(&plan, &needed);
    if query.grouped {
        envs = Box::new(grouped(query, envs)?.into_iter().map(Ok));
    }
    if plan.sorts {
        envs = Box::new(sorted(&query.order, envs)?.into_iter().map(Ok));
    }
    let outputs = query.outputs.iter().map(|output| output.expression.clone());
    let outputs: Vec<_> = outputs.collect();
    let mut seen = std::collections::HashSet::new();
    let (mut rows, mut found) = (Vec::new(), 0);
    let stop = query.limit.map(|limit| limit.saturating_add(query.offset));
    while stop.is_none_or(|stop| found < stop) {
        let Some(env) = envs.next() else { break };
        let env = env?;
        if query.distinct {
            let row = values_of(&outputs, &env)?;
            if !seen.insert(distinct_key(&outputs, &row)?) {
                continue;
            }
            if found >= query.offset {
                rows.push(row);
            }
        } else if found >= query.offset {
            rows.push(values_of(&outputs, &env)?);
        }
        found += 1;
    }
    Ok(rows)
}

fn sorted(order: &[Ordering], envs: Envs) -> Outcome<Vec<Env>> {
    let mut keyed = Vec::new();
    for env in envs {
        let env = env?;
        let keys = values_of(order.iter().map(|ordering| &ordering.expression), &env)?;
        keyed.push((keys, env));
    }
    let mut problem = None;
    keyed.sort_by(|(a, _), (b, _)| {
        for (ordering, (a, b)) in order.iter().zip(a.iter().zip(b)) {
            match ordered(&ordering.expression.ty, a, b) {
                Ok(found) if found.is_eq() => {}
                Ok(found) if ordering.descending => return found.reverse(),
                Ok(found) => return found,
                Err(e) => {
                    problem.get_or_insert(e);
                }
            }
        }
        std::cmp::Ordering::Equal
    });
    match problem {
        Some(e) => Err(e),
        None => Ok(keyed.into_iter().map(|(_, env)| env).collect()),
    }
}

fn grouped(query: &Query, envs: Envs) -> Outcome<Vec<Env>> {
    let mut groups: Vec<(Record, Vec<Env>)> = Vec::new();
    let mut places = HashMap::new();
    if query.groups.is_empty() {
        places.insert(Vec::new(), 0);
        groups.push(Default::default());
    }
    for env in envs {
        let env = env?;
        let values = values_of(&query.groups, &env)?;
        let place = *places
            .entry(distinct_key(&query.groups, &values)?)
            .or_insert(groups.len());
        if place == groups.len() {
            groups.push((values, Vec::new()));
        }
        groups[place].1.push(env);
    }
    let mut found = Vec::new();
    for (mut slots, members) in groups {
        for aggregate in &query.aggregates {
            slots.push(aggregate.aggregated(&members)?);
        }
        let env = Env {
            rows: Vec::new(),
            slots,
        };
        if passes(&query.having, &env)? {
            found.push(env);
        }
    }
    Ok(found)
}

fn passes<'a>(filters: impl IntoIterator<Item = &'a Expression>, env: &Env) -> Outcome<bool> {
    for filter in filters {
        if !filter.holds(env)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn kept<'a>(envs: Envs<'a>, filters: &'a [Expression]) -> Envs<'a> {
    if filters.is_empty() {
        return envs;
    }
    Box::new(envs.filter_map(move |env| {
        let checked = env.and_then(|env| Ok(passes(filters, &env)?.then_some(env)));
        checked.transpose()
    }))
}

fn joined<'a>(plan: &'a Plan, needed: &'a [Vec<String>]) -> Envs<'a> {
    let mut envs = kept(root(plan, needed), &plan.filters);
    for step in &plan.steps {
        envs = kept(stepped(plan, step, envs, needed), &step.filters);
    }
    let mut count = 0;
    let checked = kept(envs, &plan.last).map(move |env| {
        count += 1;
        if count % CHECKED_ROWS == 0 {
            interrupted()?;
        }
        env
    });
    Box::new(checked)
}

fn flat<'a, T: 'a>(
    made: Outcome<impl Iterator<Item = Outcome<T>> + 'a>,
) -> Box<dyn Iterator<Item = Outcome<T>> + 'a> {
    match made {
        Ok(items) => Box::new(items),
        Err(e) => Box::new(std::iter::once(Err(e))),
    }
}

fn root<'a>(plan: &'a Plan, needed: &'a [Vec<String>]) -> Envs<'a> {
    let empty = Env {
        rows: vec![None; plan.query.sources.len()],
        slots: Vec::new(),
    };
    let Some(access) = &plan.access else {
        return Box::new(std::iter::once(Ok(empty)));
    };
    let place = plan.query.place(&access.source.alias);
    let columns = &needed[place];
    let rows = match (&access.index, &access.search) {
        (Some(index), Some(text)) => flat(access.source.table.search(index, text, columns)),
        _ => {
            let ranges = access.ranges.iter();
            Box::new(ranges.flat_map(|range| flat(ranged(access, range, columns))))
        }
    };
    let mut count = 0;
    Box::new(rows.map(move |row| {
        count += 1;
        if count % CHECKED_ROWS == 0 {
            interrupted()?;
        }
        let mut env = empty.clone();
        env.rows[place] = Some(Row::from(row?));
        Ok(env)
    }))
}

fn ranged(
    access: &Access,
    range: &Option<KeyRange>,
    columns: &[String],
) -> Outcome<crate::engine::Rows> {
    access.source.table.scan(Request {
        range: range.clone(),
        columns: columns.to_vec(),
        reverse: access.reverse,
        index: access.index.clone(),
        ..Request::default()
    })
}

fn stepped<'a>(
    plan: &'a Plan,
    step: &'a Step,
    envs: Envs<'a>,
    needed: &'a [Vec<String>],
) -> Envs<'a> {
    let (query, edge) = (&plan.query, &step.edge);
    let place = query.place(&step.source.alias);
    let onward = step.source.alias == edge.right;
    let known = query.place(if onward { &edge.left } else { &edge.right });
    let source = &query.sources[known];
    let made = envs.flat_map(move |env| {
        let made = env.and_then(|env| {
            let mut found: Box<dyn Iterator<Item = Outcome<Record>>> = Box::new(std::iter::empty());
            if let Some(row) = &env.rows[known] {
                found = linked(source, step, row, &needed[known], &needed[place])?;
            }
            let mut found = found.peekable();
            let missing = found.peek().is_none() && edge.outer;
            let absent = missing.then_some(Ok(None));
            Ok(found
                .map(|row| row.map(Some))
                .chain(absent)
                .map(move |row| {
                    let mut env = env.clone();
                    env.rows[place] = row?.map(Row::from);
                    Ok(env)
                }))
        });
        flat(made)
    });
    Box::new(made)
}

fn linked(
    source: &Source,
    step: &Step,
    row: &Row,
    names: &[String],
    columns: &[String],
) -> Outcome<Box<dyn Iterator<Item = Outcome<Record>>>> {
    let stored = |name: &String| {
        let place = names.iter().position(|other| other == name);
        let (Some(place), Some(column)) = (place, source.column(name)) else {
            return Err(Failure::Value(format!("Unknown column: {name}")));
        };
        Ok(column.read(row[place].clone())?)
    };
    let name = &step.edge.foreign_key;
    if step.to_parent {
        let fields = &source.state.table.foreign_key(name)?.fields;
        let fields = source.state.schema().names(fields);
        let reference = fields.iter().map(stored).collect::<Outcome<Vec<_>>>()?;
        let parent = source.table.parent(&reference, name, columns)?;
        return Ok(Box::new(parent.into_iter().map(Ok)));
    }
    let key = source.key.iter().map(stored).collect::<Outcome<Vec<_>>>()?;
    let request = Request {
        columns: columns.to_vec(),
        ..Request::default()
    };
    let children = source
        .table
        .children(&key, &step.source.table, name, request)?;
    Ok(Box::new(children))
}

fn check_nulls<'a>(
    source: &Source,
    row: impl IntoIterator<Item = (&'a String, &'a Datum)>,
) -> Outcome<()> {
    for (name, value) in row {
        let required = source.column(name).is_some_and(|c| !c.field.nullable);
        if value.is_null() && required {
            let message = format!("{}.{name} cannot be null", source.name);
            return Err(Failure::integrity(message));
        }
    }
    Ok(())
}

fn given(source: &Source, names: &[String], values: Record) -> Given {
    let mut values: Vec<_> = values.into_iter().map(Some).collect();
    let slots = source.state.stored.iter().map(|column| {
        let place = names.iter().position(|name| name == column.name())?;
        let value = values[place].take()?;
        let value = column.read(value);
        Some(value.and_then(|value| accepted(&column.stored(), value)))
    });
    Given {
        slots: slots.collect(),
        ..Given::default()
    }
}

fn written(statement: &Statement) -> Outcome<()> {
    match statement {
        Statement::Insert(node) if !node.returning.is_empty() => {
            Err(Failure::programming("executemany does not allow RETURNING"))
        }
        Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => Ok(()),
        _ => Err(Failure::programming(
            "executemany requires an INSERT, UPDATE or DELETE",
        )),
    }
}

pub fn execute_many(
    database: &Database,
    sql: &str,
    statement: &Statement,
    given: &[Vec<Parameter>],
    all_or_none: bool,
) -> Outcome<Vec<Done>> {
    written(statement)?;
    if !all_or_none {
        return execute_each(database, sql, statement, given);
    }
    let node = match statement {
        Statement::Insert(node) if node.select.is_none() => node,
        _ => {
            let each = given.iter();
            let each = each.map(|row| execute(database, sql, statement, row, &plan));
            return each.collect();
        }
    };
    let all = || {
        let mut all: Option<Insert> = None;
        for row in given {
            let made = Binder::new(sql, database, row).insert(node)?;
            match &mut all {
                Some(all) => all.rows.extend(made.rows),
                None => all = Some(made),
            }
        }
        let made = all.map(|all| insert(all, &plan)).transpose()?;
        Ok(made.into_iter().collect())
    };
    all().map_err(|e| translated(e, false))
}

enum Bound {
    Insert(Insert),
    Update(Update),
    Delete(Delete),
}

fn bound(
    database: &Database,
    sql: &str,
    statement: &Statement,
    parameters: &[Parameter],
) -> Outcome<Bound> {
    let mut binder = Binder::new(sql, database, parameters);
    let made = match statement {
        Statement::Insert(node) => binder.insert(node).map(Bound::Insert),
        Statement::Update(node) => binder.update(node).map(Bound::Update),
        Statement::Delete(node) => binder.delete(node).map(Bound::Delete),
        statement => return written(statement).map(|()| unreachable!()),
    };
    made.map_err(|e| translated(e, false))
}

fn execute_each(
    database: &Database,
    sql: &str,
    statement: &Statement,
    given: &[Vec<Parameter>],
) -> Outcome<Vec<Done>> {
    let mut results: Vec<Done> = vec![Done::default(); given.len()];
    let mut changes = Vec::new();
    for (i, parameters) in given.iter().enumerate() {
        match bound(database, sql, statement, parameters) {
            Ok(change) => changes.push((i, change)),
            Err(e) => results[i] = refused(e)?,
        }
    }
    if let Some(first) = given.first().filter(|_| changes.is_empty()) {
        let nulls: Vec<_> = first.iter().map(|_| Ok(Value::Null)).collect();
        match bound(database, sql, statement, &nulls) {
            Ok(_) | Err(Failure::Sql(Sql::Data | Sql::Integrity, ..)) => {}
            Err(e) => return Err(e),
        }
    }
    let mut batch: Vec<(usize, Given)> = Vec::new();
    let mut target = None;
    for (i, change) in changes {
        let done = match change {
            Bound::Insert(made) if made.select.is_none() && made.rows.len() == 1 => {
                target.get_or_insert_with(|| made.source.clone());
                match values_to_insert(made, &plan) {
                    Ok((_, _, rows)) => {
                        batch.extend(rows.into_iter().map(|row| (i, row)));
                        continue;
                    }
                    Err(e) => Err(e),
                }
            }
            Bound::Insert(made) => insert(made, &plan),
            Bound::Update(made) => update(made, &plan),
            Bound::Delete(made) => delete(made, &plan),
        };
        results[i] = match done {
            Ok(done) => done,
            Err(e) => refused(translated(e, false))?,
        };
    }
    if let Some(source) = target.filter(|_| !batch.is_empty()) {
        let (places, rows): (Vec<_>, Vec<_>) = batch.into_iter().unzip();
        let saved = source.table.put_each(rows, false);
        let saved = saved.map_err(|e| translated(e, false))?;
        for (i, Saved { key, errors }) in places.into_iter().zip(saved) {
            results[i] = Done {
                count: Some(usize::from(key.is_some())),
                keys: key.into_iter().collect(),
                errors,
                ..Done::default()
            };
        }
    }
    Ok(results)
}

fn refused(e: Failure) -> Outcome<Done> {
    let errors = match &e {
        Failure::Sql(_, message, cause) => {
            let cause = cause.as_deref();
            match (cause, cause.and_then(Failure::kind)) {
                (Some(Failure::Rejected(rejection)), _) => rejection.errors.clone(),
                (Some(cause), Some(kind)) => {
                    if !REFUSED.contains(&kind) && !cause.is_a(Error::TriggerFailed) {
                        return Err(e);
                    }
                    vec![RowError {
                        message: format!("{}: {cause}", kind.name()),
                        key: None,
                    }]
                }
                (Some(Failure::Io(..)), None) => return Err(e),
                _ => vec![RowError {
                    message: message.clone(),
                    key: None,
                }],
            }
        }
        _ => return Err(e),
    };
    Ok(Done {
        count: Some(0),
        errors,
        ..Done::default()
    })
}

type Inserted = (Arc<Source>, Vec<Output>, Vec<Given>);

fn values_to_insert(insert: Insert, choose: Chooser) -> Outcome<Inserted> {
    let source = insert.source;
    let mut rows = Vec::new();
    if let Some(query) = &insert.select {
        for values in select(choose(query)?)? {
            rows.push((insert.columns.clone(), values));
        }
    } else {
        let empty = Env::default();
        for row in insert.rows {
            let (names, values): (Vec<_>, Vec<_>) = row.into_iter().unzip();
            rows.push((names, values_of(&values, &empty)?));
        }
    }
    for (names, values) in &rows {
        check_nulls(&source, names.iter().zip(values))?;
    }
    let rows = rows.into_iter();
    let rows = rows.map(|(names, values)| given(&source, &names, values));
    let rows = rows.collect();
    Ok((source, insert.returning, rows))
}

fn insert(insert: Insert, choose: Chooser) -> Outcome<Done> {
    let (source, mut returning, rows) = values_to_insert(insert, choose)?;
    let names: Vec<_> = source
        .columns()
        .iter()
        .map(|c| c.name().to_string())
        .collect();
    for output in &mut returning {
        output.expression.place(&|_, name| {
            let place = names.iter().position(|other| other == name);
            (0, place.unwrap_or_default())
        });
    }
    source.table.put_and_read(rows, false, |keys| {
        if returning.is_empty() {
            return Ok(Done {
                count: Some(keys.len()),
                keys: keys.values().cloned().collect(),
                ..Done::default()
            });
        }
        let mut rows = Vec::new();
        for key in keys.values() {
            let found = source.table.get(&stored_key(&source, key)?, &names)?;
            if found.is_none() && source.guarded {
                let message = format!("RETURNING cannot show a hidden row of {}", source.name);
                return Err(Failure::new(Error::AccessDenied, message));
            }
            let env = Env {
                rows: vec![found.map(Row::from)],
                slots: Vec::new(),
            };
            let outputs = returning.iter().map(|output| &output.expression);
            rows.push(values_of(outputs, &env)?);
        }
        Ok(Done {
            outputs: Some(returning.clone()),
            count: Some(rows.len()),
            rows,
            ..Done::default()
        })
    })
}

fn stored_key(source: &Source, key: &[Datum]) -> crate::Result<Record> {
    let columns = source.state.key_columns.iter().zip(key);
    columns
        .map(|(column, value)| column.read(value.clone()))
        .collect()
}

fn update(update: Update, choose: Chooser) -> Outcome<Done> {
    let source = &update.source;
    let mut changes = Vec::new();
    for mut key in select(choose(&update.query)?)? {
        let values = key.split_off(source.key.len());
        check_nulls(source, update.assigned.iter().zip(&values))?;
        let changed = given(source, &update.assigned, values);
        changes.push((stored_key(source, &key), changed));
    }
    let keys = source.table.update(changes)?;
    Ok(Done {
        count: Some(keys.len()),
        keys,
        ..Done::default()
    })
}

fn delete(delete: Delete, choose: Chooser) -> Outcome<Done> {
    let keys = select(choose(&delete.query)?)?;
    let stored = keys.iter().map(|key| stored_key(&delete.source, key));
    let count = delete.source.table.delete(stored.collect())?;
    Ok(Done {
        count: Some(count),
        keys,
        ..Done::default()
    })
}

fn define(database: &Database, binder: &mut Binder, statement: &Statement) -> Outcome<()> {
    match statement {
        Statement::CreateTable(node) => create_table(database, binder, node),
        Statement::DropTable(name) => database.drop_table(name),
        Statement::RenameTable { name, new } => database.rename_table(name, new),
        Statement::AlterColumns { name, changes } => {
            let changes = changes.iter().map(|change| changed(binder, change));
            let changes = changes.collect::<Outcome<Vec<_>>>()?;
            database.alter_table(name, &changes)
        }
        Statement::AddReference { name, reference } => {
            let keys = primary_key(database, &reference.table)?;
            database.add_foreign_key(name, &foreign_key(reference, &keys)?)
        }
        Statement::DropReference { name, constraint } => {
            database.drop_foreign_key(name, constraint)
        }
        Statement::CreateTrigger(node) => {
            let trigger = NewTrigger {
                name: node.name.clone(),
                wasm: wasm(binder, &node.wasm, "trigger")?,
                events: node.events.iter().map(|event| (*event).into()).collect(),
                timing: node.timing.into(),
                update_of: node.update_of.clone(),
            };
            database.create_trigger(&node.table, &trigger)
        }
        Statement::DropTrigger { name, table } => database.drop_trigger(table, name),
        Statement::CreateClass {
            name,
            wasm: given,
            replaces,
        } => database.create_class(name, wasm(binder, given, "class")?, *replaces),
        Statement::DropClass(name) => database.drop_class(name),
        Statement::SetTtl { name, ttl } => database.set_ttl(name, &ttl_of(ttl)),
        Statement::DropTtl(name) => database.drop_ttl(name),
        Statement::CreateIndex { table, index } => database.create_index(table, &index_of(index)),
        Statement::DropIndex { name, table } => database.drop_index(table, name),
        Statement::CreateSchema(name) => database.create_schema(name),
        Statement::DropSchema(name) => database.drop_schema(name),
        _ => Err(Failure::programming("The statement is not supported here")),
    }
}

fn ttl_of(ttl: &syntax::Ttl) -> Ttl {
    Ttl {
        column: ttl.column.clone(),
        microseconds: ttl.microseconds,
    }
}

fn index_of(index: &syntax::Index) -> Index {
    Index {
        name: index.name.clone(),
        columns: index.columns.clone(),
        unique: index.unique,
        text: index.text,
    }
}

fn wasm(binder: &mut Binder, node: &Node, kind: &str) -> Outcome<Arc<[u8]>> {
    let bound = binder.bind(node)?;
    let found = match bound.as_constant() {
        None => {
            let message = format!("The WASM of a {kind} must be a constant");
            return Err(Failure::programming(message));
        }
        Some(Value::Bytes(data)) => return Ok(Arc::from(&data[..])),
        Some(value) => value.type_name(),
    };
    let message = format!("A {kind} requires compiled WASM, not {found}");
    Err(Failure::Type(message))
}

fn column(binder: &mut Binder, node: &syntax::ColumnDefinition, key: bool) -> Outcome<NewColumn> {
    let field = Field {
        id: 0,
        name: node.name.clone(),
        ty: node.ty.parse()?,
        nullable: node.nullable && !key,
    };
    let made = Column::new(field, node.mask.clone(), String::new())?;
    let mut default = None;
    if let Some(given) = &node.default {
        let bound = binder.bind(given)?;
        if bound.as_constant().is_none() {
            let message = format!("The default of {} must be a constant", node.name);
            return Err(Failure::programming(message));
        }
        if !bound.is_null_constant() {
            let value = binder.assigned(given, bound, &made)?;
            let value = value.value(&Env::default())?.into_owned();
            default = Some(accepted(&made.field, value)?);
        }
    }
    Ok(NewColumn {
        name: node.name.clone(),
        ty: node.ty.clone(),
        nullable: made.field.nullable,
        default,
        auto: node.auto,
        mask: node.mask.clone(),
        computed: node.computed.clone(),
    })
}

fn changed(binder: &mut Binder, change: &syntax::Change) -> Outcome<Change> {
    Ok(match change {
        syntax::Change::Add(node) => Change::Add(column(binder, node, false)?),
        syntax::Change::Drop(name) => Change::Drop(name.clone()),
        syntax::Change::SetNullable { name, nullable } => Change::SetNullable {
            name: name.clone(),
            nullable: *nullable,
        },
        syntax::Change::Rename { old, new } => Change::Rename {
            old: old.clone(),
            new: new.clone(),
        },
    })
}

fn primary_key(database: &Database, name: &str) -> Outcome<Vec<String>> {
    let state = database.table(name)?.state()?;
    let columns = state.key_columns.iter();
    Ok(columns.map(|column| column.name().into()).collect())
}

fn foreign_key(node: &syntax::Reference, keys: &[String]) -> Outcome<ForeignKey> {
    let given = !node.references.is_empty();
    Ok(ForeignKey {
        name: node.name.clone(),
        columns: node.columns.clone(),
        table: node.table.clone(),
        references: if given { &node.references } else { keys }.to_vec(),
        on_delete: OnDelete::read(node.on_delete)?,
    })
}

fn create_table(
    database: &Database,
    binder: &mut Binder,
    node: &syntax::CreateTable,
) -> Outcome<()> {
    let short = |name: &str| name.strip_prefix("public.").unwrap_or(name).to_string();
    let columns = node.columns.iter().map(|given| {
        let key = node.primary_key.contains(&given.name);
        column(binder, given, key)
    });
    let columns = columns.collect::<Outcome<Vec<_>>>()?;
    let mut foreign_keys = Vec::new();
    for reference in &node.references {
        let keys = if short(&reference.table) == short(&node.name) {
            node.primary_key.clone()
        } else {
            primary_key(database, &reference.table)?
        };
        foreign_keys.push(foreign_key(reference, &keys)?);
    }
    let names = node.indexes.iter().map(|index| &index.name);
    let mut names: Vec<_> = names
        .chain(foreign_keys.iter().map(|key| &key.name))
        .collect();
    let count = names.len();
    names.sort();
    names.dedup();
    if names.len() != count {
        let message = format!(
            "Two indexes or constraints of {} have the same name",
            node.name
        );
        return Err(Failure::programming(message));
    }
    let new = NewTable {
        name: node.name.clone(),
        columns,
        primary_key: node.primary_key.clone(),
        foreign_keys,
        indexes: node.indexes.iter().map(index_of).collect(),
        ttl: node.ttl.as_ref().map(ttl_of),
    };
    database.create_table(&new)?;
    Ok(())
}
