use std::hash::{DefaultHasher, Hash, Hasher};

use pyo3::prelude::*;
use pyo3::types::{PyBool, PyString, PyTuple};

use crate::catalog::{self, Column};
use crate::codec;

#[pyclass(frozen, eq, module = "torva_db")]
#[derive(Clone, PartialEq)]
pub struct Field(pub Column);

fn shown(py: Python<'_>, text: &str) -> PyResult<String> {
    Ok(PyString::new(py, text).repr()?.to_string())
}

#[pymethods]
impl Field {
    #[new]
    #[pyo3(signature = (id, name, r#type, nullable = false, mask = "", computed = ""))]
    fn new(
        id: u64,
        name: &str,
        r#type: &str,
        nullable: bool,
        mask: &str,
        computed: &str,
    ) -> PyResult<Self> {
        let field = codec::Field {
            id,
            name: name.into(),
            ty: r#type.parse()?,
            nullable,
        };
        Ok(Field(Column::new(field, mask.into(), computed.into())?))
    }

    #[getter]
    fn id(&self) -> u64 {
        self.0.field.id
    }

    #[getter]
    fn name(&self) -> &str {
        self.0.name()
    }

    #[getter]
    fn r#type(&self) -> String {
        self.0.field.ty.to_string()
    }

    #[getter]
    fn nullable(&self) -> bool {
        self.0.field.nullable
    }

    #[getter]
    fn mask(&self) -> &str {
        &self.0.mask
    }

    #[getter]
    fn computed(&self) -> &str {
        &self.0.computed
    }

    fn __hash__(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        (self.id(), self.name()).hash(&mut hasher);
        hasher.finish()
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        Ok(format!(
            "Field(id={}, name={}, type={}, nullable={}, mask={}, computed={})",
            self.id(),
            shown(py, self.name())?,
            shown(py, &self.r#type())?,
            PyBool::new(py, self.nullable()).repr()?,
            shown(py, self.mask())?,
            shown(py, self.computed())?,
        ))
    }
}

#[pyclass(frozen, eq, module = "torva_db")]
#[derive(Clone, PartialEq)]
pub struct Schema(pub catalog::Schema);

#[pymethods]
impl Schema {
    #[new]
    #[pyo3(signature = (id, fields, primary_key = Vec::new()))]
    fn new(id: u32, fields: Vec<PyRef<'_, Field>>, primary_key: Vec<u64>) -> PyResult<Self> {
        let columns = fields.iter().map(|field| field.0.clone()).collect();
        Ok(Schema(catalog::Schema::new(id, columns, primary_key)?))
    }

    #[getter]
    fn id(&self) -> u32 {
        self.0.id
    }

    #[getter]
    fn fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, self.0.columns.iter().cloned().map(Field))
    }

    #[getter]
    fn primary_key<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.0.primary_key)
    }

    fn __hash__(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.0.id.hash(&mut hasher);
        hasher.finish()
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let (fields, key) = (self.fields(py)?.repr()?, self.primary_key(py)?.repr()?);
        Ok(format!(
            "Schema(id={}, fields={fields}, primary_key={key})",
            self.0.id
        ))
    }
}
