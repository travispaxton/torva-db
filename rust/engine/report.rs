use std::collections::BTreeMap;

use crate::errors::{Failure, Outcome, Rejection, RowError};
use crate::sql::expression::Datum;

#[derive(Default)]
pub struct Collected {
    pub rows: BTreeMap<usize, Vec<RowError>>,
    pub every_row: Vec<RowError>,
}

pub enum Report {
    Strict,
    Collected(Collected),
}

impl Collected {
    fn add(&mut self, rows: &[usize], error: &RowError) {
        for row in rows {
            self.rows.entry(*row).or_default().push(error.clone());
        }
        if rows.is_empty() {
            self.every_row.push(error.clone());
        }
    }
}

impl Report {
    pub fn collected() -> Self {
        Report::Collected(Collected::default())
    }

    pub fn add(&mut self, rows: &[usize], error: Failure, winners: &[usize]) -> Outcome<()> {
        let Report::Collected(found) = self else {
            return Err(error);
        };
        if !error.is_exception() {
            return Err(error);
        }
        let kind = error.kind().map(|kind| format!("{}: ", kind.name()));
        let error = RowError {
            message: format!("{}{error}", kind.unwrap_or_default()),
            key: None,
        };
        let sooner = match (rows.iter().min(), winners.iter().min()) {
            (Some(first), Some(second)) => first < second,
            _ => false,
        };
        found.add(if sooner { winners } else { rows }, &error);
        Ok(())
    }

    pub fn refused(&mut self, row: usize, error: Failure) -> Outcome<()> {
        if error.is_row_failure() {
            self.add(&[row], error, &[])
        } else {
            Err(error)
        }
    }

    pub fn missing(&mut self, row: usize, key: Vec<Datum>) {
        if let Report::Collected(found) = self {
            let error = RowError {
                message: "No such row".into(),
                key: Some(key),
            };
            found.add(&[row], &error);
        }
    }

    pub fn rejected(&mut self, error: Failure, rows: impl Fn(usize) -> Vec<usize>) -> Outcome<()> {
        match (self, error) {
            (Report::Collected(found), Failure::Rejected(rejection)) => {
                let Rejection {
                    errors, changes, ..
                } = *rejection;
                for (error, change) in errors.iter().zip(changes) {
                    found.add(&change.map(&rows).unwrap_or_default(), error);
                }
                Ok(())
            }
            (_, error) => Err(error),
        }
    }

    pub fn check(&self, saved: bool) -> Outcome<()> {
        match self {
            Report::Collected(found) if !found.rows.is_empty() || !found.every_row.is_empty() => {
                Err(Failure::Refused { saved })
            }
            _ => Ok(()),
        }
    }
}
