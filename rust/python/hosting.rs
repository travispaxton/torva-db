use std::sync::Arc;

use pyo3::exceptions::{PyException, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyTuple};

use super::raised::thrown;
use super::{from_python, timestamp_of, to_python, types};
use crate::codec::Field;
use crate::engine::{Clock, GivenLimits, Limits, Options, check_services};
use crate::errors::Failure;
use crate::trigger::{Argument, HostError, Hosted, Service, ServiceDef, ServiceFunction, Shape};
use crate::value::Value;

type GivenFunction = (String, Vec<(String, String)>, Option<String>, bool);
type GivenService = (String, Py<PyAny>, Vec<GivenFunction>);
pub type ShownLimits = (Option<usize>, Option<u64>, Option<u64>, Option<usize>);
pub type GivenOptions = (bool, u64, ShownLimits, Option<Py<PyAny>>, Vec<GivenService>);

struct Object {
    name: String,
    object: Py<PyAny>,
}

fn shown(py: Python<'_>, argument: &Argument) -> PyResult<Py<PyAny>> {
    match argument {
        Argument::One(value) => Ok(to_python(py, value)?.unbind()),
        Argument::Many(values) => {
            let values = values.iter().map(|value| to_python(py, value));
            let values = values.collect::<PyResult<Vec<_>>>()?;
            Ok(PyList::new(py, values)?.into_any().unbind())
        }
    }
}

fn returned(name: &str, shape: &Shape, value: &Bound<'_, PyAny>) -> PyResult<Argument> {
    let one = |value: &Bound<'_, PyAny>| {
        if value.is_none() && !shape.nullable {
            return Err(PyTypeError::new_err(format!("{name} returned None")));
        }
        let field = Field {
            id: 0,
            name: name.into(),
            ty: shape.ty,
            nullable: shape.nullable,
        };
        let value = from_python(&field, value)?.into_owned();
        match &value {
            Value::Int(number) if i64::try_from(*number).is_err() => {
                let message = format!("{name} returned a number outside of int64: {number}");
                Err(PyValueError::new_err(message))
            }
            _ => Ok(value),
        }
    };
    if !shape.list {
        return Ok(Argument::One(one(value)?));
    }
    if !value.is_instance_of::<PyList>() && !value.is_instance_of::<PyTuple>() {
        return Err(PyTypeError::new_err(format!("{name} requires a list")));
    }
    let values = value.try_iter()?.map(|value| one(&value?));
    Ok(Argument::Many(values.collect::<PyResult<_>>()?))
}

fn message(py: Python<'_>, e: &PyErr) -> String {
    let text = e.value(py).str().map(|text| text.to_string_lossy().into());
    match text {
        Ok(text) if !String::is_empty(&text) => text,
        _ => {
            let name = e.get_type(py).name();
            name.map_or_else(|_| "unknown error".into(), |name| name.to_string())
        }
    }
}

impl Object {
    fn called(
        &self,
        py: Python<'_>,
        function: &ServiceFunction,
        given: &[Argument],
    ) -> PyResult<Option<Argument>> {
        let given = given.iter().map(|argument| shown(py, argument));
        let given = PyTuple::new(py, given.collect::<PyResult<Vec<_>>>()?)?;
        let method = self.object.bind(py).getattr(&function.name)?;
        let value = method.call1(given)?;
        let name = format!("{}.{}", self.name, function.name);
        let shape = function.result.as_ref();
        shape
            .map(|shape| returned(&name, shape, &value))
            .transpose()
    }
}

impl Service for Object {
    fn call(&self, function: &ServiceFunction, given: Vec<Argument>) -> Hosted<Option<Argument>> {
        Python::attach(|py| {
            self.called(py, function, &given).map_err(|e| {
                if e.is_instance_of::<PyException>(py) {
                    HostError::Statement(message(py, &e))
                } else {
                    HostError::Stopped(Failure::Stopped(Box::new(e)))
                }
            })
        })
    }
}

fn read_time(py: Python<'_>, clock: &Py<PyAny>) -> PyResult<i64> {
    let now = clock.bind(py).call0()?;
    if !now.is_instance(types(py)?.datetime.bind(py))? || now.call_method0("utcoffset")?.is_none() {
        let message = "The clock must return a datetime with a time zone";
        return Err(PyTypeError::new_err(message));
    }
    let found = timestamp_of(&now)?;
    found.ok_or_else(|| PyValueError::new_err(format!("The clock is out of range: {now}")))
}

fn read_service((name, object, functions): GivenService) -> crate::Result<Arc<ServiceDef>> {
    let functions = functions.into_iter().map(|given| {
        let (name, parameters, result, after_commit) = given;
        let parameters = parameters.into_iter();
        let parameters = parameters.map(|(name, ty)| Ok((name, Shape::read(&ty)?)));
        Ok(ServiceFunction {
            name,
            parameters: parameters.collect::<crate::Result<_>>()?,
            result: result.map(|ty| Shape::read(&ty)).transpose()?,
            after_commit,
        })
    });
    let functions = functions.collect::<crate::Result<_>>()?;
    let service = Object {
        name: name.clone(),
        object,
    };
    Ok(Arc::new(ServiceDef {
        name,
        functions,
        service: Some(Arc::new(service)),
    }))
}

pub fn read_limits(given: ShownLimits) -> GivenLimits {
    let (memory_bytes, fuel, fuel_per_row, depth) = given;
    GivenLimits {
        memory_bytes,
        fuel,
        fuel_per_row,
        depth,
    }
}

pub fn read_options(given: GivenOptions) -> PyResult<Options> {
    let (sync, flush_bytes, limits, clock, services) = given;
    let services = services.into_iter().map(read_service);
    let services: Vec<_> = services.collect::<crate::Result<_>>()?;
    check_services(&services)?;
    let mut options = Options {
        sync,
        flush_bytes,
        limits: Limits::default().changed(read_limits(limits)),
        services,
        ..Options::default()
    };
    if let Some(clock) = clock {
        let clock: Clock =
            Arc::new(move || Python::attach(|py| read_time(py, &clock).map_err(|e| thrown(py, e))));
        options.clock = clock;
    }
    Ok(options)
}
