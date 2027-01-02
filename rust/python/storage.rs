use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use pyo3::exceptions::PyOSError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyTuple};

use super::{bytes_of, from_python, parts, read_fields, to_python};
use crate::catalog::Column;
use crate::codec::{Field, normal};
use crate::errors::Failure;
use crate::storage::{self, Access, Disk, Entry, Error, Key, Range};

pub fn from_io(py: Python<'_>, error: io::Error, path: Option<PathBuf>) -> PyResult<PyErr> {
    if error.get_ref().is_some_and(|e| e.is::<PyErr>()) {
        return Ok(error.into());
    }
    let Some(code) = error.raw_os_error() else {
        return Ok(PyOSError::new_err(error.to_string()));
    };
    let shown = py.import("os")?.call_method1("strerror", (code,))?;
    let shown: String = shown.extract()?;
    let path = path.map(|path| path.to_string_lossy().into_owned());
    Ok(PyErr::from_value(
        py.get_type::<PyOSError>().call1((code, shown, path))?,
    ))
}

impl From<Error> for PyErr {
    fn from(e: Error) -> Self {
        Failure::from(e).into()
    }
}

struct Simulated(Py<PyAny>);

fn failed(py: Python<'_>, e: PyErr) -> Error {
    if e.is_instance_of::<PyOSError>(py) {
        io::Error::other(e).into()
    } else {
        Error::Stopped(Box::new(e))
    }
}

impl Simulated {
    fn call<T>(
        &self,
        name: &str,
        arguments: impl for<'py> FnOnce(Python<'py>) -> PyResult<Bound<'py, PyTuple>>,
        read: impl FnOnce(&Bound<'_, PyAny>) -> PyResult<T>,
    ) -> storage::Result<T> {
        Python::attach(|py| {
            let found = arguments(py).and_then(|a| self.0.bind(py).call_method1(name, a));
            found
                .and_then(|found| read(&found))
                .map_err(|e| failed(py, e))
        })
    }
}

impl Disk for Simulated {
    fn open(&self, path: &Path, access: Access) -> storage::Result<File> {
        let flags = match access {
            Access::Read => vec!["O_RDONLY"],
            Access::Extend => vec!["O_RDWR", "O_CREAT"],
            Access::Replace => vec!["O_RDWR", "O_CREAT", "O_TRUNC"],
        };
        let fd = self.call(
            "open",
            |py| {
                let os = py.import("os")?;
                let flags = flags
                    .into_iter()
                    .map(|flag| os.getattr(flag)?.extract::<i32>());
                let flags = flags.sum::<PyResult<i32>>()?;
                (path, flags, 0o644).into_pyobject(py)
            },
            |fd| fd.extract::<i32>(),
        )?;
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn write(&self, file: &File, data: &[u8], position: u64) -> storage::Result<usize> {
        self.call(
            "pwrite",
            |py| (file.as_raw_fd(), PyBytes::new(py, data), position).into_pyobject(py),
            |written| written.extract(),
        )
    }

    fn truncate(&self, file: &File, size: u64) -> storage::Result<()> {
        let arguments = (file.as_raw_fd(), size);
        self.call("ftruncate", |py| arguments.into_pyobject(py), |_| Ok(()))
    }

    fn rename(&self, from: &Path, to: &Path) -> storage::Result<()> {
        self.call("replace", |py| (from, to).into_pyobject(py), |_| Ok(()))
    }

    fn sync(&self, file: &File) -> storage::Result<()> {
        let arguments = (file.as_raw_fd(),);
        self.call("sync", |py| arguments.into_pyobject(py), |_| Ok(()))
    }

    fn create_directory(&self, path: &Path) -> storage::Result<()> {
        self.call("mkdir", |py| (path,).into_pyobject(py), |_| Ok(()))
    }

    fn remove(&self, path: &Path) -> storage::Result<()> {
        self.call("unlink", |py| (path,).into_pyobject(py), |_| Ok(()))
    }

    fn remove_directory(&self, path: &Path) -> storage::Result<()> {
        self.call("rmdir", |py| (path,).into_pyobject(py), |_| Ok(()))
    }
}

#[pyfunction]
#[pyo3(signature = (disk))]
pub fn set_disk(disk: Option<Py<PyAny>>) {
    storage::set_disk(disk.map(|disk| Arc::new(Simulated(disk)) as Arc<dyn Disk>));
}

fn read_key(fields: &[Field], key: &Bound<'_, PyAny>, partial: bool) -> PyResult<Key> {
    let key = parts(key)?;
    if key.len() > fields.len() || (key.len() < fields.len() && !partial) {
        return Err(crate::Error::Value("Incorrect composite key arity".into()).into());
    }
    let values = fields.iter().zip(&key);
    let values = values.map(|(f, v)| Ok(normal(f, &from_python(f, v)?)?));
    values.collect()
}

fn read_entry(fields: &[Field], entry: &Bound<'_, PyAny>) -> PyResult<Entry> {
    let (key, version, value): (Bound<'_, PyAny>, u32, Bound<'_, PyAny>) = entry.extract()?;
    Ok(Entry {
        key: read_key(fields, &key, false)?,
        version,
        value: bytes_of(&value)?.as_bytes().into(),
    })
}

#[pyclass(module = "torva_db._rust")]
pub struct Scan(storage::Scan);

#[pymethods]
impl Scan {
    fn __iter__(this: PyRef<'_, Self>) -> PyRef<'_, Self> {
        this
    }

    #[allow(clippy::type_complexity)]
    fn __next__<'py>(
        &mut self,
        py: Python<'py>,
    ) -> PyResult<Option<(Bound<'py, PyTuple>, u32, Bound<'py, PyBytes>)>> {
        let Some(entry) = self.0.next().transpose()? else {
            return Ok(None);
        };
        let key = entry.key.iter().map(|value| to_python(py, value));
        let key = PyTuple::new(py, key.collect::<PyResult<Vec<_>>>()?)?;
        Ok(Some((key, entry.version, PyBytes::new(py, &entry.value))))
    }
}

#[pyclass(frozen, eq, module = "torva_db._rust")]
#[derive(PartialEq)]
pub struct Root(pub storage::Root);

#[pymethods]
impl Root {
    #[new]
    #[pyo3(signature = (wal = 1, next_file_id = 2, segments = None))]
    fn new(wal: u64, next_file_id: u64, segments: Option<BTreeMap<u32, Vec<u64>>>) -> Self {
        let segments = segments.unwrap_or_default();
        Root(storage::Root::new(wal, next_file_id, segments))
    }

    #[staticmethod]
    fn load(path: PathBuf) -> PyResult<Self> {
        Ok(Root(storage::Root::load(&path)?))
    }

    fn save(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
        Ok(py.detach(|| self.0.save(&path))?)
    }

    #[getter]
    fn wal(&self) -> u64 {
        self.0.wal
    }

    #[getter]
    fn next_file_id(&self) -> u64 {
        self.0.next_file_id
    }

    #[getter]
    fn segments<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let segments = PyDict::new(py);
        for (id, files) in &self.0.segments {
            segments.set_item(id, PyTuple::new(py, files)?)?;
        }
        Ok(segments)
    }
}

fn show_fields<'py>(py: Python<'py>, fields: &[Field]) -> PyResult<Bound<'py, PyTuple>> {
    let made = fields.iter().map(|field| {
        let column = Column::new(field.clone(), String::new(), String::new())?;
        Ok(super::schema::Field(column))
    });
    PyTuple::new(py, made.collect::<PyResult<Vec<_>>>()?)
}

#[pyclass(frozen, module = "torva_db._rust")]
pub struct Segment {
    segment: Arc<storage::Segment>,
    fields: Vec<Field>,
}

#[pymethods]
impl Segment {
    #[staticmethod]
    fn write(
        py: Python<'_>,
        path: PathBuf,
        key_fields: &Bound<'_, PyAny>,
        version: u32,
        entries: &Bound<'_, PyAny>,
        block_bytes: usize,
    ) -> PyResult<u64> {
        let fields = read_fields(key_fields)?;
        let mut writer = storage::Writer::create(&path, fields.clone(), version, block_bytes)?;
        for entry in entries.try_iter()? {
            writer.push(read_entry(&fields, &entry?)?)?;
        }
        Ok(py.detach(|| writer.finish())?)
    }

    #[getter]
    fn key_fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        show_fields(py, &self.fields)
    }

    #[getter]
    fn path(&self) -> PathBuf {
        self.segment.path().to_path_buf()
    }

    #[getter]
    fn version(&self) -> u32 {
        self.segment.version()
    }

    #[getter]
    fn rows(&self) -> u64 {
        self.segment.rows()
    }
}

#[pyclass(frozen, module = "torva_db._rust")]
pub struct Tree(pub Arc<storage::Tree>);

#[pymethods]
impl Tree {
    #[getter]
    fn segments(&self) -> Vec<Segment> {
        let snapshot = self.0.snapshot();
        let segments = snapshot.segments().iter().map(|segment| Segment {
            segment: segment.clone(),
            fields: self.0.fields().to_vec(),
        });
        segments.collect()
    }

    #[getter]
    fn changes(&self) -> usize {
        self.0.snapshot().changes()
    }

    fn file(&self, id: u64) -> PathBuf {
        self.0.file(id)
    }

    fn scan(&self) -> Scan {
        Scan(self.0.snapshot().scan(Range::default()))
    }
}
