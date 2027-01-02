mod engine;
mod hosting;
mod inspect;
mod raised;
mod schema;
mod storage;

use std::borrow::Cow;
use std::collections::HashMap;

use pyo3::exceptions::{PyIndexError, PyKeyError, PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyMemoryView, PySlice, PyString, PyTuple,
    PyType,
};

use crate::Error;
use crate::catalog::Column;
use crate::codec::{self, Field};
use crate::number::Number;
use crate::value::{Type, Value};

const EPOCH: i32 = 719_163;
const SECOND: i64 = 1_000_000;
const DAY: i64 = 86_400 * SECOND;

impl From<Error> for PyErr {
    fn from(e: Error) -> Self {
        match e {
            Error::Type(message) => PyTypeError::new_err(message),
            Error::Value(message) => PyValueError::new_err(message),
            Error::Index(index) => PyIndexError::new_err(index),
        }
    }
}

struct Types {
    decimal: Py<PyAny>,
    date: Py<PyAny>,
    datetime: Py<PyAny>,
    time: Py<PyAny>,
    timedelta: Py<PyAny>,
    utc: Py<PyAny>,
    epoch: Py<PyAny>,
}

fn types(py: Python<'_>) -> PyResult<&Types> {
    static TYPES: PyOnceLock<Types> = PyOnceLock::new();
    TYPES.get_or_try_init(py, || {
        let module = py.import("datetime")?;
        let (datetime, utc) = (module.getattr("datetime")?, module.getattr("UTC")?);
        let epoch = datetime.call1((1970, 1, 1, 0, 0, 0, 0, &utc))?;
        Ok(Types {
            decimal: py.import("decimal")?.getattr("Decimal")?.unbind(),
            date: module.getattr("date")?.unbind(),
            datetime: datetime.unbind(),
            time: module.getattr("time")?.unbind(),
            timedelta: module.getattr("timedelta")?.unbind(),
            utc: utc.unbind(),
            epoch: epoch.unbind(),
        })
    })
}

fn read_field(field: &Bound<'_, PyAny>) -> PyResult<Field> {
    Ok(field.cast::<schema::Field>()?.get().0.stored())
}

fn read_fields(fields: &Bound<'_, PyAny>) -> PyResult<Vec<Field>> {
    fields
        .try_iter()?
        .map(|field| read_field(&field?))
        .collect()
}

fn decimal_from(name: &str, value: &Bound<'_, PyAny>) -> PyResult<Number> {
    let value = types(value.py())?
        .decimal
        .bind(value.py())
        .call1((value,))?;
    let made = value.str()?.to_cow()?.parse();
    made.map_err(|()| PyValueError::new_err(format!("{name} requires a finite number")))
}

fn float_from(name: &str, ty: Type, value: &Bound<'_, PyAny>) -> PyResult<f64> {
    if let Ok(value) = value.cast::<PyFloat>() {
        return Ok(value.value());
    }
    if !value.is_instance_of::<PyInt>() {
        let message = format!("{name} requires a float or an int");
        return Err(PyTypeError::new_err(message));
    }
    if let Ok(float) = value.extract::<f64>() {
        let kept = if ty == Type::Float32 {
            f64::from(float as f32)
        } else {
            float
        };
        if value.eq(kept)? {
            return Ok(kept);
        }
    }
    let shown = value.call_method1("__format__", ("#x",))?;
    let message = format!("{name} cannot hold {shown} exactly");
    Err(PyValueError::new_err(message))
}

fn timestamp_of(value: &Bound<'_, PyAny>) -> PyResult<Option<i64>> {
    let py = value.py();
    let utc = match value.call_method1("astimezone", (&types(py)?.utc,)) {
        Err(e) if e.is_instance_of::<PyOverflowError>(py) => return Ok(None),
        utc => utc?,
    };
    let since = utc.sub(&types(py)?.epoch)?;
    let part = |name| since.getattr(name)?.extract::<i64>();
    let seconds = part("days")? * DAY + part("seconds")? * SECOND;
    Ok(Some(seconds + part("microseconds")?))
}

fn timestamp_from(name: &str, value: &Bound<'_, PyAny>) -> PyResult<i64> {
    if value.call_method0("utcoffset")?.is_none() {
        let message = format!("{name} requires a datetime with a time zone");
        return Err(PyValueError::new_err(message));
    }
    let found = timestamp_of(value)?;
    found.ok_or_else(|| PyValueError::new_err(format!("{name} is out of range: {value}")))
}

fn from_python<'a>(field: &Field, value: &'a Bound<'_, PyAny>) -> PyResult<Value<'a>> {
    let (py, name, ty) = (value.py(), &field.name, field.ty);
    let wrong = |what: &str| Err(PyTypeError::new_err(format!("{name} requires {what}")));
    let is = |class: &Py<PyAny>| value.is_instance(class.bind(py));
    let is_bool = value.is_instance_of::<PyBool>();
    if value.is_none() {
        return Ok(Value::Null);
    }
    Ok(match ty {
        Type::Bool if is_bool => Value::Bool(value.extract()?),
        Type::Bool => return wrong("a bool"),
        Type::Int { .. } | Type::Float32 | Type::Float64 if is_bool => {
            return wrong("a number, not a bool");
        }
        Type::Int { .. } => Value::Int(value.extract().map_err(|e: PyErr| {
            PyValueError::new_err(if e.is_instance_of::<PyOverflowError>(py) {
                format!("{name} is out of range for {ty}")
            } else {
                format!("{name} requires an int")
            })
        })?),
        Type::Float32 | Type::Float64 => Value::Float(float_from(name, ty, value)?),
        Type::Decimal { .. } => {
            if is_bool || !(value.is_instance_of::<PyInt>() || is(&types(py)?.decimal)?) {
                return wrong("a Decimal or an int");
            }
            Value::Decimal(decimal_from(name, value)?)
        }
        Type::Date => {
            if !is(&types(py)?.date)? || is(&types(py)?.datetime)? {
                return wrong("a date");
            }
            Value::Date(value.call_method0("toordinal")?.extract::<i32>()? - EPOCH)
        }
        Type::Time => {
            if !is(&types(py)?.time)? {
                return wrong("a time");
            }
            if !value.getattr("tzinfo")?.is_none() {
                let message = format!("{name} requires a time without a time zone");
                return Err(PyValueError::new_err(message));
            }
            let part = |name| value.getattr(name)?.extract::<i64>();
            let minutes = part("hour")? * 60 + part("minute")?;
            Value::Time((minutes * 60 + part("second")?) * SECOND + part("microsecond")?)
        }
        Type::Timestamp => {
            if !is(&types(py)?.datetime)? {
                return wrong("a datetime");
            }
            Value::Timestamp(timestamp_from(name, value)?)
        }
        Type::String => match value.cast::<PyString>() {
            Ok(text) => Value::String(text.to_cow()?),
            Err(_) => return wrong("a string"),
        },
        Type::Bytes => {
            if let Ok(bytes) = value.cast::<PyBytes>() {
                Value::Bytes(Cow::Borrowed(bytes.as_bytes()))
            } else if value.is_instance_of::<PyByteArray>()
                || value.is_instance_of::<PyMemoryView>()
            {
                Value::Bytes(Cow::Owned(bytes_of(value)?.as_bytes().into()))
            } else {
                return wrong("bytes");
            }
        }
    })
}

fn to_python<'py>(py: Python<'py>, value: &Value) -> PyResult<Bound<'py, PyAny>> {
    let from_epoch = |micros: i64| {
        let types = types(py)?;
        let (days, rest) = (micros.div_euclid(DAY), micros.rem_euclid(DAY));
        let since = (days, rest / SECOND, rest % SECOND);
        let since = types.timedelta.bind(py).call1(since)?;
        types.epoch.bind(py).add(since)
    };
    match value {
        Value::Null => Ok(py.None().into_bound(py)),
        Value::Bool(value) => Ok(PyBool::new(py, *value).to_owned().into_any()),
        Value::Int(value) => match i64::try_from(*value) {
            Ok(value) => Ok(value.into_pyobject(py)?.into_any()),
            Err(_) => Ok(value.into_pyobject(py)?.into_any()),
        },
        Value::Float(value) => Ok(PyFloat::new(py, *value).into_any()),
        Value::Decimal(value) => types(py)?.decimal.bind(py).call1((value.to_string(),)),
        Value::Date(days) => {
            let date = types(py)?.date.bind(py);
            date.call_method1("fromordinal", (days + EPOCH,))
        }
        Value::Time(micros) => from_epoch(*micros)?.call_method0("time"),
        Value::Timestamp(micros) => from_epoch(*micros),
        Value::String(text) => Ok(PyString::new(py, text).into_any()),
        Value::Bytes(bytes) => Ok(PyBytes::new(py, bytes).into_any()),
    }
}

fn bytes_of<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyBytes>> {
    if let Ok(bytes) = value.cast::<PyBytes>() {
        return Ok(bytes.clone());
    }
    let bytes = value.py().get_type::<PyBytes>().call1((value,))?;
    Ok(bytes.cast_into()?)
}

fn read_value<'py>(
    codec: &codec::RecordCodec,
    record: &Bound<'py, PyBytes>,
    i: usize,
) -> PyResult<Bound<'py, PyAny>> {
    let data = record.as_bytes();
    let value = codec.get(data, i)?;
    let Value::Bytes(bytes) = value else {
        return to_python(record.py(), &value);
    };
    let start = bytes.as_ptr().addr() - data.as_ptr().addr();
    let span = PySlice::new(
        record.py(),
        start as isize,
        (start + bytes.len()) as isize,
        1,
    );
    PyMemoryView::from(record)?.get_item(span)
}

#[pyclass(frozen, module = "torva_db._rust")]
struct RecordCodec {
    codec: codec::RecordCodec,
    names: Vec<Py<PyString>>,
    places: HashMap<String, usize>,
}

impl RecordCodec {
    fn place(&self, name: &str) -> PyResult<usize> {
        let place = self.places.get(name).copied();
        place.ok_or_else(|| PyKeyError::new_err(name.to_string()))
    }
}

#[pymethods]
impl RecordCodec {
    #[new]
    fn new(fields: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = fields.py();
        let codec = codec::RecordCodec::new(read_fields(fields)?)?;
        let names = || codec.fields().iter().map(|f| &f.name);
        Ok(RecordCodec {
            names: names().map(|n| PyString::new(py, n).unbind()).collect(),
            places: names().cloned().zip(0..).collect(),
            codec,
        })
    }

    fn encode<'py>(&self, record: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyBytes>> {
        let py = record.py();
        let mismatch = || PyValueError::new_err("Record fields must match schema exactly");
        if record.len()? != self.names.len() {
            return Err(mismatch());
        }
        let mut given = Vec::with_capacity(self.names.len());
        for name in &self.names {
            if !record.contains(name)? {
                return Err(mismatch());
            }
            given.push(record.get_item(name)?);
        }
        let values = self.codec.fields().iter().zip(&given);
        let values: Vec<_> = values
            .map(|(field, value)| from_python(field, value))
            .collect::<PyResult<_>>()?;
        Ok(PyBytes::new(py, &self.codec.encode(&values)?))
    }

    fn get<'py>(&self, record: &Bound<'py, PyAny>, name: &str) -> PyResult<Bound<'py, PyAny>> {
        read_value(&self.codec, &bytes_of(record)?, self.place(name)?)
    }

    fn validate(&self, record: &Bound<'_, PyAny>) -> PyResult<()> {
        Ok(self.codec.validate(bytes_of(record)?.as_bytes())?)
    }

    fn decode<'py>(&self, record: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
        let (row, record) = (PyDict::new(record.py()), bytes_of(record)?);
        for (i, name) in self.names.iter().enumerate() {
            row.set_item(name, read_value(&self.codec, &record, i)?)?;
        }
        Ok(row)
    }
}

struct Operation {
    name: Py<PyString>,
    source: Option<usize>,
    default: Py<PyAny>,
    required: bool,
}

#[pyclass(frozen, module = "torva_db._rust")]
struct ProjectionCodec {
    codec: codec::RecordCodec,
    operations: Vec<Operation>,
}

#[pymethods]
impl ProjectionCodec {
    #[new]
    #[pyo3(signature = (source, target, defaults = None))]
    fn new(
        py: Python<'_>,
        source: &schema::Schema,
        target: &schema::Schema,
        defaults: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let source = &source.0.columns;
        let codec = codec::RecordCodec::new(source.iter().map(Column::stored).collect())?;
        let mut operations = Vec::new();
        for given in target.0.columns.iter() {
            let field = given.stored();
            let name = PyString::new(py, &field.name).unbind();
            let before = codec.fields().iter().position(|f| f.id == field.id);
            if let Some(i) = before {
                if source[i].field.ty != given.field.ty {
                    let message = "Explicit type conversion required";
                    return Err(PyValueError::new_err(message));
                }
                operations.push(Operation {
                    name,
                    source: before,
                    default: py.None(),
                    required: !field.nullable,
                });
                continue;
            }
            let default = match defaults {
                Some(defaults) => defaults.get_item(field.id)?,
                None => None,
            };
            if let Some(default) = &default {
                let value = from_python(&field, default)?;
                codec::RecordCodec::new(vec![field.clone()])?.encode(&[value])?;
            }
            operations.push(Operation {
                name,
                source: None,
                default: default.map_or_else(|| py.None(), Bound::unbind),
                required: !field.nullable,
            });
        }
        Ok(ProjectionCodec { codec, operations })
    }

    fn decode<'py>(&self, record: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyDict>> {
        let (row, record) = (PyDict::new(record.py()), bytes_of(record)?);
        for operation in &self.operations {
            let value = match operation.source {
                Some(i) => read_value(&self.codec, &record, i)?,
                None => operation.default.bind(record.py()).clone(),
            };
            if operation.required && value.is_none() {
                let message = format!("{} cannot be null", operation.name);
                return Err(PyValueError::new_err(message));
            }
            row.set_item(&operation.name, value)?;
        }
        Ok(row)
    }
}

fn read_key<'a>(fields: &[Field], key: &'a [Bound<'_, PyAny>]) -> PyResult<codec::Key<'a>> {
    if key.len() != fields.len() {
        return Err(PyValueError::new_err("Incorrect composite key arity"));
    }
    let values = fields.iter().zip(key);
    values
        .map(|(field, value)| from_python(field, value))
        .collect()
}

fn parts<'py>(key: &Bound<'py, PyAny>) -> PyResult<Vec<Bound<'py, PyAny>>> {
    key.try_iter()?.collect()
}

#[pyclass(frozen, module = "torva_db._rust")]
struct KeyCodec(codec::KeyCodec);

#[pymethods]
impl KeyCodec {
    #[new]
    fn new(fields: &Bound<'_, PyAny>, keys: &Bound<'_, PyAny>) -> PyResult<Self> {
        let fields = read_fields(fields)?;
        let keys = keys.try_iter()?.map(|key| parts(&key?));
        let keys = keys.collect::<PyResult<Vec<_>>>()?;
        let values = keys.iter().map(|key| read_key(&fields, key));
        let values = values.collect::<PyResult<Vec<_>>>()?;
        Ok(KeyCodec(codec::KeyCodec::new(fields.clone(), values)?))
    }

    #[classmethod]
    fn from_bytes(
        _: &Bound<'_, PyType>,
        fields: &Bound<'_, PyAny>,
        count: usize,
        buffer: &Bound<'_, PyAny>,
    ) -> PyResult<Self> {
        let (fields, buffer) = (read_fields(fields)?, bytes_of(buffer)?);
        let codec = codec::KeyCodec::from_bytes(fields, count, buffer.as_bytes())?;
        Ok(KeyCodec(codec))
    }

    #[getter]
    fn count(&self) -> usize {
        self.0.len()
    }

    fn to_bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.0.to_bytes())
    }

    fn get<'py>(&self, py: Python<'py>, index: isize) -> PyResult<Bound<'py, PyTuple>> {
        let place = usize::try_from(index).map_err(|_| PyIndexError::new_err(index))?;
        let key = self.0.get(place)?;
        let values = key.iter().map(|value| to_python(py, value));
        PyTuple::new(py, values.collect::<PyResult<Vec<_>>>()?)
    }

    fn lower_bound(&self, target: &Bound<'_, PyAny>) -> PyResult<usize> {
        let target = parts(target)?;
        Ok(self.0.lower_bound(&read_key(self.0.fields(), &target)?)?)
    }

    fn find(&self, target: &Bound<'_, PyAny>) -> PyResult<Option<usize>> {
        let target = parts(target)?;
        Ok(self.0.find(&read_key(self.0.fields(), &target)?)?)
    }
}

fn check_signals() -> crate::errors::Outcome<()> {
    Python::attach(|py| py.check_signals().map_err(|e| raised::thrown(py, e)))
}

#[pymodule]
fn _rust(module: &Bound<'_, PyModule>) -> PyResult<()> {
    crate::settings::set_interrupt(check_signals);
    module.add_class::<RecordCodec>()?;
    module.add_class::<ProjectionCodec>()?;
    module.add_class::<KeyCodec>()?;
    module.add_class::<engine::Engine>()?;
    module.add_class::<schema::Field>()?;
    module.add_class::<schema::Schema>()?;
    module.add_class::<engine::Mark>()?;
    module.add_class::<engine::Rows>()?;
    module.add_class::<engine::Statement>()?;
    module.add_class::<inspect::Catalog>()?;
    module.add_class::<inspect::Definition>()?;
    module.add_class::<inspect::Inspector>()?;
    module.add_class::<inspect::Pattern>()?;
    module.add_class::<storage::Root>()?;
    module.add_class::<storage::Scan>()?;
    module.add_class::<storage::Segment>()?;
    module.add_class::<storage::Tree>()?;
    module.add("FLUSH_BYTES", crate::engine::FLUSH_BYTES)?;
    module.add_function(wrap_pyfunction!(inspect::one_case, module)?)?;
    module.add_function(wrap_pyfunction!(inspect::prefix_end, module)?)?;
    module.add_function(wrap_pyfunction!(inspect::read_wit, module)?)?;
    module.add_function(wrap_pyfunction!(inspect::words, module)?)?;
    module.add_function(wrap_pyfunction!(inspect::set_settings, module)?)?;
    module.add_function(wrap_pyfunction!(storage::set_disk, module)?)
}
