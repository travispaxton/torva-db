use std::collections::BTreeMap;

use crate::errors::Failure;
use crate::sql::expression::Datum;
use crate::storage::{Key, Point, Side};

fn at(key: &Key) -> Point {
    Point {
        key: key.clone(),
        side: Side::At,
    }
}

#[derive(Clone, Debug)]
pub struct KeyMap<V> {
    places: BTreeMap<Point, usize>,
    items: Vec<(Key, V)>,
}

impl<V> Default for KeyMap<V> {
    fn default() -> Self {
        KeyMap {
            places: BTreeMap::new(),
            items: Vec::new(),
        }
    }
}

impl<V> KeyMap<V> {
    pub fn get(&self, key: &Key) -> Option<&V> {
        let place = self.places.get(&at(key))?;
        Some(&self.items[*place].1)
    }

    pub fn contains(&self, key: &Key) -> bool {
        self.places.contains_key(&at(key))
    }

    pub fn insert(&mut self, key: Key, value: V) {
        match self.places.get(&at(&key)) {
            Some(place) => self.items[*place].1 = value,
            None => {
                self.places.insert(at(&key), self.items.len());
                self.items.push((key, value));
            }
        }
    }

    pub fn entry(&mut self, key: &Key, value: impl FnOnce() -> V) -> &mut V {
        let place = *self.places.entry(at(key)).or_insert(self.items.len());
        if place == self.items.len() {
            self.items.push((key.clone(), value()));
        }
        &mut self.items[place].1
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Key, &V)> {
        self.items.iter().map(|(key, value)| (key, value))
    }

    pub fn keys(&self) -> impl Iterator<Item = &Key> {
        self.items.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.items.iter().map(|(_, value)| value)
    }
}

impl<V> FromIterator<(Key, V)> for KeyMap<V> {
    fn from_iter<I: IntoIterator<Item = (Key, V)>>(items: I) -> Self {
        let mut made = KeyMap::default();
        for (key, value) in items {
            made.insert(key, value);
        }
        made
    }
}

pub type KeySet = KeyMap<()>;

pub fn key_set(keys: impl IntoIterator<Item = Key>) -> KeySet {
    keys.into_iter().map(|key| (key, ())).collect()
}

pub fn has_null(key: &[Datum]) -> bool {
    key.iter().any(Datum::is_null)
}

pub type Fail<'a> = &'a mut dyn FnMut(&Key, Failure, Option<&Key>) -> Result<(), Failure>;
