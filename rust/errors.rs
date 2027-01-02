use std::fmt;
use std::io;
use std::path::PathBuf;

use crate::storage;
use crate::value::Value;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    DatabaseError,
    DatabaseExists,
    DatabaseNotFound,
    DatabaseClosed,
    SchemaExists,
    SchemaNotFound,
    SchemaNotEmpty,
    TableExists,
    TableNotFound,
    ReadOnlyTable,
    IndexExists,
    IndexNotFound,
    IndexOutdated,
    ForeignKeyExists,
    ForeignKeyNotFound,
    ForeignKeyViolation,
    ClassExists,
    ClassNotFound,
    TriggerExists,
    TriggerNotFound,
    CalloutNotFound,
    UserExists,
    UserNotFound,
    GroupExists,
    GroupNotFound,
    RowNotFound,
    AccessDenied,
    AccessRequired,
    AccessTooDeep,
    TooManyRetries,
    TriggerFailed,
    TriggerRejected,
    TriggerTooDeep,
    SequenceExhausted,
    DuplicateKey,
    OutcomeUnknown,
    CorruptionError,
}

impl Kind {
    pub fn name(self) -> String {
        format!("{self:?}")
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Sql {
    Data,
    Integrity,
    NotSupported,
    Operational,
    Programming,
}

#[derive(Clone, PartialEq, Debug)]
pub struct RowError {
    pub message: String,
    pub key: Option<Vec<Value<'static>>>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Rejection {
    pub trigger: String,
    pub errors: Vec<RowError>,
    pub changes: Vec<Option<usize>>,
}

#[derive(Debug)]
pub enum Failure {
    Type(String),
    Value(String),
    Index(usize),
    Database(Kind, String),
    Rejected(Box<Rejection>),
    Sql(Sql, String, Option<Box<Failure>>),
    Caused(Box<Failure>, Box<Failure>),
    Io(io::Error, Option<PathBuf>),
    Refused { saved: bool },
    Foreign(Thrown),
    Stopped(Thrown),
}

pub type Thrown = Box<dyn std::error::Error + Send + Sync>;

pub type Outcome<T> = Result<T, Failure>;

impl Failure {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Failure::Database(kind, message.into())
    }

    pub fn data(message: impl Into<String>) -> Self {
        Failure::Sql(Sql::Data, message.into(), None)
    }

    pub fn programming(message: impl Into<String>) -> Self {
        Failure::Sql(Sql::Programming, message.into(), None)
    }

    pub fn integrity(message: impl Into<String>) -> Self {
        Failure::Sql(Sql::Integrity, message.into(), None)
    }

    pub fn because(self, cause: Failure) -> Self {
        match self {
            Failure::Sql(kind, message, _) => Failure::Sql(kind, message, Some(Box::new(cause))),
            e => Failure::Caused(Box::new(e), Box::new(cause)),
        }
    }

    pub fn is_exception(&self) -> bool {
        !matches!(self, Failure::Stopped(_))
    }

    pub fn is_a(&self, wanted: Kind) -> bool {
        match self.kind() {
            Some(Kind::TriggerTooDeep) if wanted == Kind::TriggerFailed => true,
            kind => kind == Some(wanted),
        }
    }

    pub fn kind(&self) -> Option<Kind> {
        match self {
            Failure::Database(kind, _) => Some(*kind),
            Failure::Caused(failure, _) => failure.kind(),
            Failure::Rejected(_) => Some(Kind::TriggerRejected),
            _ => None,
        }
    }

    pub fn is_row_failure(&self) -> bool {
        matches!(self, Failure::Type(_) | Failure::Value(_))
            || self.kind() == Some(Kind::SequenceExhausted)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Type(message)
            | Failure::Value(message)
            | Failure::Database(_, message)
            | Failure::Sql(_, message, _) => f.write_str(message),
            Failure::Index(index) => write!(f, "{index}"),
            Failure::Rejected(rejection) => rejection.fmt(f),
            Failure::Caused(failure, _) => failure.fmt(f),
            Failure::Io(error, path) => match error.raw_os_error() {
                None => error.fmt(f),
                Some(code) => {
                    let shown = error.to_string();
                    let shown = shown.trim_end_matches(&format!(" (os error {code})"));
                    write!(f, "[Errno {code}] {shown}")?;
                    match path {
                        Some(path) => write!(f, ": '{}'", path.display()),
                        None => Ok(()),
                    }
                }
            },
            Failure::Refused { .. } => f.write_str("Some rows were refused"),
            Failure::Foreign(e) | Failure::Stopped(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Failure {}

impl fmt::Display for RowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.key {
            None => f.write_str(&self.message),
            Some(key) => write!(f, "{}: {}", self.message, crate::value::shown_key(key)),
        }
    }
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SHOWN: usize = 10;
        let shown = self.errors.iter().take(SHOWN).map(RowError::to_string);
        write!(
            f,
            "{}: {}",
            self.trigger,
            shown.collect::<Vec<_>>().join("; ")
        )?;
        match self.errors.len().checked_sub(SHOWN + 1) {
            Some(hidden) => write!(f, "; and {} more", hidden + 1),
            None => Ok(()),
        }
    }
}

impl From<crate::Error> for Failure {
    fn from(e: crate::Error) -> Self {
        match e {
            crate::Error::Type(message) => Failure::Type(message),
            crate::Error::Value(message) => Failure::Value(message),
            crate::Error::Index(index) => Failure::Index(index),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::Io(e, None)
    }
}

impl From<storage::Error> for Failure {
    fn from(e: storage::Error) -> Self {
        match e {
            storage::Error::Invalid(e) => e.into(),
            storage::Error::Corrupt(message) => Failure::new(Kind::CorruptionError, message),
            storage::Error::Io { error, path } => Failure::Io(error, path),
            storage::Error::Unknown { message, cause } => Failure::Caused(
                Box::new(Failure::new(Kind::OutcomeUnknown, message)),
                Box::new(Failure::Io(cause, None)),
            ),
            storage::Error::Stopped(e) => Failure::Stopped(e),
        }
    }
}
