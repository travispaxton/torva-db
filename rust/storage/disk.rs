use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Arc, PoisonError, RwLock};

use rustix::io::Errno;

use super::{Error, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Read,
    Extend,
    Replace,
}

pub trait Disk: Send + Sync {
    fn open(&self, path: &Path, access: Access) -> Result<File>;
    fn write(&self, file: &File, data: &[u8], position: u64) -> Result<usize>;
    fn truncate(&self, file: &File, size: u64) -> Result<()>;
    fn rename(&self, from: &Path, to: &Path) -> Result<()>;
    fn sync(&self, file: &File) -> Result<()>;
    fn create_directory(&self, path: &Path) -> Result<()>;
    fn remove(&self, path: &Path) -> Result<()>;
    fn remove_directory(&self, path: &Path) -> Result<()>;
}

pub struct Native;

fn retried<T>(mut call: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match call() {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            done => return done,
        }
    }
}

type Synced = rustix::io::Result<()>;

#[cfg_attr(not(target_vendor = "apple"), allow(dead_code))]
fn full_or_plain(full: impl FnOnce() -> Synced, plain: impl FnOnce() -> Synced) -> Synced {
    match full() {
        Err(Errno::NOTSUP | Errno::INVAL | Errno::NOTTY) => plain(),
        done => done,
    }
}

#[cfg(target_vendor = "apple")]
fn sync(file: &File) -> Synced {
    full_or_plain(
        || rustix::fs::fcntl_fullfsync(file),
        || rustix::fs::fsync(file),
    )
}

#[cfg(not(target_vendor = "apple"))]
fn sync(file: &File) -> Synced {
    rustix::fs::fsync(file)
}

impl Disk for Native {
    fn open(&self, path: &Path, access: Access) -> Result<File> {
        let mut options = OpenOptions::new();
        options.read(true).mode(0o644);
        if access != Access::Read {
            options.write(true).create(true);
            options.truncate(access == Access::Replace);
        }
        retried(|| options.open(path)).map_err(Error::at(path))
    }

    fn write(&self, file: &File, data: &[u8], position: u64) -> Result<usize> {
        Ok(retried(|| file.write_at(data, position))?)
    }

    fn truncate(&self, file: &File, size: u64) -> Result<()> {
        Ok(retried(|| file.set_len(size))?)
    }

    fn rename(&self, from: &Path, to: &Path) -> Result<()> {
        std::fs::rename(from, to).map_err(Error::at(to))
    }

    fn sync(&self, file: &File) -> Result<()> {
        Ok(retried(|| sync(file).map_err(io::Error::from))?)
    }

    fn create_directory(&self, path: &Path) -> Result<()> {
        std::fs::create_dir(path).map_err(Error::at(path))
    }

    fn remove(&self, path: &Path) -> Result<()> {
        std::fs::remove_file(path).map_err(Error::at(path))
    }

    fn remove_directory(&self, path: &Path) -> Result<()> {
        std::fs::remove_dir(path).map_err(Error::at(path))
    }
}

static DISK: RwLock<Option<Arc<dyn Disk>>> = RwLock::new(None);

pub fn set_disk(disk: Option<Arc<dyn Disk>>) {
    *DISK.write().unwrap_or_else(PoisonError::into_inner) = disk;
}

pub(super) fn disk() -> Arc<dyn Disk> {
    let disk = DISK.read().unwrap_or_else(PoisonError::into_inner);
    disk.clone().unwrap_or_else(|| Arc::new(Native))
}

pub(super) fn write_all(file: &File, mut data: &[u8], mut position: u64) -> Result<()> {
    let disk = disk();
    while !data.is_empty() {
        let written = disk.write(file, data, position)?;
        if written == 0 {
            return Err(io::Error::from(ErrorKind::WriteZero).into());
        }
        data = &data[written..];
        position += written as u64;
    }
    Ok(())
}

pub fn create_directory(path: &Path) -> Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let made = disk().create_directory(path);
    if made.is_err() && path.is_dir() {
        return Ok(());
    }
    made
}

pub fn remove(path: &Path) -> Result<()> {
    disk().remove(path)
}

pub fn remove_directory(path: &Path) -> Result<()> {
    disk().remove_directory(path)
}

pub fn sync_directory(path: &Path) -> Result<()> {
    let disk = disk();
    disk.sync(&disk.open(path, Access::Read)?)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn a_plain_sync_is_only_a_fallback() {
        for (full, falls_back, expected) in [
            (Ok(()), false, Ok(())),
            (Err(Errno::NOTSUP), true, Ok(())),
            (Err(Errno::IO), false, Err(Errno::IO)),
        ] {
            let called = Cell::new(false);
            let plain = || {
                called.set(true);
                Ok(())
            };
            assert_eq!(full_or_plain(|| full, plain), expected);
            assert_eq!(called.get(), falls_back);
        }
    }
}
