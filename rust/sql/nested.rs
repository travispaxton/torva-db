use super::binder::Parameter;
use super::executor::{check_count, execute, execute_many, translated};
use super::expression::Datum;
use super::parser::parse;
use super::planner::plan;
use super::syntax::Statement;
use crate::engine::{Database, Given, Table};
use crate::errors::{Failure, Kind, Outcome};
use crate::settings::{Step, reached};
use crate::trigger::{Host, HostError, Hosted, Output};

const FATAL: [Kind; 3] = [
    Kind::TriggerTooDeep,
    Kind::CorruptionError,
    Kind::OutcomeUnknown,
];

pub struct Nested(Database);

impl Nested {
    pub fn new(database: &Database) -> Self {
        Nested(database.clone())
    }

    fn attempt<R>(&self, action: impl FnOnce() -> Outcome<R>) -> Hosted<R> {
        let done = self.0.undo_on_error(|| {
            reached(Step::Statement)?;
            action()
        });
        done.map_err(|e| match translated(e, false) {
            Failure::Sql(kind, message, cause) => {
                let fatal = cause.as_deref().is_some_and(|cause| {
                    let kind = cause.kind();
                    matches!(cause, Failure::Io(..))
                        || kind.is_some_and(|kind| FATAL.contains(&kind))
                });
                match cause {
                    Some(cause) if fatal => HostError::Stopped(*cause),
                    cause if self.0.is_broken() => {
                        HostError::Stopped(Failure::Sql(kind, message, cause))
                    }
                    _ => HostError::Statement(message),
                }
            }
            e => HostError::Stopped(e),
        })
    }

    fn run(&self, sql: &str, given: Vec<Vec<Datum>>, many: bool) -> Outcome<Output> {
        let (statement, count) = parse(sql)?;
        let allowed = matches!(
            statement,
            Statement::Select(_)
                | Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
        );
        if !allowed {
            let message = "A trigger can only select, insert, update and delete";
            return Err(Failure::programming(message));
        }
        let rows = given.into_iter().map(|row| {
            check_count(row.len(), count)?;
            Ok(row.into_iter().map(Ok).collect())
        });
        let rows = rows.collect::<Outcome<Vec<Vec<Parameter>>>>()?;
        if many {
            let results = execute_many(&self.0, sql, &statement, &rows, true)?;
            let counts = results.iter().filter_map(|result| result.count);
            return Ok(Output {
                columns: Vec::new(),
                rows: Vec::new(),
                count: counts.sum::<usize>() as u64,
            });
        }
        let parameters = rows.first().map_or(&[][..], Vec::as_slice);
        let done = execute(&self.0, sql, &statement, parameters, &plan)?;
        let outputs = done.outputs.unwrap_or_default();
        Ok(Output {
            columns: outputs.into_iter().map(|output| output.name).collect(),
            rows: done.rows,
            count: done.count.unwrap_or_default() as u64,
        })
    }
}

impl Host for Nested {
    fn execute(&self, sql: &str, given: Vec<Vec<Datum>>, many: bool) -> Hosted<Output> {
        self.attempt(|| self.run(sql, given, many))
    }

    fn insert(&self, table: u32, fields: &[u64], rows: Vec<Vec<Datum>>) -> Hosted<()> {
        self.attempt(|| {
            let table = Table::new(&self.0, table);
            let state = table.state()?;
            let given = rows.into_iter().map(|row| {
                let mut row: Vec<_> = row.into_iter().map(Some).collect();
                let slots = state.stored.iter().map(|column| {
                    let place = fields.iter().position(|id| *id == column.field.id)?;
                    let value = row.get_mut(place)?.take()?;
                    if value.is_null() && !column.field.nullable {
                        return None;
                    }
                    Some(column.read(value))
                });
                Given {
                    slots: slots.collect(),
                    ..Given::default()
                }
            });
            table.put_and_read(given.collect(), false, |_| Ok(()))
        })
    }
}
