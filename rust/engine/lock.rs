use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{ThreadId, current};
use std::time::Duration;

use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;

use crate::errors::{Failure, Kind, Outcome};
use crate::settings::interrupted;

pub const LOCK: &str = "root.lock";
pub const CALLOUTS_LOCK: &str = "callouts.lock";
const PATIENCE: Duration = Duration::from_millis(50);

pub fn wrong<T>(message: &str) -> Outcome<T> {
    Err(Failure::new(Kind::DatabaseError, message))
}

#[derive(Default)]
struct Owner {
    thread: Option<ThreadId>,
    depth: usize,
}

#[derive(Default)]
pub struct Gate {
    owner: Mutex<Owner>,
    freed: Condvar,
}

impl Gate {
    fn owner(&self) -> MutexGuard<'_, Owner> {
        self.owner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn acquire(&self) -> Outcome<()> {
        let thread = current().id();
        let mut owner = self.owner();
        while owner.thread.is_some_and(|other| other != thread) {
            let waited = self.freed.wait_timeout(owner, PATIENCE);
            let (freed, timeout) = waited.unwrap_or_else(PoisonError::into_inner);
            owner = freed;
            if timeout.timed_out() {
                drop(owner);
                interrupted()?;
                owner = self.owner();
            }
        }
        owner.thread = Some(thread);
        owner.depth += 1;
        Ok(())
    }

    pub fn release(&self) {
        let mut owner = self.owner();
        owner.depth = owner.depth.saturating_sub(1);
        if owner.depth == 0 {
            owner.thread = None;
            self.freed.notify_one();
        }
    }

    pub fn is_mine(&self) -> bool {
        self.owner().thread == Some(current().id())
    }
}

type FileId = (u64, u64);

thread_local! {
    static HELD: RefCell<BTreeSet<(u32, FileId)>> = const { RefCell::new(BTreeSet::new()) };
}

fn file_id(file: &File) -> Outcome<FileId> {
    let found = file.metadata()?;
    Ok((found.dev(), found.ino()))
}

pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl FileLock {
    pub fn acquire(directory: &Path, name: &str) -> Outcome<Self> {
        let path = directory.join(name);
        loop {
            let mut options = OpenOptions::new();
            options.read(true).write(true).create(true).mode(0o644);
            let file = options.open(&path);
            let file = file.map_err(|e| Failure::Io(e, Some(path.clone())))?;
            let lock = FileLock {
                file,
                path: path.clone(),
            };
            lock.check_holder()?;
            lock.flock(FlockOperation::LockExclusive)?;
            if lock.is_current()? {
                return Ok(lock);
            }
        }
    }

    fn flock(&self, operation: FlockOperation) -> Outcome<()> {
        loop {
            match flock(&self.file, operation) {
                Ok(()) => return Ok(()),
                Err(Errno::INTR) => interrupted()?,
                Err(e) => return Err(std::io::Error::from(e).into()),
            }
        }
    }

    fn held(&self) -> Outcome<(u32, FileId)> {
        Ok((std::process::id(), file_id(&self.file)?))
    }

    fn check_holder(&self) -> Outcome<()> {
        let held = self.held()?;
        if HELD.with_borrow(|known| known.contains(&held)) {
            return wrong(if self.path.ends_with(CALLOUTS_LOCK) {
                "This thread is already running the callouts of this database"
            } else {
                "This thread is in a transaction on another handle of this database"
            });
        }
        Ok(())
    }

    pub fn hold(&self) -> Outcome<()> {
        self.check_holder()?;
        self.flock(FlockOperation::LockExclusive)?;
        let held = self.held()?;
        HELD.with_borrow_mut(|known| known.insert(held));
        Ok(())
    }

    pub fn free(&self) -> Outcome<()> {
        let held = self.held()?;
        HELD.with_borrow_mut(|known| known.remove(&held));
        self.flock(FlockOperation::Unlock)
    }

    pub fn is_current(&self) -> Outcome<bool> {
        match std::fs::metadata(&self.path) {
            Ok(found) => Ok((found.dev(), found.ino()) == file_id(&self.file)?),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Failure::Io(e, Some(self.path.clone()))),
        }
    }
}
