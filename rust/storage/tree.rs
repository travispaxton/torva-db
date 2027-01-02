use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::merge::Source;
use super::{
    DELETED, Entry, Error, Key, Memory, Range, Reader, Result, Scan, Segment, corrupt, length,
};
use crate::codec::{Field, RecordCodec, normal};

#[derive(Clone, Default)]
pub struct Snapshot {
    memory: Arc<Memory>,
    segments: Arc<[Arc<Segment>]>,
}

impl Snapshot {
    pub fn find(&self, key: &Key) -> Result<Option<(u32, Arc<[u8]>)>> {
        let mut found = self.memory.get(key);
        for segment in self.segments.iter().rev() {
            if found.is_some() {
                break;
            }
            found = segment.get(key)?;
        }
        Ok(found.filter(|(version, _)| *version != DELETED))
    }

    pub fn scan(&self, range: Range) -> Scan {
        let mut sources: Vec<Source> = vec![Box::new(self.memory.clone().scan(range.clone()))];
        for segment in self.segments.iter().rev() {
            sources.push(Box::new(segment.clone().scan(range.clone())));
        }
        Scan::new(sources, range.reverse, false)
    }

    pub fn changed(&self) -> Scan {
        let rows = self.memory.clone().scan(Range::default());
        Scan::new(vec![Box::new(rows)], false, true)
    }

    pub fn changes(&self) -> usize {
        self.memory.len()
    }

    pub fn segments(&self) -> &[Arc<Segment>] {
        &self.segments
    }

    pub fn rows(&self) -> u64 {
        let segments = self.segments.iter().map(|segment| segment.rows());
        self.memory.len() as u64 + segments.sum::<u64>()
    }
}

pub struct Tree {
    id: u32,
    directory: PathBuf,
    codec: RecordCodec,
    current: Mutex<Snapshot>,
}

impl Tree {
    pub fn open(id: u32, fields: Vec<Field>, directory: &Path, files: &[u64]) -> Result<Self> {
        let tree = Tree {
            id,
            directory: directory.into(),
            codec: RecordCodec::new(fields)?,
            current: Mutex::default(),
        };
        let segments = files.iter().map(|file| {
            let segment = Segment::open(&tree.file(*file), tree.fields().to_vec());
            segment.map(Arc::new)
        });
        let segments = segments.collect::<Result<_>>()?;
        tree.current().segments = segments;
        Ok(tree)
    }

    fn current(&self) -> MutexGuard<'_, Snapshot> {
        self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn fields(&self) -> &[Field] {
        self.codec.fields()
    }

    pub fn file(&self, file: u64) -> PathBuf {
        self.directory.join(format!("{}-{file:08}.vst", self.id))
    }

    pub fn snapshot(&self) -> Snapshot {
        self.current().clone()
    }

    pub fn put(&self, entries: impl IntoIterator<Item = Entry>) {
        let mut current = self.current();
        let memory = Arc::make_mut(&mut current.memory);
        entries.into_iter().for_each(|entry| memory.put(entry));
    }

    pub fn flushed(&self, segments: Vec<Arc<Segment>>) {
        *self.current() = Snapshot {
            memory: Arc::default(),
            segments: segments.into(),
        };
    }

    pub fn pack(&self, entries: &[Entry]) -> Result<Vec<u8>> {
        let mut rows = Vec::new();
        for entry in entries {
            let key = self.codec.encode(&entry.key)?;
            rows.extend(entry.version.to_le_bytes());
            rows.extend(length(&key)?);
            rows.extend(length(&entry.value)?);
            rows.extend(key);
            rows.extend_from_slice(&entry.value);
        }
        let mut section = self.id.to_le_bytes().to_vec();
        section.extend(length(&rows)?);
        section.extend(rows);
        Ok(section)
    }

    pub fn unpack(&self, rows: &[u8]) -> Result<Vec<Entry>> {
        let damaged = || Error::Corrupt(format!("Invalid log entry of {}", self.id));
        let (mut rows, mut entries) = (Reader(rows), Vec::new());
        while !rows.0.is_empty() {
            let parts = (rows.u32(), rows.size(), rows.size());
            let (Some(version), Some(key), Some(value)) = parts else {
                return Err(damaged());
            };
            let key = self.codec.decode(rows.take(key).ok_or_else(damaged)?)?;
            let key = self.fields().iter().zip(&key).map(|(f, v)| normal(f, v));
            entries.push(Entry {
                key: key.collect::<crate::Result<_>>()?,
                version,
                value: rows.take(value).ok_or_else(damaged)?.into(),
            });
        }
        Ok(entries)
    }
}

pub fn sections(payload: &[u8]) -> Result<Vec<(u32, &[u8])>> {
    let (mut payload, mut found) = (Reader(payload), Vec::new());
    while !payload.0.is_empty() {
        let parts = (payload.u32(), payload.size());
        let (Some(id), Some(size)) = parts else {
            return corrupt("Invalid log section");
        };
        let Some(rows) = payload.take(size) else {
            return corrupt("Invalid log section");
        };
        found.push((id, rows));
    }
    Ok(found)
}
