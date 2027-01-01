use std::sync::Arc;

use super::hosting::Serving;
use super::state::{Given, Record, TableState, World};
use crate::catalog::{Column, TriggerDef};
use crate::errors::{Failure, Kind, Outcome, Rejection, RowError};
use crate::settings::{Step, reached};
use crate::sql::expression::Datum;
use crate::storage::Entry;
use crate::trigger::{Call, Event, Host, Inserting, Stopped, Timing, run};
use crate::value::Value;

pub type Changed = (Option<Record>, Option<Record>);
pub type Hosting = (Arc<dyn Host>, Vec<Inserting>);

fn is_same(a: &Datum, b: &Datum) -> bool {
    match (a, b) {
        (Value::Float(a), Value::Float(b)) => a.to_bits() == b.to_bits(),
        (a, b) => a == b,
    }
}

pub fn chosen(
    state: &TableState,
    trigger: &TriggerDef,
    event: Event,
    changes: &[Changed],
) -> Vec<usize> {
    let everything = event != Event::Update || trigger.update_of.is_empty();
    let places = trigger.update_of.iter().filter_map(|id| state.place(*id));
    let places: Vec<_> = places.collect();
    let is_changed = |change: &Changed| match change {
        (Some(old), Some(new)) => places.iter().any(|at| !is_same(&old[*at], &new[*at])),
        _ => true,
    };
    let kept = (0..changes.len()).filter(|i| everything || is_changed(&changes[*i]));
    kept.collect()
}

pub fn run_trigger(
    world: &World,
    state: &TableState,
    trigger: &TriggerDef,
    event: Event,
    changes: &[Changed],
    host: Option<Hosting>,
) -> Outcome<Vec<Record>> {
    reached(Step::Run {
        table: &state.full_name,
        event: event.text(),
        changes: changes.len(),
    })?;
    let places = trigger.fields.iter().filter_map(|id| state.place(*id));
    let places: Vec<_> = places.collect();
    let columns: Vec<Column> = places.iter().map(|at| state.stored[*at].clone()).collect();
    let listed = |record: &Option<Record>| -> Option<Record> {
        let shown = |at: &usize| {
            state.stored[*at]
                .shown(record.as_ref()?[*at].clone())
                .into()
        };
        places.iter().map(shown).collect()
    };
    let given: Vec<_> = changes
        .iter()
        .map(|(old, new)| (listed(old), listed(new)))
        .collect();
    let name = format!("{}.{}", state.table.name, trigger.name);
    let classes = world.catalog.linked(&trigger.classes)?;
    let execution = world.database.execution();
    let nested = world.database.firing() > usize::from(trigger.timing == Timing::After);
    if !nested {
        let more = execution.limits.fuel_per_row;
        execution.budget.add_fuel(more, changes.len());
    }
    let done = run(Call {
        wasm: &trigger.wasm,
        table: &state.full_name,
        event,
        timing: trigger.timing,
        columns: &columns,
        changes: &given,
        classes: &classes,
        services: &world.database.services(),
        caller: Arc::new(Serving::new(&world.database)),
        budget: &execution.budget,
        host,
    });
    let returned = done.and_then(|rows| {
        let rows = changes.iter().zip(rows).map(|((_, new), row)| {
            let mut given: Given = new.clone().unwrap_or_default().into();
            for ((at, column), value) in places.iter().zip(&columns).zip(row) {
                given.slots[*at] = Some(column.read(value));
            }
            state.completed(&given)
        });
        Ok(rows.collect::<crate::Result<_>>()?)
    });
    let key_of = |change: usize| {
        let (old, new) = &changes[change];
        let record = old.as_ref().or(new.as_ref())?;
        let key: Vec<_> = state.key.iter().map(|at| record[*at].clone()).collect();
        Some(state.shown_key(&key))
    };
    returned.map_err(|e| match e {
        Stopped::Rejected(errors) => {
            let made = errors.iter().map(|(change, message)| RowError {
                message: message.clone(),
                key: change.and_then(key_of),
            });
            Failure::Rejected(Box::new(Rejection {
                trigger: name,
                errors: made.collect(),
                changes: errors.iter().map(|(change, _)| *change).collect(),
            }))
        }
        Stopped::Failed(e @ (Failure::Value(_) | Failure::Type(_))) => {
            let shown = Failure::new(Kind::TriggerFailed, format!("{name}: {e}"));
            Failure::Caused(Box::new(shown), Box::new(e))
        }
        Stopped::Failed(e) => e,
    })
}

pub fn fire(
    world: &World,
    state: &TableState,
    event: Event,
    mut changes: Vec<Changed>,
) -> Outcome<Vec<Record>> {
    if !changes.is_empty() {
        for trigger in state.table.fired(event, Timing::Before) {
            let chosen = chosen(state, trigger, event, &changes);
            if chosen.is_empty() {
                continue;
            }
            let given: Vec<_> = chosen.iter().map(|i| changes[*i].clone()).collect();
            let returned = run_trigger(world, state, trigger, event, &given, None);
            let returned = returned.map_err(|e| match e {
                Failure::Rejected(mut rejection) => {
                    for change in rejection.changes.iter_mut().flatten() {
                        *change = chosen[*change];
                    }
                    Failure::Rejected(rejection)
                }
                e => e,
            })?;
            for (i, record) in chosen.into_iter().zip(returned) {
                changes[i].1 = Some(record);
            }
        }
    }
    let news = changes.into_iter().map(|(_, new)| new.unwrap_or_default());
    Ok(news.collect())
}

pub fn fire_deletes(world: &World, state: &TableState, entries: &[Entry]) -> Outcome<()> {
    if entries.is_empty() || !state.table.fires(Event::Delete, Timing::Before) {
        return Ok(());
    }
    let olds = entries
        .iter()
        .map(|entry| Ok((Some(state.decode(entry)?), None)));
    let olds = olds.collect::<Outcome<Vec<Changed>>>()?;
    for trigger in state.table.fired(Event::Delete, Timing::Before) {
        run_trigger(world, state, trigger, Event::Delete, &olds, None)?;
    }
    Ok(())
}

pub fn check_unchanged(state: &TableState, before: &Record, after: &Record) -> Outcome<()> {
    let table = &state.table;
    let fixed = |id: &u64| table.schema().primary_key.contains(id) || table.sequences.contains(id);
    for (column, (before, after)) in state.stored.iter().zip(before.iter().zip(after)) {
        if fixed(&column.field.id) && before != after {
            return Err(Failure::new(
                Kind::TriggerFailed,
                format!(
                    "{}: a trigger cannot change {} here",
                    table.name,
                    column.name()
                ),
            ));
        }
    }
    Ok(())
}
