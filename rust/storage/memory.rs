use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::Arc;

use super::{Entry, Key, Point, Range, Result, Side};

#[derive(Clone, Debug, Default)]
pub struct Memory(BTreeMap<Point, (u32, Arc<[u8]>)>);

fn at(key: Key) -> Point {
    Point {
        key,
        side: Side::At,
    }
}

impl Memory {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn put(&mut self, entry: Entry) {
        self.0.insert(at(entry.key), (entry.version, entry.value));
    }

    pub fn get(&self, key: &Key) -> Option<(u32, Arc<[u8]>)> {
        self.0.get(&at(key.clone())).cloned()
    }

    pub fn scan(self: Arc<Self>, range: Range) -> Rows {
        Rows {
            memory: self,
            range,
        }
    }
}

pub struct Rows {
    memory: Arc<Memory>,
    range: Range,
}

impl Iterator for Rows {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        let Range {
            lower,
            upper,
            reverse,
        } = &mut self.range;
        if let (Some(lower), Some(upper)) = (&lower, &upper)
            && lower >= upper
        {
            return None;
        }
        let bounds = (
            lower.as_ref().map_or(Unbounded, Excluded),
            upper.as_ref().map_or(Unbounded, Excluded),
        );
        let mut found = self.memory.0.range::<Point, _>(bounds);
        let (point, (version, value)) = if *reverse {
            found.next_back()?
        } else {
            found.next()?
        };
        let passed = if *reverse { upper } else { lower };
        *passed = Some(point.clone());
        Some(Ok(Entry {
            key: point.key.clone(),
            version: *version,
            value: value.clone(),
        }))
    }
}
