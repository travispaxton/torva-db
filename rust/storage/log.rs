use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, PoisonError, RwLock};

use super::disk::{Access, disk, write_all};
use super::{Reader, Result, corrupt, length};

const MAGIC: &[u8; 4] = b"TWAL";
const FRAME: usize = 20;

pub struct Log {
    path: PathBuf,
    file: RwLock<Option<Arc<File>>>,
    end: AtomicU64,
    durable: AtomicU64,
}

fn checksum(position: u64, durable: u64, payload: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&position.to_le_bytes());
    hasher.update(&durable.to_le_bytes());
    hasher.update(payload);
    hasher.finalize()
}

fn frame(data: &[u8], position: usize) -> Option<(u64, &[u8])> {
    let mut reader = Reader(data.get(position..)?);
    let magic = reader.take(MAGIC.len())?;
    let (durable, size, crc) = (reader.u64()?, reader.size()?, reader.u32()?);
    let payload = reader.take(size)?;
    let valid = magic == MAGIC && checksum(position as u64, durable, payload) == crc;
    valid.then_some((durable, payload))
}

impl Log {
    pub fn open(path: &Path) -> Result<Self> {
        let file = disk().open(path, Access::Extend)?;
        Ok(Log {
            path: path.into(),
            file: RwLock::new(Some(Arc::new(file))),
            end: AtomicU64::new(0),
            durable: AtomicU64::new(0),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn end(&self) -> u64 {
        self.end.load(SeqCst)
    }

    fn file(&self) -> Result<Arc<File>> {
        let file = self.file.read().unwrap_or_else(PoisonError::into_inner);
        let closed = || std::io::Error::from(rustix::io::Errno::BADF);
        Ok(file.clone().ok_or_else(closed)?)
    }

    pub fn close(&self) {
        *self.file.write().unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub fn grown(&self) -> Result<bool> {
        Ok(self.file()?.metadata()?.len() != self.end())
    }

    pub fn replay(&self) -> Result<Vec<Vec<u8>>> {
        let (file, shown) = (self.file()?, self.path.display());
        let size = file.metadata()?.len();
        if size < self.end() {
            return corrupt(format!("Truncated log: {shown}"));
        }
        let mut data = vec![0; size as usize];
        file.read_exact_at(&mut data, 0)?;
        let (mut payloads, mut position) = (Vec::new(), self.end() as usize);
        while let Some((_, payload)) = frame(&data, position) {
            position += FRAME + payload.len();
            payloads.push(payload.to_vec());
        }
        for later in position + 1..data.len() {
            if data[later..].starts_with(MAGIC)
                && frame(&data, later).is_some_and(|(durable, _)| durable > position as u64)
            {
                return corrupt(format!("Bad frame at byte {position} of {shown}"));
            }
        }
        if position < data.len() {
            disk().truncate(&file, position as u64)?;
        }
        disk().sync(&file)?;
        self.end.store(position as u64, SeqCst);
        self.durable.store(position as u64, SeqCst);
        Ok(payloads)
    }

    pub fn append(&self, payload: &[u8], sync: bool) -> Result<()> {
        let (file, disk, end) = (self.file()?, disk(), self.end());
        let durable = self.durable.load(SeqCst);
        let mut data = MAGIC.to_vec();
        data.extend(durable.to_le_bytes());
        data.extend(length(payload)?);
        data.extend(checksum(end, durable, payload).to_le_bytes());
        data.extend(payload);
        let written = write_all(&file, &data, end);
        let saved = written.and_then(|()| if sync { disk.sync(&file) } else { Ok(()) });
        if let Err(e) = saved {
            disk.truncate(&file, end)
                .and_then(|()| disk.sync(&file))
                .map_err(|e| e.unsure("A failed write could not be undone"))?;
            return Err(e);
        }
        let end = end + data.len() as u64;
        self.end.store(end, SeqCst);
        if sync {
            self.durable.store(end, SeqCst);
        }
        Ok(())
    }

    pub fn sync(&self) -> Result<()> {
        if self.durable.load(SeqCst) != self.end() {
            disk().sync(&*self.file()?)?;
            self.durable.store(self.end(), SeqCst);
        }
        Ok(())
    }
}
