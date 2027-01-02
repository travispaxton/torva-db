mod disk;
mod log;
mod memory;
mod merge;
mod root;
mod segment;
mod tree;

use std::cmp::Ordering;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use disk::{
    Access, Disk, Native, create_directory, remove, remove_directory, set_disk, sync_directory,
};
pub use log::Log;
pub use memory::Memory;
pub use merge::Scan;
pub use root::Root;
pub use segment::{Segment, Writer};
pub use tree::{Snapshot, Tree, sections};

use crate::value::Value;

pub const DELETED: u32 = 0;

pub type Key = Arc<[Value<'static>]>;

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub key: Key,
    pub version: u32,
    pub value: Arc<[u8]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Side {
    Before,
    At,
    After,
}

#[derive(Clone, Debug)]
pub struct Point {
    pub key: Key,
    pub side: Side,
}

pub fn compare(a: &[Value], b: &[Value]) -> Ordering {
    let pairs = a.iter().zip(b);
    let mut orders = pairs.map(|(a, b)| a.partial_cmp(b).unwrap_or(Ordering::Equal));
    orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

impl Ord for Point {
    fn cmp(&self, other: &Self) -> Ordering {
        let sides = || self.side.cmp(&other.side);
        let lengths = || {
            let order = self.key.len().cmp(&other.key.len());
            if self.side == Side::After {
                order.reverse()
            } else {
                order
            }
        };
        compare(&self.key, &other.key)
            .then_with(sides)
            .then_with(lengths)
    }
}

impl PartialOrd for Point {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Point {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Point {}

#[derive(Clone, Debug, Default)]
pub struct Range {
    pub lower: Option<Point>,
    pub upper: Option<Point>,
    pub reverse: bool,
}

#[derive(Debug)]
pub enum Error {
    Invalid(crate::Error),
    Corrupt(String),
    Io {
        error: io::Error,
        path: Option<PathBuf>,
    },
    Unknown {
        message: &'static str,
        cause: io::Error,
    },
    Stopped(Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    fn at(path: &Path) -> impl FnOnce(io::Error) -> Self {
        let path = Some(path.to_path_buf());
        |error| Error::Io { error, path }
    }

    fn unsure(self, message: &'static str) -> Self {
        match self {
            Error::Io { error, .. } => Error::Unknown {
                message,
                cause: error,
            },
            other => other,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Invalid(e) => e.fmt(f),
            Error::Corrupt(message) => f.write_str(message),
            Error::Io { error, path: None } => error.fmt(f),
            Error::Io {
                error,
                path: Some(path),
            } => write!(f, "{error}: {}", path.display()),
            Error::Unknown { message, cause } => write!(f, "{message}: {cause}"),
            Error::Stopped(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<crate::Error> for Error {
    fn from(e: crate::Error) -> Self {
        Error::Invalid(e)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Error::Io { error, path: None }
    }
}

fn corrupt<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Corrupt(message.into()))
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(size)?;
        self.0 = rest;
        Some(taken)
    }

    fn u32(&mut self) -> Option<u32> {
        let bytes = self.take(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(bytes))
    }

    fn size(&mut self) -> Option<usize> {
        self.u32()?.try_into().ok()
    }

    fn u64(&mut self) -> Option<u64> {
        let bytes = self.take(8)?.try_into().ok()?;
        Some(u64::from_le_bytes(bytes))
    }
}

fn length(data: &[u8]) -> Result<[u8; 4]> {
    match u32::try_from(data.len()) {
        Ok(size) => Ok(size.to_le_bytes()),
        Err(_) => Ok(crate::invalid("The data is too large")?),
    }
}
