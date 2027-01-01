use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyMapping, PyMemoryView,
    PyString, PyTuple,
};

use super::hosting::{GivenOptions, ShownLimits, read_limits, read_options};
use super::inspect::Inspector;
use super::raised::{attached, row_errors, thrown, tuple_of, understood};
use super::schema::Schema;
use super::{bytes_of, from_python, timestamp_of, to_python, types};
use crate::access::NewAccess;
use crate::catalog::{Change, Column, ForeignKey, Index, NewColumn, NewTrigger, OnDelete, Ttl};
use crate::codec::Field;
use crate::engine::{
    self, Changes, Database, Given, GivenKey, KeyRange, Member, NewTable, Record, Request, Saved,
    ShownKey, Status, Table, TableState, User, World, checked_columns, listed, patterns,
};
use crate::errors::{Failure, Outcome};
use crate::number::Number;
use crate::sql::binder::Parameter;
use crate::sql::executor::{self, Done, check_count};
use crate::sql::expression::Datum;
use crate::sql::functions::in_range;
use crate::sql::parser::parse;
use crate::sql::planner::{plan, plans};
use crate::sql::syntax;
use crate::trigger::EVENTS;
use crate::value::Value;

fn run<R: Send>(py: Python<'_>, action: impl FnOnce() -> Outcome<R> + Send) -> PyResult<R> {
    Ok(py.detach(action)?)
}

fn type_name(value: &Bound<'_, PyAny>) -> String {
    let name = value.get_type().name();
    name.map_or_else(|_| "object".into(), |name| name.to_string())
}

fn is_mapping(value: &Bound<'_, PyAny>) -> bool {
    value.cast::<PyMapping>().is_ok()
}

fn text_of(value: &Bound<'_, PyAny>) -> PyResult<String> {
    match value.cast::<PyString>() {
        Ok(text) => Ok(text.to_cow()?.into_owned()),
        Err(_) => Ok(value.str()?.to_cow()?.into_owned()),
    }
}

fn names_of(what: &str, names: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
    if names.is_instance_of::<PyString>() {
        let message = format!("{what} must be a collection of names, not a string");
        return Err(PyTypeError::new_err(message));
    }
    names.try_iter()?.map(|name| text_of(&name?)).collect()
}

fn columns_of(columns: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Vec<String>>> {
    let names = columns.map(|columns| names_of("columns", columns));
    names.transpose()
}

fn likes_of(option: &str, given: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<(String, String)>> {
    let Some(given) = given else {
        return Ok(Vec::new());
    };
    let Ok(given) = given.cast::<PyMapping>() else {
        let found = type_name(given);
        let message = format!("{option} must be a mapping, not {found}");
        return Err(PyTypeError::new_err(message));
    };
    let items = given.items()?;
    let pairs = items.iter().map(|item| {
        let (name, pattern): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item.extract()?;
        let Ok(pattern) = pattern.cast::<PyString>() else {
            let message = format!("A pattern must be a string, not {}", type_name(&pattern));
            return Err(PyTypeError::new_err(message));
        };
        Ok((text_of(&name)?, pattern.to_cow()?.into_owned()))
    });
    pairs.collect()
}

fn rowed<T>(made: PyResult<T>, py: Python<'_>) -> Outcome<crate::Result<T>> {
    match made {
        Ok(made) => Ok(Ok(made)),
        Err(e) => match understood(py, e) {
            Failure::Value(message) => Ok(Err(crate::Error::Value(message))),
            Failure::Type(message) => Ok(Err(crate::Error::Type(message))),
            e => Err(e),
        },
    }
}

fn read_value(column: &Column, value: &Bound<'_, PyAny>) -> PyResult<Datum> {
    if column.mask.is_empty() {
        return Ok(from_python(&column.field, value)?.into_owned());
    }
    if value.is_none() {
        return Ok(Value::Null);
    }
    let Ok(text) = value.cast::<PyString>() else {
        let message = format!("{} requires a string", column.name());
        return Err(PyTypeError::new_err(message));
    };
    Ok(column.read(Value::String(text.to_cow()?.into_owned().into()))?)
}

fn read_values(columns: &[Column], key: &Bound<'_, PyAny>) -> PyResult<Vec<Datum>> {
    if !key.is_instance_of::<PyTuple>() && !key.is_instance_of::<PyList>() {
        let message = format!("A key must be a tuple, not {}", type_name(key));
        return Err(PyTypeError::new_err(message));
    }
    let mut columns = columns.iter();
    let values = key.try_iter()?.map(|value| match columns.next() {
        Some(column) => read_value(column, &value?),
        None => Ok(Value::Null),
    });
    values.collect()
}

fn read_key(state: &TableState, key: &Bound<'_, PyAny>) -> Outcome<GivenKey> {
    let arity = key
        .len()
        .is_ok_and(|count| count == state.key_columns.len());
    if !arity && (key.is_instance_of::<PyTuple>() || key.is_instance_of::<PyList>()) {
        return Ok(crate::invalid("Incorrect composite key arity"));
    }
    rowed(read_values(&state.key_columns, key), key.py())
}

fn read_slot(
    state: &TableState,
    place: usize,
    value: &Bound<'_, PyAny>,
) -> Outcome<crate::Result<Datum>> {
    let column = &state.stored[place];
    let numbered = state.table.sequences.contains(&column.field.id);
    if numbered && column.mask.is_empty() && !value.is_instance_of::<PyInt>() {
        let message = format!("{} requires an integer", column.name());
        return Ok(Err(crate::Error::Type(message)));
    }
    rowed(read_value(column, value), value.py())
}

fn read_row(state: &TableState, row: &Bound<'_, PyAny>) -> Outcome<Given> {
    let py = row.py();
    let raised = |e| thrown(py, e);
    if !is_mapping(row) {
        let message = format!("A row must be a mapping, not {}", type_name(row));
        return Ok(Given::wrong(crate::Error::Type(message)));
    }
    let mut given = Given {
        slots: vec![None; state.stored.len()],
        ..Given::default()
    };
    let mut take = |name: Bound<'_, PyAny>, value: Bound<'_, PyAny>| -> Outcome<()> {
        let name = text_of(&name).map_err(raised)?;
        if let Some(place) = state.named(&name) {
            given.slots[place] = Some(read_slot(state, place, &value)?);
        } else if state.schema().named(&name).is_some() {
            given.computed.push(name);
        } else {
            given.unknown.insert(name);
        }
        Ok(())
    };
    if let Ok(row) = row.cast::<PyDict>() {
        for (name, value) in row {
            take(name, value)?;
        }
        return Ok(given);
    }
    for name in row.try_iter().map_err(raised)? {
        let name = name.map_err(raised)?;
        let value = row.get_item(&name).map_err(raised)?;
        take(name, value)?;
    }
    Ok(given)
}

type Objects = Vec<Py<PyAny>>;

fn collected(rows: &Bound<'_, PyAny>) -> PyResult<Objects> {
    rows.try_iter()?.map(|row| Ok(row?.unbind())).collect()
}

fn read_rows(state: &TableState, rows: &Objects) -> Outcome<Vec<Given>> {
    Python::attach(|py| {
        let rows = rows.iter().map(|row| read_row(state, row.bind(py)));
        rows.collect()
    })
}

fn read_keys(state: &TableState, keys: &Objects) -> Outcome<Vec<GivenKey>> {
    Python::attach(|py| {
        let keys = keys.iter().map(|key| read_key(state, key.bind(py)));
        keys.collect()
    })
}

fn named_values(
    names: &[String],
    columns: &[Column],
    row: &Bound<'_, PyAny>,
) -> PyResult<Vec<Datum>> {
    if !is_mapping(row) {
        let message = format!("A row must be a mapping, not {}", type_name(row));
        return Err(PyTypeError::new_err(message));
    }
    for name in names {
        if !row.contains(name)? {
            let message = format!("Missing value for column: {name}");
            return Err(PyValueError::new_err(message));
        }
    }
    let pairs = names.iter().zip(columns);
    let values = pairs.map(|(name, column)| read_value(column, &row.get_item(name)?));
    values.collect()
}

#[derive(FromPyObject)]
struct GivenRange {
    lower: Option<Py<PyAny>>,
    upper: Option<Py<PyAny>>,
    lower_inclusive: bool,
    upper_inclusive: bool,
    text_prefix: bool,
}

impl GivenRange {
    fn read(&self, py: Python<'_>, columns: &[Column]) -> PyResult<KeyRange> {
        let read = |bound: &Option<Py<PyAny>>| {
            let bound = bound.as_ref().map(|bound| bound.bind(py));
            bound.map(|bound| read_values(columns, bound)).transpose()
        };
        if let Some(lower) = &self.lower
            && self.text_prefix
            && let Ok(count) = lower.bind(py).len()
            && let Some(column) = count.checked_sub(1).and_then(|last| columns.get(last))
            && !column.mask.is_empty()
        {
            let message = format!(
                "starts_with does not work on a masked column, use like: {}",
                column.name()
            );
            return Err(PyValueError::new_err(message));
        }
        Ok(KeyRange {
            lower: read(&self.lower)?,
            upper: read(&self.upper)?,
            lower_inclusive: self.lower_inclusive,
            upper_inclusive: self.upper_inclusive,
        })
    }
}

#[derive(FromPyObject)]
struct GivenColumn {
    name: String,
    #[pyo3(attribute("type"))]
    ty: String,
    nullable: bool,
    default: Py<PyAny>,
    auto: bool,
    mask: String,
    computed: String,
}

impl GivenColumn {
    fn read(self, py: Python<'_>) -> PyResult<NewColumn> {
        let default = self.default.bind(py);
        let mut made = None;
        if !default.is_none()
            && let Ok(ty) = self.ty.parse()
        {
            let field = Field {
                id: 0,
                name: self.name.clone(),
                ty,
                nullable: self.nullable,
            };
            made = Some(from_python(&field, default)?.into_owned());
        }
        Ok(NewColumn {
            name: self.name,
            ty: self.ty,
            nullable: self.nullable,
            default: made,
            auto: self.auto,
            mask: self.mask,
            computed: self.computed,
        })
    }
}

#[derive(FromPyObject)]
struct GivenForeignKey {
    name: String,
    columns: Vec<String>,
    table: String,
    references: Vec<String>,
    on_delete: String,
}

impl GivenForeignKey {
    fn read(self) -> PyResult<ForeignKey> {
        Ok(ForeignKey {
            on_delete: OnDelete::read(&self.on_delete)?,
            name: self.name,
            columns: self.columns,
            table: self.table,
            references: self.references,
        })
    }
}

#[derive(FromPyObject)]
struct GivenIndex {
    name: String,
    columns: Vec<String>,
    unique: bool,
    text: bool,
}

impl From<GivenIndex> for Index {
    fn from(given: GivenIndex) -> Self {
        Index {
            name: given.name,
            columns: given.columns,
            unique: given.unique,
            text: given.text,
        }
    }
}

fn ttl_of((column, microseconds): (String, i128)) -> Ttl {
    Ttl {
        column,
        microseconds,
    }
}

fn wasm_of(kind: &str, wasm: &Bound<'_, PyAny>) -> PyResult<Arc<[u8]>> {
    if wasm.is_instance_of::<PyBytes>()
        || wasm.is_instance_of::<PyByteArray>()
        || wasm.is_instance_of::<PyMemoryView>()
    {
        return Ok(bytes_of(wasm)?.as_bytes().into());
    }
    let message = format!("A {kind} requires compiled WASM, not {}", type_name(wasm));
    Err(PyTypeError::new_err(message))
}

fn status_of(status: &str) -> PyResult<Status> {
    Ok(match status {
        "done" => Status::Done,
        "failed" => Status::Failed,
        "interrupted" => Status::Interrupted,
        _ => return Err(PyValueError::new_err("Unknown status")),
    })
}

#[pyclass(module = "torva_db._rust")]
pub struct Rows {
    rows: Mutex<Option<engine::Rows>>,
    names: Vec<Py<PyString>>,
}

impl Rows {
    fn new(py: Python<'_>, rows: engine::Rows, names: &[String]) -> Self {
        let names = names.iter().map(|name| PyString::intern(py, name).unbind());
        Rows {
            rows: Mutex::new(Some(rows)),
            names: names.collect(),
        }
    }
}

fn shown_row<'py>(
    py: Python<'py>,
    names: &[Py<PyString>],
    row: &Record,
) -> PyResult<Bound<'py, PyDict>> {
    let made = PyDict::new(py);
    for (name, value) in names.iter().zip(row) {
        made.set_item(name, to_python(py, value)?)?;
    }
    Ok(made)
}

#[pymethods]
impl Rows {
    fn __iter__(this: PyRef<'_, Self>) -> PyRef<'_, Self> {
        this
    }

    fn __next__<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        let found = run(py, || {
            let mut rows = self.rows.lock().unwrap_or_else(PoisonError::into_inner);
            let found = rows.as_mut().and_then(Iterator::next).transpose();
            if !matches!(found, Ok(Some(_))) {
                *rows = None;
            }
            found
        })?;
        let row = found.map(|row| shown_row(py, &self.names, &row));
        row.transpose()
    }
}

#[pyclass(frozen, module = "torva_db._rust")]
pub struct Mark(engine::Mark);

#[pyclass(frozen, module = "torva_db._rust")]
pub struct Statement {
    sql: String,
    statement: syntax::Statement,
    #[pyo3(get)]
    parameters: usize,
}

#[pymethods]
impl Statement {
    #[new]
    fn new(sql: &Bound<'_, PyAny>) -> PyResult<Self> {
        let Ok(text) = sql.cast::<PyString>() else {
            let message = format!("SQL must be a string, not {}", type_name(sql));
            return Err(Failure::programming(message).into());
        };
        let sql = text.to_cow()?.into_owned();
        let (statement, parameters) = parse(&sql)?;
        Ok(Statement {
            sql,
            statement,
            parameters,
        })
    }

    fn check(&self, parameters: &Bound<'_, PyAny>) -> PyResult<()> {
        check_parameters(parameters, self.parameters)
    }

    #[getter]
    fn kind(&self) -> &'static str {
        use syntax::Statement::*;
        match &self.statement {
            Select(_) => "select",
            Explain(_) => "explain",
            Insert(_) | Update(_) | Delete(_) => "change",
            Begin => "begin",
            Commit => "commit",
            Rollback => "rollback",
            Savepoint(_) => "savepoint",
            RollbackTo(_) => "rollback to",
            Release(_) => "release",
            _ => "definition",
        }
    }

    #[getter]
    fn savepoint(&self) -> Option<&str> {
        match &self.statement {
            syntax::Statement::Savepoint(name)
            | syntax::Statement::RollbackTo(name)
            | syntax::Statement::Release(name) => Some(name),
            _ => None,
        }
    }
}

fn utc_of(value: &Bound<'_, PyAny>) -> PyResult<i64> {
    if value.call_method0("utcoffset")?.is_none() {
        let shown: String = value.call_method1("isoformat", (" ",))?.extract()?;
        let message = format!("A timestamp requires a time zone, such as {shown}+00:00");
        return Err(PyValueError::new_err(message));
    }
    timestamp_of(value)?
        .ok_or_else(|| PyValueError::new_err(format!("The timestamp is out of range: {value}")))
}

fn moment_of(value: &Bound<'_, PyAny>, ty: crate::value::Type) -> PyResult<Datum> {
    let field = Field {
        id: 0,
        name: "The value".into(),
        ty,
        nullable: true,
    };
    Ok(from_python(&field, value)?.into_owned())
}

fn read_parameter(value: &Bound<'_, PyAny>) -> PyResult<Datum> {
    let types = types(value.py())?;
    let is = |class: &Py<PyAny>| value.is_instance(class.bind(value.py()));
    if value.is_none() {
        return Ok(Value::Null);
    }
    if value.is_instance_of::<PyBool>() {
        return Ok(Value::Bool(value.extract()?));
    }
    if value.is_instance_of::<PyInt>() {
        let number = value.extract().unwrap_or(i128::MAX);
        let number = in_range(number);
        let number = number.map_err(|e| PyValueError::new_err(e.to_string()));
        return Ok(Value::Int(number?));
    }
    if value.is_instance_of::<PyFloat>() {
        return Ok(Value::Float(value.extract()?));
    }
    if is(&types.decimal)? {
        if !value.call_method0("is_finite")?.is_truthy()? {
            let message = format!("A decimal must be finite: {value}");
            return Err(PyValueError::new_err(message));
        }
        let plain = types.decimal.bind(value.py()).call1((value,))?;
        let number = plain.str()?.to_cow()?.parse::<Number>();
        let number = number.map_err(|()| PyValueError::new_err("Not a valid decimal"))?;
        if number.digits() > 1000 || number.adjusted().abs() > 1000 {
            return Err(PyValueError::new_err("A decimal has too many digits"));
        }
        return Ok(Value::Decimal(number));
    }
    if let Ok(text) = value.cast::<PyString>() {
        return Ok(Value::String(text.to_cow()?.into_owned().into()));
    }
    if value.is_instance_of::<PyBytes>()
        || value.is_instance_of::<PyByteArray>()
        || value.is_instance_of::<PyMemoryView>()
    {
        return Ok(Value::Bytes(bytes_of(value)?.as_bytes().to_vec().into()));
    }
    if is(&types.datetime)? {
        return Ok(Value::Timestamp(utc_of(value)?));
    }
    if is(&types.date)? {
        return moment_of(value, crate::value::Type::Date);
    }
    if is(&types.time)? {
        if !value.getattr("tzinfo")?.is_none() {
            return Err(PyValueError::new_err("A time cannot have a time zone"));
        }
        return moment_of(value, crate::value::Type::Time);
    }
    let message = format!("Unsupported type: {}", type_name(value));
    Err(PyTypeError::new_err(message))
}

fn check_parameters(given: &Bound<'_, PyAny>, count: usize) -> PyResult<()> {
    static SEQUENCE: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    let py = given.py();
    let sequence = SEQUENCE.get_or_try_init(py, || {
        let class = py.import("collections.abc")?.getattr("Sequence")?;
        PyResult::Ok(class.unbind())
    })?;
    let is_text = given.is_instance_of::<PyString>() || given.is_instance_of::<PyBytes>();
    if is_text || !given.is_instance(sequence.bind(py))? {
        let found = type_name(given);
        let message = format!("Parameters must be a tuple or a list, not {found}");
        return Err(Failure::programming(message).into());
    }
    Ok(check_count(given.len()?, count)?)
}

fn read_parameters(given: &Bound<'_, PyAny>, count: usize) -> PyResult<Vec<Parameter>> {
    let py = given.py();
    check_parameters(given, count)?;
    let values = given.try_iter()?.map(|value| {
        let made = read_parameter(&value?);
        Ok(rowed(made, py)?)
    });
    values.collect()
}

type ShownDone = Py<PyTuple>;

fn show_done(py: Python<'_>, done: &Done) -> PyResult<ShownDone> {
    let outputs = done.outputs.as_ref().map(|outputs| {
        let outputs = outputs.iter().map(|output| {
            let kind = output.expression.ty.kind.to_string();
            (output.name.clone(), kind, output.nullable)
        });
        outputs.collect::<Vec<_>>()
    });
    let rows = done.rows.iter().map(|row| tuple_of(py, row));
    let rows = rows.collect::<PyResult<Vec<_>>>()?;
    let keys = done.keys.iter().map(|key| tuple_of(py, key));
    let keys = PyTuple::new(py, keys.collect::<PyResult<Vec<_>>>()?)?;
    let count = done.count.map_or(-1, |count| count as i64);
    let errors = row_errors(py, &done.errors)?;
    Ok((outputs, rows, count, keys, errors, done.changes.clone())
        .into_pyobject(py)?
        .unbind())
}

type ShownSaved<'py> = (Option<Bound<'py, PyTuple>>, Bound<'py, PyTuple>);

fn show_saved<'py>(py: Python<'py>, saved: &[Saved]) -> PyResult<Vec<ShownSaved<'py>>> {
    let made = saved.iter().map(|saved| {
        let key = saved.key.as_ref().map(|key| tuple_of(py, key));
        Ok((key.transpose()?, row_errors(py, &saved.errors)?))
    });
    made.collect()
}

fn show_keys<'py>(py: Python<'py>, keys: &[ShownKey]) -> PyResult<Vec<Bound<'py, PyTuple>>> {
    keys.iter().map(|key| tuple_of(py, key)).collect()
}

pub fn about<R: Send>(
    database: &Database,
    py: Python<'_>,
    table: u32,
    read: impl FnOnce(&World, &Arc<TableState>) -> Outcome<R> + Send,
) -> PyResult<R> {
    run(py, || {
        database.exclusive(|| {
            let (world, state) = Table::new(database, table).opened()?;
            read(&world, &state)
        })
    })
}

#[pyclass(frozen, name = "Database", module = "torva_db._rust")]
pub struct Engine(Database);

type ShownUser = (i64, String, bool);
type ShownCallout = (i64, String, String, Option<String>);
type GivenMember = (Option<i64>, Option<i64>);
type ShownAccess = (
    Vec<(String, String)>,
    Vec<(String, String)>,
    Vec<(String, String, String)>,
    String,
);

fn shown_user(user: User) -> ShownUser {
    (user.id, user.name, user.disabled)
}

fn member_of((user, group): GivenMember) -> Member {
    match (user, group) {
        (Some(id), _) => Member::User(id),
        (None, group) => Member::Group(group.unwrap_or_default()),
    }
}

fn shown_member(member: Member) -> GivenMember {
    match member {
        Member::User(id) => (Some(id), None),
        Member::Group(id) => (None, Some(id)),
    }
}

impl Engine {
    fn object(&self, table: &Table, key: Option<Py<PyAny>>) -> Outcome<Option<Vec<Datum>>> {
        let Some(key) = key else { return Ok(None) };
        let state = table.state()?;
        let key = Python::attach(|py| read_key(&state, key.bind(py)))??;
        Ok(Some(key))
    }

    fn table(&self, id: u32) -> Table {
        Table::new(&self.0, id)
    }

    fn about<R: Send>(
        &self,
        py: Python<'_>,
        table: u32,
        read: impl FnOnce(&World, &Arc<TableState>) -> Outcome<R> + Send,
    ) -> PyResult<R> {
        about(&self.0, py, table, read)
    }
}

type ShownTrigger = (
    String,
    Vec<&'static str>,
    &'static str,
    Vec<String>,
    Vec<String>,
    Vec<String>,
);

#[pymethods]
impl Engine {
    #[staticmethod]
    fn create(py: Python<'_>, path: PathBuf, options: GivenOptions) -> PyResult<Self> {
        let options = read_options(options)?;
        run(py, || Database::create(&path, options)).map(Engine)
    }

    #[staticmethod]
    fn open(py: Python<'_>, path: PathBuf, options: GivenOptions) -> PyResult<Self> {
        let options = read_options(options)?;
        run(py, || Database::open(&path, options)).map(Engine)
    }

    fn as_user(&self, py: Python<'_>, id: i64) -> PyResult<Self> {
        run(py, || self.0.as_user(id)).map(Engine)
    }

    fn full_access(&self) -> PyResult<Self> {
        Ok(Engine(self.0.full_access()?))
    }

    fn create_user(&self, py: Python<'_>, name: &str, disabled: bool) -> PyResult<i64> {
        run(py, || self.0.create_user(name, disabled))
    }

    fn user(&self, py: Python<'_>, id: i64) -> PyResult<ShownUser> {
        run(py, || self.0.user(id)).map(shown_user)
    }

    fn find_user(&self, py: Python<'_>, name: &str) -> PyResult<Option<ShownUser>> {
        Ok(run(py, || self.0.find_user(name))?.map(shown_user))
    }

    fn rename_user(&self, py: Python<'_>, id: i64, name: &str) -> PyResult<()> {
        run(py, || self.0.rename_user(id, name))
    }

    fn set_disabled(&self, py: Python<'_>, id: i64, disabled: bool) -> PyResult<()> {
        run(py, || self.0.set_disabled(id, disabled))
    }

    fn drop_user(&self, py: Python<'_>, id: i64) -> PyResult<()> {
        run(py, || self.0.drop_user(id))
    }

    fn create_group(&self, py: Python<'_>, name: &str) -> PyResult<i64> {
        run(py, || self.0.create_group(name))
    }

    fn group(&self, py: Python<'_>, id: i64) -> PyResult<(i64, String)> {
        run(py, || self.0.group(id)).map(|group| (group.id, group.name))
    }

    fn find_group(&self, py: Python<'_>, name: &str) -> PyResult<Option<(i64, String)>> {
        let found = run(py, || self.0.find_group(name))?;
        Ok(found.map(|group| (group.id, group.name)))
    }

    fn rename_group(&self, py: Python<'_>, id: i64, name: &str) -> PyResult<()> {
        run(py, || self.0.rename_group(id, name))
    }

    fn drop_group(&self, py: Python<'_>, id: i64) -> PyResult<()> {
        run(py, || self.0.drop_group(id))
    }

    fn add_member(&self, py: Python<'_>, group: i64, member: GivenMember) -> PyResult<bool> {
        run(py, || self.0.add_member(group, member_of(member)))
    }

    fn remove_member(&self, py: Python<'_>, group: i64, member: GivenMember) -> PyResult<bool> {
        run(py, || self.0.remove_member(group, member_of(member)))
    }

    fn groups_of(&self, py: Python<'_>, member: GivenMember) -> PyResult<Vec<i64>> {
        let found = run(py, || self.0.groups_of(member_of(member)))?;
        Ok(found.into_iter().collect())
    }

    fn members(&self, py: Python<'_>, group: i64) -> PyResult<Vec<GivenMember>> {
        let found = run(py, || self.0.members(group))?;
        Ok(found.into_iter().map(shown_member).collect())
    }

    fn set_access(
        &self,
        py: Python<'_>,
        table: &str,
        relations: Vec<(String, String)>,
        permissions: Vec<(String, String)>,
        fields: Vec<(String, String, String)>,
        creator: String,
    ) -> PyResult<()> {
        let new = NewAccess {
            relations,
            permissions,
            fields,
            creator,
        };
        run(py, || self.0.set_access(table, &new))
    }

    fn drop_access(&self, py: Python<'_>, table: &str) -> PyResult<()> {
        run(py, || self.0.drop_access(table))
    }

    fn access(&self, py: Python<'_>, table: u32) -> PyResult<Option<ShownAccess>> {
        self.about(py, table, |_, state| {
            let shown = state.table.access.as_ref().map(|access| {
                let relations = access.relations.iter();
                let creator = relations.clone().find(|relation| relation.to_creator);
                let fields = access.fields.iter().filter_map(|field| {
                    let column = state.schema().column(field.field)?;
                    let name = column.name().to_string();
                    Some((name, field.view.clone(), field.edit.clone()))
                });
                let permissions = access.permissions.iter();
                (
                    relations
                        .clone()
                        .map(|relation| (relation.name.clone(), relation.granted_by.clone()))
                        .collect(),
                    permissions
                        .map(|permission| (permission.name.clone(), permission.rule.clone()))
                        .collect(),
                    fields.collect(),
                    creator.map_or_else(String::new, |relation| relation.name.clone()),
                )
            });
            Ok(shown)
        })
    }

    fn grant(
        &self,
        py: Python<'_>,
        table: u32,
        key: Option<Py<PyAny>>,
        relation: &str,
        member: GivenMember,
        added: bool,
    ) -> PyResult<bool> {
        run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let key = self.object(&table, key)?;
                let (key, member) = (key.as_deref(), member_of(member));
                if added {
                    table.grant(key, relation, member)
                } else {
                    table.revoke(key, relation, member)
                }
            })
        })
    }

    fn grants(
        &self,
        py: Python<'_>,
        table: u32,
        key: Option<Py<PyAny>>,
    ) -> PyResult<Vec<(String, GivenMember)>> {
        let found = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let key = self.object(&table, key)?;
                table.grants(key.as_deref())
            })
        })?;
        let shown = found.into_iter();
        let shown = shown.map(|grant| (grant.relation, shown_member(grant.member)));
        Ok(shown.collect())
    }

    fn allows(
        &self,
        py: Python<'_>,
        table: u32,
        key: Py<PyAny>,
        action: &str,
        field: Option<&str>,
        user: Option<i64>,
    ) -> PyResult<bool> {
        run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let key = self.object(&table, Some(key))?.unwrap_or_default();
                table.allows(&key, action, field, user)
            })
        })
    }

    fn allowed_users(
        &self,
        py: Python<'_>,
        table: u32,
        key: Py<PyAny>,
        action: &str,
        field: Option<&str>,
    ) -> PyResult<Vec<i64>> {
        run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let key = self.object(&table, Some(key))?.unwrap_or_default();
                table.allowed_users(&key, action, field)
            })
        })
    }

    fn table_changes(&self, py: Python<'_>, names: Option<Vec<String>>) -> PyResult<Changes> {
        run(py, || self.0.table_changes(names.as_deref()))
    }

    fn inspect(&self) -> Inspector {
        Inspector(self.0.clone())
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        run(py, || self.0.close())
    }

    fn begin(&self, py: Python<'_>) -> PyResult<()> {
        run(py, || self.0.begin())
    }

    fn in_transaction(&self) -> bool {
        self.0.in_transaction()
    }

    fn end(&self, py: Python<'_>, status: &str) -> PyResult<()> {
        let status = status_of(status)?;
        run(py, || self.0.end(status))
    }

    fn mark(&self, py: Python<'_>) -> PyResult<Mark> {
        run(py, || self.0.mark()).map(Mark)
    }

    fn undo(&self, py: Python<'_>, mark: &Mark) -> PyResult<()> {
        run(py, || self.0.undo(mark.0))
    }

    fn return_to(&self, py: Python<'_>, mark: &Mark) -> PyResult<()> {
        run(py, || self.0.return_to(mark.0))
    }

    fn push_limits(&self, limits: ShownLimits) {
        self.0.push_limits(read_limits(limits));
    }

    fn pop_limits(&self) {
        self.0.pop_limits();
    }

    fn run_callouts(&self, py: Python<'_>) -> PyResult<Vec<ShownCallout>> {
        let done = run(py, || self.0.run_callouts())?;
        let shown = done.into_iter();
        Ok(shown
            .map(|c| (c.id, c.service, c.function, c.error))
            .collect())
    }

    fn drop_callout(&self, py: Python<'_>, id: i64) -> PyResult<()> {
        run(py, || self.0.drop_callout(id))
    }

    fn flush(&self, py: Python<'_>) -> PyResult<()> {
        run(py, || self.0.flush())
    }

    fn schemas(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        run(py, || self.0.schemas())
    }

    fn create_schema(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        run(py, || self.0.create_schema(name))
    }

    fn drop_schema(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        run(py, || self.0.drop_schema(name))
    }

    fn classes(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        run(py, || self.0.classes())
    }

    fn create_class(
        &self,
        py: Python<'_>,
        name: &str,
        wasm: &Bound<'_, PyAny>,
        replace: bool,
    ) -> PyResult<()> {
        let wasm = wasm_of("class", wasm)?;
        run(py, || self.0.create_class(name, wasm, replace))
    }

    fn drop_class(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        run(py, || self.0.drop_class(name))
    }

    fn class_wit(&self, py: Python<'_>, names: Vec<String>) -> PyResult<String> {
        run(py, || self.0.class_wit(&names))
    }

    fn tables(&self, py: Python<'_>, schema: &str) -> PyResult<Vec<String>> {
        run(py, || self.0.tables(schema))
    }

    fn table_id(&self, py: Python<'_>, name: &str) -> PyResult<u32> {
        run(py, || Ok(self.0.table(name)?.id))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_table(
        &self,
        py: Python<'_>,
        name: String,
        columns: Vec<GivenColumn>,
        primary_key: &Bound<'_, PyAny>,
        foreign_keys: Vec<GivenForeignKey>,
        indexes: Vec<GivenIndex>,
        ttl: Option<(String, i128)>,
    ) -> PyResult<u32> {
        let columns = columns.into_iter().map(|column| column.read(py));
        let foreign_keys = foreign_keys.into_iter().map(GivenForeignKey::read);
        let new = NewTable {
            name,
            columns: columns.collect::<PyResult<_>>()?,
            primary_key: names_of("primary_key", primary_key)?,
            foreign_keys: foreign_keys.collect::<PyResult<_>>()?,
            indexes: indexes.into_iter().map(Index::from).collect(),
            ttl: ttl.map(ttl_of),
        };
        run(py, || Ok(self.0.create_table(&new)?.id))
    }

    fn drop_table(&self, py: Python<'_>, name: &str) -> PyResult<()> {
        run(py, || self.0.drop_table(name))
    }

    fn rename_table(&self, py: Python<'_>, old: &str, new: &str) -> PyResult<()> {
        run(py, || self.0.rename_table(old, new))
    }

    fn alter_table(
        &self,
        py: Python<'_>,
        name: &str,
        changes: Vec<(String, Bound<'_, PyAny>)>,
    ) -> PyResult<()> {
        let changes = changes.into_iter().map(|(kind, given)| {
            Ok(match &kind[..] {
                "add" => Change::Add(given.extract::<GivenColumn>()?.read(py)?),
                "drop" => Change::Drop(given.extract()?),
                "rename" => {
                    let (old, new) = given.extract()?;
                    Change::Rename { old, new }
                }
                _ => {
                    let (name, nullable) = given.extract()?;
                    Change::SetNullable { name, nullable }
                }
            })
        });
        let changes = changes.collect::<PyResult<Vec<_>>>()?;
        run(py, || self.0.alter_table(name, &changes))
    }

    fn add_foreign_key(&self, py: Python<'_>, table: &str, key: GivenForeignKey) -> PyResult<()> {
        let key = key.read()?;
        run(py, || self.0.add_foreign_key(table, &key))
    }

    fn drop_foreign_key(&self, py: Python<'_>, table: &str, name: &str) -> PyResult<()> {
        run(py, || self.0.drop_foreign_key(table, name))
    }

    fn create_index(&self, py: Python<'_>, table: &str, index: GivenIndex) -> PyResult<()> {
        let index = Index::from(index);
        run(py, || self.0.create_index(table, &index))
    }

    fn drop_index(&self, py: Python<'_>, table: &str, name: &str) -> PyResult<()> {
        run(py, || self.0.drop_index(table, name))
    }

    #[allow(clippy::too_many_arguments)]
    fn create_trigger(
        &self,
        py: Python<'_>,
        table: &str,
        name: String,
        wasm: &Bound<'_, PyAny>,
        events: &Bound<'_, PyAny>,
        timing: String,
        update_of: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let new = NewTrigger {
            name,
            wasm: wasm_of("trigger", wasm)?,
            events: names_of("events", events)?,
            timing,
            update_of: names_of("update_of", update_of)?,
        };
        run(py, || self.0.create_trigger(table, &new))
    }

    fn drop_trigger(&self, py: Python<'_>, table: &str, name: &str) -> PyResult<()> {
        run(py, || self.0.drop_trigger(table, name))
    }

    fn set_ttl(&self, py: Python<'_>, table: &str, column: String, after: i128) -> PyResult<()> {
        let ttl = ttl_of((column, after));
        run(py, || self.0.set_ttl(table, &ttl))
    }

    fn drop_ttl(&self, py: Python<'_>, table: &str) -> PyResult<()> {
        run(py, || self.0.drop_ttl(table))
    }

    fn name(&self, py: Python<'_>, table: u32) -> PyResult<String> {
        self.about(py, table, |_, state| Ok(state.full_name.clone()))
    }

    fn schema(&self, py: Python<'_>, table: u32) -> PyResult<Schema> {
        self.about(py, table, |_, state| Ok(Schema(state.schema().clone())))
    }

    #[allow(clippy::type_complexity)]
    fn indexes(
        &self,
        py: Python<'_>,
        table: u32,
    ) -> PyResult<Vec<(String, Vec<String>, bool, bool)>> {
        self.about(py, table, |_, state| {
            let indexes = state.indexes.iter().map(|index| {
                let columns = index.indexed.iter().map(|c| c.name().to_string());
                let columns = columns.collect();
                (index.name.clone(), columns, index.unique, index.text)
            });
            Ok(indexes.collect())
        })
    }

    #[allow(clippy::type_complexity)]
    fn foreign_keys(
        &self,
        py: Python<'_>,
        table: u32,
    ) -> PyResult<Vec<(String, Vec<String>, String, Vec<String>, &'static str)>> {
        self.about(py, table, |world, state| {
            let keys = state.table.foreign_keys.iter().map(|key| {
                let parent = world.state(key.table)?;
                let references = parent.key_columns.iter().map(|c| c.name().to_string());
                Ok((
                    key.name.clone(),
                    state.schema().names(&key.fields),
                    parent.full_name.clone(),
                    references.collect(),
                    key.on_delete.text(),
                ))
            });
            keys.collect()
        })
    }

    fn defaults<'py>(&self, py: Python<'py>, table: u32) -> PyResult<Bound<'py, PyDict>> {
        let found = self.about(py, table, |_, state| {
            let table = &state.table;
            let columns = state.schema().columns.iter();
            let found = columns.filter_map(|column| {
                let value = table.defaults.get(&column.field.id)?;
                Some((column.name().to_string(), column.shown(value.clone())))
            });
            Ok(found.collect::<Vec<_>>())
        })?;
        let made = PyDict::new(py);
        for (name, value) in found {
            made.set_item(name, to_python(py, &value)?)?;
        }
        Ok(made)
    }

    fn triggers(&self, py: Python<'_>, table: u32) -> PyResult<Vec<ShownTrigger>> {
        self.about(py, table, |world, state| {
            let triggers = state.table.triggers.iter().map(|trigger| {
                let inserts = trigger.inserts.iter().map(|insert| {
                    let target = world.catalog.table(insert.table)?;
                    Ok(world.catalog.full_name(target))
                });
                let events = EVENTS.iter().filter(|e| trigger.events.contains(e));
                Ok((
                    trigger.name.clone(),
                    events.map(|event| event.text()).collect(),
                    trigger.timing.text(),
                    state.schema().names(&trigger.update_of),
                    inserts.collect::<Outcome<_>>()?,
                    trigger.classes.clone(),
                ))
            });
            triggers.collect()
        })
    }

    fn ttl(&self, py: Python<'_>, table: u32) -> PyResult<Option<(String, i64)>> {
        self.about(py, table, |_, state| {
            let found = state.table.ttl.and_then(|ttl| {
                let column = state.schema().column(ttl.field)?;
                Some((column.name().to_string(), ttl.microseconds))
            });
            Ok(found)
        })
    }

    fn auto_columns(&self, py: Python<'_>, table: u32) -> PyResult<Vec<String>> {
        self.about(py, table, |_, state| {
            let ids: Vec<_> = state.table.sequences.iter().copied().collect();
            Ok(state.schema().names(&ids))
        })
    }

    fn trigger_wit(
        &self,
        py: Python<'_>,
        table: u32,
        inserts: &Bound<'_, PyAny>,
        classes: &Bound<'_, PyAny>,
        services: &Bound<'_, PyAny>,
        hidden: &Bound<'_, PyAny>,
    ) -> PyResult<String> {
        let inserts = names_of("inserts", inserts)?;
        let classes = names_of("classes", classes)?;
        let services = names_of("services", services)?;
        let hidden = names_of("hidden", hidden)?;
        run(py, || {
            self.table(table)
                .wit(&inserts, &classes, &services, &hidden)
        })
    }

    fn estimated_rows(&self, py: Python<'_>, table: u32) -> PyResult<u64> {
        run(py, || self.table(table).estimated_rows())
    }

    fn get<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        key: Py<PyAny>,
        columns: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let columns = columns_of(columns)?;
        let (names, row) = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let state = table.state()?;
                let key = Python::attach(|py| read_key(&state, key.bind(py)))??;
                let names = checked_columns(&state, columns)?;
                let row = table.get(&key, &names)?;
                Ok((names, row))
            })
        })?;
        let names: Vec<_> = names
            .iter()
            .map(|n| PyString::new(py, n).unbind())
            .collect();
        row.map(|row| shown_row(py, &names, &row)).transpose()
    }

    #[allow(clippy::too_many_arguments)]
    fn scan<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        range: Option<GivenRange>,
        columns: Option<&Bound<'py, PyAny>>,
        reverse: bool,
        index: Option<String>,
        like: Option<&Bound<'py, PyAny>>,
        ilike: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Rows> {
        let columns = columns_of(columns)?;
        let (like, ilike) = (likes_of("like", like)?, likes_of("ilike", ilike)?);
        let (names, rows) = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let state = table.state()?;
                let names = checked_columns(&state, columns)?;
                let like = patterns(&state, "like", &like)?;
                let ilike = patterns(&state, "ilike", &ilike)?;
                let range = match &range {
                    None => None,
                    Some(range) => {
                        let bounded = match &index {
                            None => &state.key_columns,
                            Some(name) => &state.index(name)?.fields,
                        };
                        Some(attached(|py| range.read(py, bounded))?)
                    }
                };
                let request = Request {
                    range,
                    columns: names.clone(),
                    reverse,
                    index,
                    like,
                    ilike,
                    ..Request::default()
                };
                Ok((names, table.scan(request)?))
            })
        })?;
        Ok(Rows::new(py, rows, &names))
    }

    fn search<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        index: &str,
        text: &str,
        columns: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Rows> {
        let columns = columns_of(columns)?;
        let (names, rows) = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let names = checked_columns(&*table.state()?, columns)?;
                let rows = table.search(index, text, &names)?;
                Ok((names, rows))
            })
        })?;
        Ok(Rows::new(py, rows, &names))
    }

    fn parent<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        row: Py<PyAny>,
        foreign_key: &str,
        columns: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Option<Bound<'py, PyDict>>> {
        let columns = columns_of(columns)?;
        let (names, found) = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                let state = table.state()?;
                let definition = state.table.foreign_key(foreign_key)?;
                let parent = self.table(definition.table).state()?;
                let names = checked_columns(&parent, columns)?;
                let fields = state.schema().names(&definition.fields);
                let read =
                    |py: Python<'_>| named_values(&fields, &parent.key_columns, row.bind(py));
                let reference = attached(read)?;
                let found = table.parent(&reference, foreign_key, &names)?;
                Ok((names, found))
            })
        })?;
        let names: Vec<_> = names
            .iter()
            .map(|n| PyString::new(py, n).unbind())
            .collect();
        found.map(|row| shown_row(py, &names, &row)).transpose()
    }

    #[allow(clippy::too_many_arguments)]
    fn children<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        row: Py<PyAny>,
        child: &str,
        foreign_key: &str,
        columns: Option<&Bound<'py, PyAny>>,
        reverse: bool,
        index: Option<String>,
    ) -> PyResult<Rows> {
        let columns = columns_of(columns)?;
        let (names, rows) = run(py, || {
            self.0.exclusive(|| {
                let (parent, child) = (self.table(table), self.0.table(child)?);
                let (state, other) = (parent.state()?, child.state()?);
                let mut key = Vec::new();
                if other.table.foreign_key(foreign_key)?.table == table {
                    let fields = state.schema().names(&state.schema().primary_key);
                    let columns = &state.key_columns;
                    key = attached(|py| named_values(&fields, columns, row.bind(py)))?;
                }
                let names = checked_columns(&other, columns)?;
                let request = Request {
                    columns: names.clone(),
                    reverse,
                    index,
                    ..Request::default()
                };
                let rows = parent.children(&key, &child, foreign_key, request)?;
                Ok((names, rows))
            })
        })?;
        Ok(Rows::new(py, rows, &names))
    }

    #[pyo3(signature = (table, rows, replace, read = None))]
    fn put(
        &self,
        py: Python<'_>,
        table: u32,
        rows: &Bound<'_, PyAny>,
        replace: bool,
        read: Option<Py<PyAny>>,
    ) -> PyResult<Py<PyAny>> {
        let rows = collected(rows)?;
        run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                table.check_writable()?;
                let given = read_rows(&*table.state()?, &rows)?;
                table.put_and_read(given, replace, |keys| {
                    let keys = listed(keys)?;
                    Python::attach(|py| {
                        let keys = show_keys(py, &keys).and_then(|k| k.into_pyobject(py));
                        let made = keys.and_then(|keys| match &read {
                            Some(read) => read.call1(py, (keys,)),
                            None => Ok(keys.into_any().unbind()),
                        });
                        made.map_err(|e| thrown(py, e))
                    })
                })
            })
        })
    }

    fn put_each<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        rows: &Bound<'py, PyAny>,
        replace: bool,
    ) -> PyResult<Vec<ShownSaved<'py>>> {
        let rows = collected(rows)?;
        let saved = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                table.check_writable()?;
                table.put_each(read_rows(&*table.state()?, &rows)?, replace)
            })
        })?;
        show_saved(py, &saved)
    }

    fn update<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        keys: Objects,
        rows: Objects,
    ) -> PyResult<Vec<Bound<'py, PyTuple>>> {
        let keys = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                table.check_writable()?;
                let state = table.state()?;
                let changes = read_keys(&state, &keys)?.into_iter();
                table.update(changes.zip(read_rows(&state, &rows)?).collect())
            })
        })?;
        show_keys(py, &keys)
    }

    fn update_each<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        keys: Objects,
        rows: Objects,
    ) -> PyResult<Vec<ShownSaved<'py>>> {
        let saved = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                table.check_writable()?;
                let state = table.state()?;
                let changes = read_keys(&state, &keys)?.into_iter();
                table.update_each(changes.zip(read_rows(&state, &rows)?).collect())
            })
        })?;
        show_saved(py, &saved)
    }

    fn delete(&self, py: Python<'_>, table: u32, keys: &Bound<'_, PyAny>) -> PyResult<usize> {
        let keys = collected(keys)?;
        run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                table.check_writable()?;
                table.delete(read_keys(&*table.state()?, &keys)?)
            })
        })
    }

    fn delete_each<'py>(
        &self,
        py: Python<'py>,
        table: u32,
        keys: &Bound<'py, PyAny>,
    ) -> PyResult<Vec<ShownSaved<'py>>> {
        let keys = collected(keys)?;
        let saved = run(py, || {
            self.0.exclusive(|| {
                let table = self.table(table);
                table.check_writable()?;
                table.delete_each(read_keys(&*table.state()?, &keys)?)
            })
        })?;
        show_saved(py, &saved)
    }

    #[pyo3(signature = (statement, parameters, plan_number = None))]
    fn execute(
        &self,
        py: Python<'_>,
        statement: &Statement,
        parameters: &Bound<'_, PyAny>,
        plan_number: Option<usize>,
    ) -> PyResult<ShownDone> {
        let parameters = read_parameters(parameters, statement.parameters)?;
        let done = run(py, || {
            self.0.exclusive(|| {
                let choose = |query: &_| match plan_number {
                    None => plan(query),
                    Some(i) => plans(query)?.into_iter().nth(i).ok_or(Failure::Index(i)),
                };
                let Statement { sql, statement, .. } = statement;
                executor::execute(&self.0, sql, statement, &parameters, &choose)
            })
        })?;
        show_done(py, &done)
    }

    fn execute_many(
        &self,
        py: Python<'_>,
        statement: &Statement,
        parameters: Vec<Bound<'_, PyAny>>,
        all_or_none: bool,
    ) -> PyResult<Vec<ShownDone>> {
        let given = parameters.iter();
        let given = given.map(|row| read_parameters(row, statement.parameters));
        let given = given.collect::<PyResult<Vec<_>>>()?;
        let done = run(py, || {
            self.0.exclusive(|| {
                let Statement { sql, statement, .. } = statement;
                executor::execute_many(&self.0, sql, statement, &given, all_or_none)
            })
        })?;
        done.iter().map(|done| show_done(py, done)).collect()
    }
}
