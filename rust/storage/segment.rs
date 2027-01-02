use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::disk::{Access, disk, write_all};
use super::{
    DELETED, Entry, Error, Key, Point, Range, Reader, Result, Side, compare, corrupt, length,
};
use crate::codec::{Field, KeyCodec};
use crate::value::Value;

const MAGIC: &[u8; 4] = b"TVDB";
const FOOTER: usize = 32;
const ROW: usize = 5;
const BUFFER: usize = 1 << 20;

struct Location {
    offset: u64,
    length: usize,
    checksum: u32,
}

pub struct Segment {
    path: PathBuf,
    file: File,
    fields: Vec<Field>,
    version: u32,
    rows: u64,
    blocks: Vec<Location>,
    first_keys: KeyCodec,
}

struct Block {
    keys: KeyCodec,
    data: Vec<u8>,
    table: usize,
}

fn position(keys: &KeyCodec, point: &Point) -> Result<usize> {
    let (mut low, mut high) = (0, keys.len());
    while low < high {
        let middle = low.midpoint(high);
        let order = compare(&keys.get(middle)?, &point.key);
        if order.then(Side::At.cmp(&point.side)).is_lt() {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Ok(low)
}

fn span(keys: &KeyCodec, range: &Range) -> Result<(usize, usize)> {
    let place = |point: &Option<Point>, missing| match point {
        Some(point) => position(keys, point),
        None => Ok(missing),
    };
    let start = place(&range.lower, 0)?;
    let stop = place(&range.upper, keys.len())?;
    Ok((start, stop.max(start)))
}

impl Segment {
    pub fn open(path: &Path, fields: Vec<Field>) -> Result<Self> {
        let shown = path.display();
        let file = disk().open(path, Access::Read)?;
        let size = file.metadata()?.len();
        let Some(end) = size.checked_sub(FOOTER as u64) else {
            return corrupt(format!("Truncated segment: {shown}"));
        };
        let mut footer = [0; FOOTER];
        file.read_exact_at(&mut footer, end)?;
        if &footer[FOOTER - MAGIC.len()..] != MAGIC {
            return corrupt(format!("Not a segment: {shown}"));
        }
        let damaged = || Error::Corrupt(format!("Invalid segment: {shown}"));
        let mut footer = Reader(&footer);
        let location = Location::read(&mut footer).ok_or_else(damaged)?;
        let count = footer.size().ok_or_else(damaged)?;
        let rows = footer.u64().ok_or_else(damaged)?;
        let index = read(&file, path, size, &location)?;
        let mut index = Reader(&index);
        let version = index.u32().ok_or_else(damaged)?;
        let blocks = (0..count).map(|_| Location::read(&mut index));
        let blocks = blocks.collect::<Option<Vec<_>>>().ok_or_else(damaged)?;
        let first_keys = KeyCodec::from_bytes(fields.clone(), count, index.0)?;
        Ok(Segment {
            path: path.into(),
            file,
            fields,
            version,
            rows,
            blocks,
            first_keys,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    fn block(&self, index: usize) -> Result<Block> {
        let size = self.file.metadata()?.len();
        let data = read(&self.file, &self.path, size, &self.blocks[index])?;
        let damaged = || Error::Corrupt(format!("Invalid block of {}", self.path.display()));
        let mut reader = Reader(&data);
        let count = reader.size().ok_or_else(damaged)?;
        let keys = reader.size().ok_or_else(damaged)?;
        let keys = reader.take(keys).ok_or_else(damaged)?;
        let keys = KeyCodec::from_bytes(self.fields.clone(), count, keys)?;
        let table = data.len() - reader.0.len();
        let size = count.checked_mul(ROW).ok_or_else(damaged)?;
        reader.take(size).ok_or_else(damaged)?;
        Ok(Block { keys, data, table })
    }

    fn value(&self, block: &Block, i: usize) -> Result<(u32, Arc<[u8]>)> {
        let row = |i: usize| {
            let mut row = Reader(&block.data[block.table + i * ROW..]);
            Some((row.take(1)?[0] != 0, row.size()?))
        };
        let values = &block.data[block.table + block.keys.len() * ROW..];
        let start = if i > 0 { row(i - 1) } else { Some((false, 0)) };
        let found = start.zip(row(i)).and_then(|((_, start), (deleted, end))| {
            let version = if deleted { DELETED } else { self.version };
            Some((version, values.get(start..end)?.into()))
        });
        found.ok_or_else(|| Error::Corrupt(format!("Invalid block of {}", self.path.display())))
    }

    pub fn get(&self, key: &Key) -> Result<Option<(u32, Arc<[u8]>)>> {
        let after = Point {
            key: key.clone(),
            side: Side::After,
        };
        let Some(block) = position(&self.first_keys, &after)?.checked_sub(1) else {
            return Ok(None);
        };
        let block = self.block(block)?;
        let found = block.keys.find(key)?;
        found.map(|i| self.value(&block, i)).transpose()
    }

    pub fn scan(self: Arc<Self>, range: Range) -> Rows {
        Rows {
            segment: self,
            range,
            blocks: None,
            block: None,
        }
    }
}

impl Location {
    fn read(from: &mut Reader) -> Option<Self> {
        Some(Location {
            offset: from.u64()?,
            length: from.size()?,
            checksum: from.u32()?,
        })
    }

    fn of(offset: u64, data: &[u8]) -> Result<Vec<u8>> {
        let mut location = offset.to_le_bytes().to_vec();
        location.extend(length(data)?);
        location.extend(crc32fast::hash(data).to_le_bytes());
        Ok(location)
    }
}

fn read(file: &File, path: &Path, size: u64, location: &Location) -> Result<Vec<u8>> {
    let end = location.offset.checked_add(location.length as u64);
    if end.is_some_and(|end| end <= size) {
        let mut data = vec![0; location.length];
        file.read_exact_at(&mut data, location.offset)?;
        if crc32fast::hash(&data) == location.checksum {
            return Ok(data);
        }
    }
    let (offset, path) = (location.offset, path.display());
    corrupt(format!("Bad checksum at byte {offset} of {path}"))
}

pub struct Rows {
    segment: Arc<Segment>,
    range: Range,
    blocks: Option<(usize, usize)>,
    block: Option<(Block, usize, usize)>,
}

fn take((start, stop): (&mut usize, &mut usize), reverse: bool) -> Option<usize> {
    if start >= stop {
        None
    } else if reverse {
        *stop -= 1;
        Some(*stop)
    } else {
        *start += 1;
        Some(*start - 1)
    }
}

impl Rows {
    fn step(&mut self) -> Result<Option<Entry>> {
        let reverse = self.range.reverse;
        loop {
            if let Some((block, start, stop)) = &mut self.block {
                if let Some(i) = take((start, stop), reverse) {
                    let key = block.keys.get(i)?.into_iter().map(Value::into_owned);
                    let (version, value) = self.segment.value(block, i)?;
                    return Ok(Some(Entry {
                        key: key.collect(),
                        version,
                        value,
                    }));
                }
                self.block = None;
            }
            let (start, stop) = match &mut self.blocks {
                Some(blocks) => blocks,
                None => {
                    let (start, stop) = span(&self.segment.first_keys, &self.range)?;
                    self.blocks.insert((start.saturating_sub(1), stop))
                }
            };
            let Some(i) = take((start, stop), reverse) else {
                return Ok(None);
            };
            let block = self.segment.block(i)?;
            let (start, stop) = span(&block.keys, &self.range)?;
            self.block = Some((block, start, stop));
        }
    }
}

impl Iterator for Rows {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        self.step().transpose()
    }
}

pub struct Writer {
    path: PathBuf,
    file: File,
    fields: Vec<Field>,
    version: u32,
    block_bytes: usize,
    block: Vec<Entry>,
    size: usize,
    buffer: Vec<u8>,
    written: u64,
    locations: Vec<u8>,
    first_keys: Vec<Key>,
    rows: u64,
}

fn key_bytes(fields: &[Field], keys: &[&Key]) -> Result<Vec<u8>> {
    let keys = keys.iter().map(|key| key.to_vec());
    Ok(KeyCodec::new(fields.to_vec(), keys)?.to_bytes())
}

impl Writer {
    pub fn create(
        path: &Path,
        fields: Vec<Field>,
        version: u32,
        block_bytes: usize,
    ) -> Result<Self> {
        Ok(Writer {
            path: path.into(),
            file: disk().open(path, Access::Replace)?,
            fields,
            version,
            block_bytes,
            block: Vec::new(),
            size: 0,
            buffer: Vec::new(),
            written: 0,
            locations: Vec::new(),
            first_keys: Vec::new(),
            rows: 0,
        })
    }

    pub fn push(&mut self, entry: Entry) -> Result<()> {
        if entry.version != self.version && entry.version != DELETED {
            let (version, path) = (entry.version, self.path.display());
            let message = format!("A row has version {version}: {path}");
            return Err(crate::Error::Value(message).into());
        }
        let sizes = entry.key.iter().map(|value| match value {
            Value::String(text) => text.len(),
            Value::Bytes(bytes) => bytes.len(),
            _ => 8,
        });
        self.size += sizes.sum::<usize>() + entry.value.len() + ROW;
        self.block.push(entry);
        if self.size >= self.block_bytes {
            self.end_block()?;
        }
        Ok(())
    }

    fn end_block(&mut self) -> Result<()> {
        let block = std::mem::take(&mut self.block);
        self.size = 0;
        let Some(first) = block.first() else {
            return Ok(());
        };
        let keys: Vec<_> = block.iter().map(|entry| &entry.key).collect();
        let keys = key_bytes(&self.fields, &keys)?;
        let (mut table, mut values) = (Vec::new(), Vec::new());
        for entry in &block {
            values.extend_from_slice(&entry.value);
            table.push((entry.version == DELETED).into());
            table.extend(length(&values)?);
        }
        let mut data = (block.len() as u32).to_le_bytes().to_vec();
        data.extend(length(&keys)?);
        data.extend([keys, table, values].concat());
        let offset = self.written + self.buffer.len() as u64;
        self.locations.extend(Location::of(offset, &data)?);
        self.first_keys.push(first.key.clone());
        self.rows += block.len() as u64;
        self.buffer.extend(data);
        if self.buffer.len() >= BUFFER {
            self.write()?;
        }
        Ok(())
    }

    fn write(&mut self) -> Result<()> {
        write_all(&self.file, &self.buffer, self.written)?;
        self.written += self.buffer.len() as u64;
        self.buffer.clear();
        Ok(())
    }

    pub fn finish(mut self) -> Result<u64> {
        self.end_block()?;
        let first_keys: Vec<_> = self.first_keys.iter().collect();
        let mut index = self.version.to_le_bytes().to_vec();
        index.extend(&self.locations);
        index.extend(key_bytes(&self.fields, &first_keys)?);
        let offset = self.written + self.buffer.len() as u64;
        let mut footer = Location::of(offset, &index)?;
        footer.extend((first_keys.len() as u32).to_le_bytes());
        footer.extend(self.rows.to_le_bytes());
        footer.extend(MAGIC);
        self.buffer.extend(index);
        self.buffer.extend(footer);
        self.write()?;
        disk().sync(&self.file)?;
        Ok(self.rows)
    }
}
