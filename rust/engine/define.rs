use std::collections::BTreeMap;
use std::sync::Arc;

use super::database::Database;
use super::lock::wrong;
use super::plan::Plan;
use super::report::Report;
use super::scan::checked_columns;
use super::state::{States, TableState, World};
use super::table::Table;
use crate::catalog::{
    CATALOG, Catalog, Change, Column, ForeignKey, Index, NewColumn, NewTrigger, PUBLIC, TableDef,
    TableName, Ttl, check_case, check_name,
};
use crate::errors::{Failure, Kind, Outcome};
use crate::storage::{Range, Tree};
use crate::trigger::{ClassDef, ServiceDef, classes_wit, table_wit};
use crate::value::shown_key;

#[derive(Clone, Debug, Default)]
pub struct NewTable {
    pub name: String,
    pub columns: Vec<NewColumn>,
    pub primary_key: Vec<String>,
    pub foreign_keys: Vec<ForeignKey>,
    pub indexes: Vec<Index>,
    pub ttl: Option<Ttl>,
}

fn used_by(name: &str, owner: &TableDef, trigger: &str) -> Failure {
    Failure::Value(format!(
        "{name} is used by trigger: {}.{trigger}",
        owner.name
    ))
}

impl Database {
    fn catalog(&self) -> Arc<Catalog> {
        self.world().catalog
    }

    fn services_named(&self, names: &[String]) -> Outcome<Vec<Arc<ServiceDef>>> {
        let known = self.services();
        let found = names.iter().map(|name| {
            let service = known.iter().find(|service| service.name == *name);
            service.cloned().ok_or_else(|| {
                Failure::Value(format!(
                    "The database was opened without the service {name}"
                ))
            })
        });
        found.collect()
    }

    fn changed_by(&self, change: impl FnOnce(&Catalog) -> Outcome<Catalog>) -> Outcome<()> {
        self.managed(|| {
            self.check(true)?;
            self.define(change(&self.catalog())?, None)
        })
    }

    pub fn schemas(&self) -> Outcome<Vec<String>> {
        self.exclusive(|| {
            let mut names: Vec<_> = self.catalog().namespaces.values().cloned().collect();
            names.sort();
            Ok(names)
        })
    }

    pub fn create_schema(&self, name: &str) -> Outcome<()> {
        self.changed_by(|catalog| {
            if catalog.namespaces.values().any(|known| known == name) {
                return Err(Failure::new(Kind::SchemaExists, name));
            }
            catalog.with_namespace(name)
        })
    }

    pub fn drop_schema(&self, name: &str) -> Outcome<()> {
        self.changed_by(|catalog| {
            let id = catalog.namespace(name)?;
            if [CATALOG, PUBLIC].contains(&id) {
                let message = format!("The {name} schema cannot be dropped");
                return Err(Failure::Value(message));
            }
            let tables = self.tables(name)?;
            if !tables.is_empty() {
                let message = format!("{name} contains {}", tables.join(", "));
                return Err(Failure::new(Kind::SchemaNotEmpty, message));
            }
            Ok(catalog.without_namespace(id))
        })
    }

    pub fn classes(&self) -> Outcome<Vec<String>> {
        self.exclusive(|| Ok(self.catalog().classes.keys().cloned().collect()))
    }

    pub fn create_class(&self, name: &str, wasm: Arc<[u8]>, replaces: bool) -> Outcome<()> {
        self.changed_by(|catalog| catalog.with_class(name, wasm, replaces))
    }

    pub fn drop_class(&self, name: &str) -> Outcome<()> {
        self.changed_by(|catalog| catalog.without_class(name))
    }

    pub fn class_wit(&self, names: &[String]) -> Outcome<String> {
        self.exclusive(|| Ok(classes_wit(&self.classes_named(names)?)?))
    }

    fn classes_named(&self, names: &[String]) -> Outcome<Vec<ClassDef>> {
        let catalog = self.catalog();
        let find = |name: &String| match catalog.classes.get(name) {
            Some(class) => Ok(class.clone()),
            None => Err(Failure::new(Kind::ClassNotFound, name)),
        };
        names.iter().map(find).collect()
    }

    pub fn tables(&self, schema: &str) -> Outcome<Vec<String>> {
        self.exclusive(|| {
            let world = self.world();
            let id = world.catalog.namespace(schema)?;
            let states = world.states.values().filter(|s| s.table.namespace == id);
            let mut names: Vec<_> = states.map(|s| s.full_name.clone()).collect();
            names.sort();
            Ok(names)
        })
    }

    pub fn table(&self, name: &str) -> Outcome<Table> {
        self.exclusive(|| {
            let world = self.world();
            let (namespace, wanted) = world.catalog.resolve(name)?;
            let mut states = world.states.values();
            let same =
                |s: &&Arc<TableState>| s.table.namespace == namespace && s.table.name == wanted;
            match states.find(same) {
                Some(state) => Ok(Table::new(self, state.id())),
                None => Err(Failure::new(Kind::TableNotFound, name)),
            }
        })
    }

    pub(super) fn definition(&self, name: &str) -> Outcome<Arc<TableDef>> {
        self.check_full()?;
        self.check(true)?;
        let table = self.table(name)?;
        table.check_writable()?;
        Ok(table.state()?.table.clone())
    }

    fn new_name(&self, name: &str, renamed: Option<u32>) -> Outcome<TableName> {
        let catalog = self.catalog();
        let target = catalog.resolve(name)?;
        if target.0 == CATALOG {
            let message = format!("The catalog schema is read-only: {name}");
            return Err(Failure::new(Kind::ReadOnlyTable, message));
        }
        check_name("table", &target.1)?;
        for table in catalog.tables.values().filter(|t| t.namespace == target.0) {
            if table.name == target.1 {
                return Err(Failure::new(Kind::TableExists, name));
            }
            if Some(table.id) != renamed {
                check_case("tables", &target.1, &table.name)?;
            }
        }
        Ok(target)
    }

    pub fn create_table(&self, new: &NewTable) -> Outcome<Table> {
        self.managed(|| {
            self.check(true)?;
            let target = self.new_name(&new.name, None)?;
            let catalog = self.catalog();
            let mut columns = new.columns.clone();
            catalog.inherit_masks(&target, &mut columns, &new.foreign_keys)?;
            let (namespace, name) = target;
            let id = catalog.next_id;
            let (keys, first) = (&new.primary_key, catalog.next_column_id);
            let mut table = TableDef::create(id, &name, &columns, keys, namespace, first)?;
            let next = |table: &TableDef| id + table.indexes.len() as u32 + 1;
            for index in &new.indexes {
                table = table.add_index(next(&table), index)?;
            }
            for key in &new.foreign_keys {
                table = catalog.add_foreign_key(&table, key, next(&table))?;
            }
            if let Some(ttl) = &new.ttl {
                table = table.with_ttl(ttl)?;
            }
            self.define(catalog.with_table(table)?, None)?;
            Ok(Table::new(self, id))
        })
    }

    pub fn drop_table(&self, name: &str) -> Outcome<()> {
        self.exclusive(|| {
            let (table, catalog) = (self.definition(name)?, self.catalog());
            for (child, key) in catalog.references(table.id) {
                if child.id != table.id {
                    let message = format!("{name} is referenced by {}.{}", child.name, key.name);
                    return Err(Failure::new(Kind::ForeignKeyViolation, message));
                }
            }
            for (owner, trigger, _) in catalog.inserting(table.id) {
                if owner.id != table.id {
                    return Err(used_by(name, owner, &trigger.name));
                }
            }
            self.undo_on_error(|| {
                self.define(catalog.without_table(table.id), None)?;
                self.drop_grants(table.id, |_| true)
            })
        })
    }

    pub fn add_foreign_key(&self, table: &str, key: &ForeignKey) -> Outcome<()> {
        self.exclusive(|| {
            let (current, world) = (self.definition(table)?, self.world());
            let catalog = &world.catalog;
            let altered = catalog.add_foreign_key(&current, key, catalog.next_id)?;
            let defined = catalog.with_table(altered.clone())?;
            let mut unindexed = altered.clone();
            unindexed.indexes.clone_from(&current.indexes);
            let state = TableState::new(&Arc::new(unindexed), &self.trees(), catalog)?;
            let state = Arc::new(state);
            let mut states = States::clone(&world.states);
            states.insert(altered.id, state.clone());
            let checked = World {
                database: world.database.clone(),
                catalog: catalog.clone(),
                states: Arc::new(states),
            };
            let mut report = Report::Strict;
            let plan = Plan::new(checked, &mut report);
            for entry in state.tree.snapshot().scan(Range::default()) {
                plan.check_present(&state, &entry?)?;
            }
            if altered.indexes == current.indexes {
                self.define(defined, None)
            } else {
                self.build_index(altered)
            }
        })
    }

    fn redefined(
        &self,
        table: &str,
        change: impl FnOnce(&TableDef) -> Outcome<TableDef>,
    ) -> Outcome<()> {
        self.exclusive(|| {
            let altered = change(&*self.definition(table)?)?;
            self.define(self.catalog().with_table(altered)?, None)
        })
    }

    pub fn drop_foreign_key(&self, table: &str, name: &str) -> Outcome<()> {
        self.redefined(table, |current| current.drop_foreign_key(name))
    }

    pub fn create_index(&self, table: &str, index: &Index) -> Outcome<()> {
        self.exclusive(|| {
            let current = self.definition(table)?;
            self.build_index(current.add_index(self.catalog().next_id, index)?)
        })
    }

    fn build_index(&self, altered: TableDef) -> Outcome<()> {
        let world = self.world();
        let catalog = world.catalog.with_table(altered.clone())?;
        let state = world.state(altered.id)?;
        let Some(definition) = altered.indexes.last() else {
            return wrong("There is no index to build");
        };
        let schema = altered.schema();
        let fields = super::index::tree_fields(definition, schema);
        let tree = Tree::open(definition.id, fields, state.tree.directory(), &[])?;
        let index = super::index::IndexState::new(definition, schema, Arc::new(tree))?;
        let entries = world.index_entries(state, &index)?;
        if index.unique {
            index.check_all()?;
        }
        self.define(catalog, Some(vec![(definition.id, entries)]))
    }

    pub fn drop_index(&self, table: &str, name: &str) -> Outcome<()> {
        self.redefined(table, |current| current.drop_index(name))
    }

    pub fn create_trigger(&self, table: &str, new: &NewTrigger) -> Outcome<()> {
        let catalog = || self.catalog();
        self.redefined(table, |current| {
            let classes: Vec<_> = catalog().classes.values().cloned().collect();
            current.add_trigger(new, &catalog().targets(), &classes, &self.services())
        })
    }

    pub fn drop_trigger(&self, table: &str, name: &str) -> Outcome<()> {
        self.redefined(table, |current| current.drop_trigger(name))
    }

    pub fn set_ttl(&self, table: &str, ttl: &Ttl) -> Outcome<()> {
        self.redefined(table, |current| Ok(current.with_ttl(ttl)?))
    }

    pub fn drop_ttl(&self, table: &str) -> Outcome<()> {
        self.redefined(table, |current| {
            let mut altered = current.clone();
            altered.ttl = None;
            Ok(altered)
        })
    }

    pub fn rename_table(&self, old: &str, new: &str) -> Outcome<()> {
        self.exclusive(|| {
            let (table, catalog) = (self.definition(old)?, self.catalog());
            if catalog.resolve(new)? == (table.namespace, table.name.clone()) {
                return Ok(());
            }
            let (namespace, name) = self.new_name(new, Some(table.id))?;
            if namespace != table.namespace {
                let message = format!("Renaming cannot move {old} to another schema: {new}");
                return Err(Failure::Value(message));
            }
            if let Some((owner, trigger, _)) = catalog.inserting(table.id).first() {
                return Err(used_by(old, owner, &trigger.name));
            }
            let mut altered = TableDef::clone(&table);
            altered.name = name;
            self.define(catalog.with_table(altered)?, None)
        })
    }

    pub fn alter_table(&self, name: &str, changes: &[Change]) -> Outcome<()> {
        self.exclusive(|| {
            let table = self.definition(name)?;
            if changes.is_empty() {
                return Ok(());
            }
            let world = self.world();
            let catalog = Arc::new(world.catalog.altered(&table, changes)?);
            let altered = catalog.table(table.id)?.clone();
            let mut trees = self.trees();
            let directory = trees[&table.id].directory().to_path_buf();
            let rebuilt = altered
                .indexes
                .iter()
                .filter(|i| !trees.contains_key(&i.id));
            let rebuilt: Vec<_> = rebuilt.cloned().collect();
            for index in &rebuilt {
                let fields = super::index::tree_fields(index, altered.schema());
                let tree = Tree::open(index.id, fields, &directory, &[])?;
                trees.insert(index.id, Arc::new(tree));
            }
            let mut states = States::clone(&world.states);
            for other in catalog.tables.values() {
                let state = TableState::new(other, &trees, &catalog)?;
                states.insert(other.id, Arc::new(state));
            }
            let world = World {
                database: world.database.clone(),
                catalog: catalog.clone(),
                states: Arc::new(states),
            };
            let state = world.state(table.id)?;
            let was_nullable = |column: &Column| {
                let before = table.schema().column(column.field.id);
                before.is_none_or(|c| c.field.nullable)
            };
            let required = |column: &Column| was_nullable(column) && !column.field.nullable;
            let places = (0..state.stored.len()).filter(|at| required(&state.stored[*at]));
            self.check_required(state, &places.collect::<Vec<_>>())?;
            let mut report = Report::Strict;
            let entries = state.tree.snapshot().scan(Range::default());
            let entries = entries.map(|entry| Ok(entry?));
            Plan::new(world.clone(), &mut report).check_computed(state, entries)?;
            let mut built = Vec::new();
            for index in &rebuilt {
                let index = state.any_index(&index.name)?;
                built.push((index.tree.id(), world.index_entries(state, index)?));
            }
            self.define(Catalog::clone(&catalog), Some(built))
        })
    }

    fn check_required(&self, state: &TableState, places: &[usize]) -> Outcome<()> {
        if places.is_empty() {
            return Ok(());
        }
        for entry in state.tree.snapshot().scan(Range::default()) {
            let entry = entry?;
            match state.required(&entry, places) {
                Err(e @ Failure::Value(_)) => {
                    let shown = shown_key(&state.shown_key(&entry.key));
                    let message = Failure::Value(format!("{e}, but it is in row {shown}"));
                    return Err(Failure::Caused(Box::new(message), Box::new(e)));
                }
                checked => checked?,
            }
        }
        Ok(())
    }

    pub fn defaults(
        &self,
        table: &Table,
    ) -> Outcome<BTreeMap<String, crate::sql::expression::Datum>> {
        self.exclusive(|| {
            let state = table.state()?;
            let defaults = state.table.defaults.iter().filter_map(|(id, value)| {
                let column = state.schema().column(*id)?;
                Some((column.name().to_string(), column.shown(value.clone())))
            });
            Ok(defaults.collect())
        })
    }
}

impl Table {
    pub fn wit(
        &self,
        inserts: &[String],
        classes: &[String],
        services: &[String],
        hidden: &[String],
    ) -> Outcome<String> {
        let database = &self.database;
        database.exclusive(|| {
            let mut targets = Vec::new();
            for name in inserts {
                let table = database.table(name)?;
                table.check_writable()?;
                targets.push(database.catalog().target(&table.state()?.table));
            }
            let used = database.classes_named(classes)?;
            let services = database.services_named(services)?;
            let state = self.state()?;
            checked_columns(&state, Some(hidden.to_vec()))?;
            let mut columns = state.stored.clone();
            columns.retain(|column| !hidden.iter().any(|name| name == column.name()));
            Ok(table_wit(&columns, &targets, &used, &services)?)
        })
    }
}
