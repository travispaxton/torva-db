use std::collections::{BTreeMap, BTreeSet};

use super::access::number;
use super::database::Database;
use super::state::{Given, deleted};
use super::table::Table;
use crate::catalog::Catalog;
use crate::errors::Outcome;
use crate::storage::{Entry, Range};
use crate::system::{CHANGES, GROUP_MEMBERS, GROUPS, USERS};
use crate::value::Value;

const DEFINITIONS: u32 = 0;
const DEFINITIONS_NAME: &str = "catalog";

pub type Changes = BTreeMap<String, Option<u64>>;

fn changed_tables(catalog: &Catalog, trees: &BTreeSet<u32>, defined: bool) -> BTreeSet<u32> {
    let tables = catalog.tables.values().filter(|table| table.id != *CHANGES);
    let changed = tables.filter(|table| table.trees().any(|id| trees.contains(&id)));
    let mut found: BTreeSet<_> = changed.map(|table| table.id).collect();
    if defined {
        found.insert(DEFINITIONS);
    }
    found
}

impl Database {
    fn change_numbers(&self) -> Outcome<BTreeMap<u32, u64>> {
        let world = self.world();
        let state = world.state(*CHANGES)?;
        let mut found = BTreeMap::new();
        for entry in state.tree.snapshot().scan(Range::default()) {
            let row = state.decode(&entry?)?;
            found.insert(number(&row[0]) as u32, number(&row[1]) as u64);
        }
        Ok(found)
    }

    fn changing(&self) -> BTreeSet<u32> {
        let (trees, defined) = self.pending_trees();
        changed_tables(&self.world().catalog, &trees, defined)
    }

    pub(super) fn number_changes(&self) -> Outcome<Vec<Entry>> {
        let changed = self.changing();
        if changed.is_empty() {
            return Ok(Vec::new());
        }
        let (world, known) = (self.world(), self.change_numbers()?);
        let state = world.state(*CHANGES)?;
        let next = known.values().max().copied().unwrap_or_default() + 1;
        let gone = known
            .keys()
            .filter(|id| **id != DEFINITIONS && !world.catalog.tables.contains_key(id));
        let gone = gone.map(|id| Ok(deleted([Value::Int((*id).into())].into())));
        let made = changed.iter().map(|id| {
            let row = vec![Value::Int((*id).into()), Value::Int(next.into())];
            Ok(state.encode(&Given::from(row))?)
        });
        gone.chain(made).collect()
    }

    fn numbered(&self, tables: &BTreeSet<u32>) -> Outcome<Changes> {
        let (world, known, changing) = (self.world(), self.change_numbers()?, self.changing());
        let number = |id: u32| {
            let number = known.get(&id).copied().unwrap_or_default();
            (!changing.contains(&id)).then_some(number)
        };
        let mut found = Changes::from([(DEFINITIONS_NAME.into(), number(DEFINITIONS))]);
        for id in tables {
            found.insert(world.state(*id)?.full_name.clone(), number(*id));
        }
        Ok(found)
    }

    pub fn table_changes(&self, names: Option<&[String]>) -> Outcome<Changes> {
        self.exclusive(|| {
            let mut tables = BTreeSet::new();
            match names {
                None => {
                    let kept = |id: &&u32| **id != *CHANGES;
                    tables.extend(self.world().catalog.tables.keys().filter(kept));
                }
                Some(names) => {
                    for name in names.iter().filter(|name| *name != DEFINITIONS_NAME) {
                        tables.insert(self.table(name)?.id);
                    }
                }
            }
            self.numbered(&tables)
        })
    }

    pub fn changes_behind<'a>(
        &self,
        tables: impl IntoIterator<Item = &'a Table>,
    ) -> Outcome<Changes> {
        let mut found = BTreeSet::new();
        for table in tables {
            let state = table.state()?;
            found.insert(table.id);
            for (alias, _) in state.computed.iter().flat_map(|computed| &computed.sources) {
                if !alias.is_empty() {
                    found.insert(state.table.foreign_key(alias)?.table);
                }
            }
            if let Some(guard) = table.guard()? {
                found.extend(guard.tables()?);
                found.extend([*USERS, *GROUPS, *GROUP_MEMBERS]);
            }
        }
        self.numbered(&found)
    }
}
