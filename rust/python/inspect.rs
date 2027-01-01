use std::collections::BTreeMap;
use std::sync::Arc;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};

use super::engine::about;
use super::raised::attached;
use super::storage::{Root, Tree};
use super::{from_python, to_python};
use crate::catalog::{self, TableDef};
use crate::engine::Database;
use crate::errors::{Failure, Outcome};
use crate::settings::{self, Probe, Settings, Step};
use crate::storage::compare;
use crate::system::{self, SYSTEM};
use crate::text;
use crate::trigger;

#[pyclass(frozen, eq, module = "torva_db._rust")]
#[derive(PartialEq)]
pub struct Definition(Arc<TableDef>);

#[pymethods]
impl Definition {
    #[getter]
    fn name(&self) -> &str {
        &self.0.name
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self.0)
    }
}

#[pyclass(frozen, eq, module = "torva_db._rust")]
#[derive(PartialEq)]
pub struct Catalog(Arc<catalog::Catalog>);

#[pymethods]
impl Catalog {
    #[staticmethod]
    fn system() -> Self {
        Catalog(Arc::new(SYSTEM.clone()))
    }

    #[staticmethod]
    fn load(given: &Bound<'_, PyDict>) -> PyResult<Self> {
        let mut rows = system::Rows::new();
        for (id, table) in &SYSTEM.tables {
            let columns = &table.schema().columns;
            let mut found = Vec::new();
            if let Some(given) = given.get_item(&table.name)? {
                for row in given.try_iter()? {
                    let row = row?;
                    let values = columns.iter().map(|column| {
                        let value = row.get_item(column.name())?;
                        Ok(from_python(&column.stored(), &value)?.into_owned())
                    });
                    found.push(values.collect::<PyResult<Vec<_>>>()?);
                }
            }
            rows.insert(*id, found);
        }
        Ok(Catalog(Arc::new(system::load(&rows)?)))
    }

    fn dump<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let made = PyDict::new(py);
        for (id, rows) in system::dump(&self.0)? {
            let table = SYSTEM.table(id)?;
            let found = PyList::empty(py);
            for row in rows {
                let shown = PyDict::new(py);
                for (column, value) in table.schema().columns.iter().zip(&row) {
                    shown.set_item(column.name(), to_python(py, value)?)?;
                }
                found.append(shown)?;
            }
            made.set_item(&table.name, found)?;
        }
        Ok(made)
    }

    #[getter]
    fn next_id(&self) -> u32 {
        self.0.next_id
    }

    #[getter]
    fn next_column_id(&self) -> u64 {
        self.0.next_column_id
    }

    #[getter]
    fn tables(&self) -> BTreeMap<u32, Definition> {
        let tables = self.0.tables.iter();
        let tables = tables.map(|(id, table)| (*id, Definition(table.clone())));
        tables.collect()
    }

    #[getter]
    fn tree_ids(&self) -> Vec<u32> {
        self.0.tree_ids().into_iter().collect()
    }

    fn __repr__(&self) -> String {
        format!("{:?}", self.0)
    }
}

#[pyclass(frozen, module = "torva_db._rust")]
pub struct Inspector(pub Database);

#[pymethods]
impl Inspector {
    #[getter]
    fn catalog(&self) -> Catalog {
        Catalog(self.0.world().catalog)
    }

    fn saved_catalog(&self) -> PyResult<Catalog> {
        Ok(Catalog(Arc::new(self.0.load_catalog()?)))
    }

    #[getter]
    fn is_broken(&self) -> bool {
        self.0.is_broken()
    }

    #[getter]
    fn log_path(&self) -> PyResult<std::path::PathBuf> {
        Ok(self.0.log_path()?)
    }

    #[getter]
    fn root(&self) -> PyResult<Root> {
        Ok(Root(self.0.root()?))
    }

    #[getter]
    fn trees(&self) -> BTreeMap<u32, Tree> {
        let trees = self.0.trees().into_iter();
        trees.map(|(id, tree)| (id, Tree(tree))).collect()
    }

    fn index_trees(&self, py: Python<'_>, table: u32) -> PyResult<BTreeMap<String, Tree>> {
        about(&self.0, py, table, |_, state| {
            let indexes = state.indexes.iter();
            let trees = indexes.map(|index| (index.name.clone(), Tree(index.tree.clone())));
            Ok(trees.collect())
        })
    }

    fn check_indexes(&self, py: Python<'_>, table: u32) -> PyResult<()> {
        about(&self.0, py, table, |world, state| {
            for index in &state.indexes {
                let mut expected = Vec::new();
                world.index_keys(state, index, |keys| expected.extend(keys))?;
                expected.sort_by(|a, b| compare(a, b));
                expected.dedup();
                let stored = index.tree.snapshot().scan(Default::default());
                let stored = stored.map(|entry| Ok(entry?.key));
                let stored = stored.collect::<Outcome<Vec<_>>>()?;
                if !stored.iter().eq(expected.iter()) {
                    let message = format!("Index {} is wrong", index.name);
                    return Err(Failure::Value(message));
                }
            }
            Ok(())
        })
    }
}

struct Called(Py<PyAny>);

impl Probe for Called {
    fn reached(&self, step: Step) -> Outcome<()> {
        attached(|py| {
            let given = match step {
                Step::Put => ("put", None, None, None),
                Step::Write { table } => ("write", Some(table), None, None),
                Step::Run {
                    table,
                    event,
                    changes,
                } => ("run", Some(table), Some(event), Some(changes)),
                Step::Statement => ("statement", None, None, None),
                Step::Index => ("index", None, None, None),
                Step::Entry => ("entry", None, None, None),
                Step::Fetch => ("fetch", None, None, None),
                Step::Reference => ("reference", None, None, None),
                Step::Compute => ("compute", None, None, None),
            };
            self.0.call1(py, given)?;
            Ok(())
        })
    }
}

#[pyfunction]
#[pyo3(signature = (**given))]
pub fn set_settings(given: Option<&Bound<'_, PyDict>>) -> PyResult<()> {
    let mut made = Settings::default();
    for (name, value) in given.into_iter().flatten() {
        let name: String = name.extract()?;
        match &name[..] {
            "block_bytes" => made.block_bytes = value.extract()?,
            "max_segments" => made.max_segments = value.extract()?,
            "unicode" => made.unicode = value.extract()?,
            "probe" => made.probe = Some(Arc::new(Called(value.unbind()))),
            _ => return Err(PyValueError::new_err(format!("Unknown setting: {name}"))),
        }
    }
    settings::set_settings(given.map(|_| made));
    Ok(())
}

#[pyfunction]
pub fn words(text: &str) -> Vec<String> {
    text::words(text)
}

#[pyfunction]
pub fn one_case(text: &str) -> String {
    text::one_case(text)
}

#[pyfunction]
pub fn prefix_end(prefix: &str) -> Option<String> {
    text::prefix_end(prefix)
}

#[pyclass(frozen, module = "torva_db._rust")]
pub struct Pattern(text::Pattern);

#[pymethods]
impl Pattern {
    #[staticmethod]
    #[pyo3(signature = (pattern, caseless = false))]
    fn like(pattern: &str, caseless: bool) -> PyResult<Self> {
        Ok(Pattern(text::Pattern::like(pattern, caseless)?))
    }

    #[getter]
    fn prefix(&self) -> &str {
        &self.0.prefix
    }

    fn matches(&self, value: &str) -> bool {
        self.0.matches(value)
    }
}

type Columns = Vec<(String, String, String)>;

#[pyfunction]
pub fn read_wit(text: &str) -> PyResult<Vec<(String, Option<Columns>)>> {
    let found = trigger::interfaces(text)?.into_iter().map(|interface| {
        let row = interface.row.map(|row| {
            let columns = row.into_iter();
            columns
                .map(|field| (field.name, field.ty, field.docs))
                .collect()
        });
        (interface.name, row)
    });
    Ok(found.collect())
}
