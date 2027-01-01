pub mod access;
pub mod catalog;
pub mod codec;
pub mod computed;
pub mod engine;
pub mod errors;
pub mod moment;
pub mod number;
#[cfg(feature = "python")]
mod python;
pub mod settings;
pub mod sql;
pub mod storage;
pub mod system;
pub mod text;
pub mod trigger;
pub mod value;

use std::fmt;

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Error {
    Type(String),
    Value(String),
    Index(usize),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Type(message) | Error::Value(message) => f.write_str(message),
            Error::Index(index) => write!(f, "{index}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Value(message.into()))
}
