use pyo3::exceptions::{
    PyException, PyIndexError, PyOSError, PyOverflowError, PyRuntimeError, PyTypeError,
    PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::PyTuple;

use super::storage::from_io;
use super::to_python;
use crate::errors::{Failure, Kind, Outcome, RowError, Sql, Thrown};
use crate::sql::expression::Datum;

const KINDS: [Kind; 36] = [
    Kind::TriggerTooDeep,
    Kind::TriggerFailed,
    Kind::DatabaseExists,
    Kind::DatabaseNotFound,
    Kind::DatabaseClosed,
    Kind::SchemaExists,
    Kind::SchemaNotFound,
    Kind::SchemaNotEmpty,
    Kind::TableExists,
    Kind::TableNotFound,
    Kind::ReadOnlyTable,
    Kind::IndexExists,
    Kind::IndexNotFound,
    Kind::IndexOutdated,
    Kind::ForeignKeyExists,
    Kind::ForeignKeyNotFound,
    Kind::ForeignKeyViolation,
    Kind::ClassExists,
    Kind::ClassNotFound,
    Kind::TriggerExists,
    Kind::TriggerNotFound,
    Kind::CalloutNotFound,
    Kind::UserExists,
    Kind::UserNotFound,
    Kind::GroupExists,
    Kind::GroupNotFound,
    Kind::RowNotFound,
    Kind::AccessDenied,
    Kind::AccessRequired,
    Kind::AccessTooDeep,
    Kind::TooManyRetries,
    Kind::SequenceExhausted,
    Kind::DuplicateKey,
    Kind::OutcomeUnknown,
    Kind::CorruptionError,
    Kind::DatabaseError,
];

pub fn tuple_of<'py>(py: Python<'py>, values: &[Datum]) -> PyResult<Bound<'py, PyTuple>> {
    let values = values.iter().map(|value| to_python(py, value));
    PyTuple::new(py, values.collect::<PyResult<Vec<_>>>()?)
}

pub fn row_errors<'py>(py: Python<'py>, errors: &[RowError]) -> PyResult<Bound<'py, PyTuple>> {
    let class = py.import("torva_db.errors")?.getattr("RowError")?;
    let made = errors.iter().map(|error| {
        let key = error
            .key
            .as_ref()
            .map(|key| tuple_of(py, key))
            .transpose()?;
        class.call1((&error.message, key))
    });
    PyTuple::new(py, made.collect::<PyResult<Vec<_>>>()?)
}

fn made(py: Python<'_>, module: &str, name: &str, message: String) -> PyResult<PyErr> {
    let class = py.import(module)?.getattr(name)?;
    Ok(PyErr::from_value(class.call1((message,))?))
}

fn rethrown(e: Thrown) -> PyErr {
    match e.downcast::<PyErr>() {
        Ok(e) => *e,
        Err(e) => PyRuntimeError::new_err(e.to_string()),
    }
}

fn converted(py: Python<'_>, e: Failure) -> PyResult<PyErr> {
    Ok(match e {
        Failure::Type(message) => PyTypeError::new_err(message),
        Failure::Value(message) => PyValueError::new_err(message),
        Failure::Index(index) => PyIndexError::new_err(index),
        Failure::Database(kind, message) => made(py, "torva_db.errors", &kind.name(), message)?,
        Failure::Rejected(rejection) => {
            let class = py.import("torva_db.errors")?.getattr("TriggerRejected")?;
            let errors = row_errors(py, &rejection.errors)?;
            let changes = PyTuple::new(py, &rejection.changes)?;
            PyErr::from_value(class.call1((&rejection.trigger, errors, changes))?)
        }
        Failure::Sql(kind, message, cause) => {
            let name = match kind {
                Sql::Data => "DataError",
                Sql::Integrity => "IntegrityError",
                Sql::NotSupported => "NotSupportedError",
                Sql::Operational => "OperationalError",
                Sql::Programming => "ProgrammingError",
            };
            let error = made(py, "torva_db.dbapi", name, message)?;
            if let Some(cause) = cause {
                error.set_cause(py, Some(converted(py, *cause)?));
            }
            error
        }
        Failure::Caused(error, cause) => {
            let error = converted(py, *error)?;
            error.set_cause(py, Some(converted(py, *cause)?));
            error
        }
        Failure::Io(error, path) => from_io(py, error, path)?,
        Failure::Refused { .. } => PyRuntimeError::new_err("Some rows were refused"),
        Failure::Foreign(e) | Failure::Stopped(e) => rethrown(e),
    })
}

impl From<Failure> for PyErr {
    fn from(e: Failure) -> Self {
        Python::attach(|py| converted(py, e).unwrap_or_else(|e| e))
    }
}

pub fn thrown(py: Python<'_>, e: PyErr) -> Failure {
    if e.is_instance_of::<PyException>(py) {
        Failure::Foreign(Box::new(e))
    } else {
        Failure::Stopped(Box::new(e))
    }
}

pub fn understood(py: Python<'_>, e: PyErr) -> Failure {
    let message = || e.value(py).to_string();
    if e.is_instance_of::<PyTypeError>(py) {
        return Failure::Type(message());
    }
    if e.is_instance_of::<PyValueError>(py) || e.is_instance_of::<PyOverflowError>(py) {
        return Failure::Value(message());
    }
    if e.is_instance_of::<PyOSError>(py) {
        return Failure::Io(std::io::Error::other(e), None);
    }
    let known = |kind: &&Kind| {
        let class = py.import("torva_db.errors").ok();
        let class = class.and_then(|module| module.getattr(kind.name()).ok());
        class.is_some_and(|class| e.matches(py, class).unwrap_or(false))
    };
    match KINDS.iter().find(known) {
        Some(kind) => Failure::new(*kind, message()),
        None => thrown(py, e),
    }
}

pub fn attached<R>(action: impl FnOnce(Python<'_>) -> PyResult<R>) -> Outcome<R> {
    Python::attach(|py| action(py).map_err(|e| understood(py, e)))
}
