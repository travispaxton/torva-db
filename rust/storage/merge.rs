use std::cmp::Ordering;

use super::{DELETED, Entry, Result, compare};

pub(super) type Source = Box<dyn Iterator<Item = Result<Entry>> + Send + Sync>;

pub struct Scan {
    sources: Vec<Source>,
    heads: Vec<Option<Entry>>,
    reverse: bool,
    deleted: bool,
}

impl Scan {
    pub(super) fn new(sources: Vec<Source>, reverse: bool, deleted: bool) -> Self {
        Scan {
            sources,
            heads: Vec::new(),
            reverse,
            deleted,
        }
    }

    fn step(&mut self) -> Result<Option<Entry>> {
        if self.heads.is_empty() {
            let heads = self.sources.iter_mut().map(|s| s.next().transpose());
            self.heads = heads.collect::<Result<_>>()?;
        }
        let sooner = if self.reverse {
            Ordering::Greater
        } else {
            Ordering::Less
        };
        let mut first: Option<&Entry> = None;
        for head in self.heads.iter().flatten() {
            if first.is_none_or(|first| compare(&head.key, &first.key) == sooner) {
                first = Some(head);
            }
        }
        let Some(first) = first.cloned() else {
            return Ok(None);
        };
        for (head, source) in self.heads.iter_mut().zip(&mut self.sources) {
            let same = |head: &Entry| compare(&head.key, &first.key).is_eq();
            if head.as_ref().is_some_and(same) {
                *head = source.next().transpose()?;
            }
        }
        Ok(Some(first))
    }
}

impl Iterator for Scan {
    type Item = Result<Entry>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.step() {
                Ok(Some(entry)) if entry.version == DELETED && !self.deleted => {}
                Ok(found) => return found.map(Ok),
                Err(e) => {
                    self.sources.clear();
                    self.heads.clear();
                    return Some(Err(e));
                }
            }
        }
    }
}
