use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use wasmtime::component::{Component, Func, Linker, Val};
use wasmtime::{Engine, ResourceLimiter, Store, StoreContextMut};

use super::check::{loaded, matched_services, summary};
use super::wit::label;
use super::{
    Argument, Caller, ClassDef, DATABASE, Event, ServiceDef, Shape, Target, Timing, repr,
    text_kind, versioned,
};
use crate::catalog::Column;
use crate::errors::Failure;
use crate::moment::{self, Read};
use crate::sql::expression::{Datum, Kind, read_moment};
use crate::value::{TIMESTAMPS, Type, Value};
use crate::{Result, invalid};

pub type Change = (Option<Vec<Datum>>, Option<Vec<Datum>>);

pub struct Output {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Datum>>,
    pub count: u64,
}

pub enum HostError {
    Statement(String),
    Stopped(Failure),
}

pub type Hosted<T> = std::result::Result<T, HostError>;

pub trait Host: Send + Sync {
    fn execute(&self, sql: &str, parameters: Vec<Vec<Datum>>, many: bool) -> Hosted<Output>;
    fn insert(&self, table: u32, fields: &[u64], rows: Vec<Vec<Datum>>) -> Hosted<()>;
}

pub struct Inserting {
    pub table: u32,
    pub module: String,
    pub columns: Vec<Column>,
}

impl Inserting {
    pub fn new(target: &Target, fields: &[u64]) -> Self {
        let find = |id: &u64| target.columns.iter().find(|c| c.field.id == *id);
        Inserting {
            table: target.id,
            module: target.module(),
            columns: fields.iter().filter_map(find).cloned().collect(),
        }
    }
}

pub struct Call<'a> {
    pub wasm: &'a Arc<[u8]>,
    pub table: &'a str,
    pub event: Event,
    pub timing: Timing,
    pub columns: &'a [Column],
    pub changes: &'a [Change],
    pub classes: &'a [ClassDef],
    pub services: &'a [Arc<ServiceDef>],
    pub caller: Arc<dyn Caller>,
    pub budget: &'a Arc<Budget>,
    pub host: Option<(Arc<dyn Host>, Vec<Inserting>)>,
}

pub enum Stopped {
    Rejected(Vec<(Option<usize>, String)>),
    Failed(Failure),
}

impl From<wasmtime::Error> for Stopped {
    fn from(e: wasmtime::Error) -> Self {
        Stopped::Failed(Failure::Value(summary(&e)))
    }
}

impl From<crate::Error> for Stopped {
    fn from(e: crate::Error) -> Self {
        Stopped::Failed(e.into())
    }
}

const TABLE_ELEMENT: usize = 16;

pub struct Budget {
    fuel: AtomicU64,
    memory: AtomicUsize,
}

impl Budget {
    pub fn new(fuel: u64, memory: usize) -> Self {
        Budget {
            fuel: AtomicU64::new(fuel),
            memory: AtomicUsize::new(memory),
        }
    }

    pub fn add_fuel(&self, more: u64, rows: usize) {
        let more = more.saturating_mul(rows as u64);
        self.set_fuel(self.fuel().saturating_add(more));
    }

    fn fuel(&self) -> u64 {
        self.fuel.load(Ordering::Relaxed)
    }

    fn set_fuel(&self, fuel: u64) {
        self.fuel.store(fuel, Ordering::Relaxed);
    }
}

struct Memory {
    budget: Arc<Budget>,
    used: usize,
}

impl Memory {
    fn take(&mut self, bytes: usize) -> bool {
        let free = self.budget.memory.load(Ordering::Relaxed);
        let Some(left) = free.checked_sub(bytes) else {
            return false;
        };
        self.budget.memory.store(left, Ordering::Relaxed);
        self.used += bytes;
        true
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        self.budget.memory.fetch_add(self.used, Ordering::Relaxed);
    }
}

impl ResourceLimiter for Memory {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(self.take(desired.saturating_sub(current)))
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let more = desired.saturating_sub(current);
        Ok(self.take(more.saturating_mul(TABLE_ELEMENT)))
    }
}

struct State {
    memory: Memory,
    stopped: Option<Failure>,
}

fn record<const N: usize>(fields: [(&str, Val); N]) -> Val {
    Val::Record(fields.map(|(name, value)| (name.into(), value)).into())
}

fn option(value: Option<Val>) -> Val {
    Val::Option(value.map(Box::new))
}

pub fn plain_text(value: &Value) -> Option<String> {
    Some(match value {
        Value::Decimal(number) => number.plain(),
        Value::Date(days) => moment::date_text(*days),
        Value::Time(time) => moment::time_text(*time),
        Value::Timestamp(at) => moment::iso_text(*at),
        _ => return None,
    })
}

fn bytes(bytes: &[u8]) -> Val {
    Val::List(bytes.iter().copied().map(Val::U8).collect())
}

fn lower_type(ty: Type, value: &Datum) -> Option<Val> {
    match (ty, value) {
        (_, Value::Null) => None,
        (Type::Int { bytes, signed }, Value::Int(value)) => Some(match (bytes, signed) {
            (1, true) => Val::S8(*value as i8),
            (1, false) => Val::U8(*value as u8),
            (2, true) => Val::S16(*value as i16),
            (2, false) => Val::U16(*value as u16),
            (4, true) => Val::S32(*value as i32),
            (4, false) => Val::U32(*value as u32),
            (_, true) => Val::S64(*value as i64),
            (_, false) => Val::U64(*value as u64),
        }),
        (Type::Float32, Value::Float(value)) => Some(Val::Float32(*value as f32)),
        (_, Value::Float(value)) => Some(Val::Float64(*value)),
        (_, Value::Bool(value)) => Some(Val::Bool(*value)),
        (_, Value::String(text)) => Some(Val::String(text.to_string())),
        (_, Value::Bytes(data)) => Some(bytes(data)),
        (_, value) => plain_text(value).map(Val::String),
    }
}

fn lower_optional(made: Option<Val>, nullable: bool) -> Val {
    if nullable {
        option(made)
    } else {
        made.unwrap_or(Val::Bool(false))
    }
}

fn lower(column: &Column, value: &Datum) -> Val {
    lower_optional(lower_type(column.field.ty, value), column.field.nullable)
}

fn lower_argument(shape: &Shape, argument: &Argument) -> Val {
    let one = |value: &Datum| {
        let made = lower_type(shape.ty, value).map(|made| match text_kind(shape.ty) {
            Some(kind) => record([(kind, made)]),
            None => made,
        });
        lower_optional(made, shape.nullable)
    };
    match argument {
        Argument::One(value) => one(value),
        Argument::Many(values) => Val::List(values.iter().map(one).collect()),
    }
}

fn lift_shared(shape: &Shape, value: Val) -> Result<Datum> {
    match (value, text_kind(shape.ty)) {
        (Val::Option(value), _) => match value {
            Some(value) => lift_shared(shape, *value),
            None => Ok(Value::Null),
        },
        (Val::Record(fields), Some(kind)) => match fields.into_iter().next() {
            Some((_, Val::String(text))) => parse(kind, &text),
            _ => Ok(Value::Null),
        },
        (value, _) => Ok(lift(value)),
    }
}

fn lift_argument(shape: &Shape, value: Val) -> Result<Argument> {
    match value {
        Val::List(values) if shape.list => {
            let values = values.into_iter().map(|value| lift_shared(shape, value));
            Ok(Argument::Many(values.collect::<Result<_>>()?))
        }
        value => Ok(Argument::One(lift_shared(shape, value)?)),
    }
}

fn lower_row(columns: &[Column], row: Option<&Vec<Datum>>) -> Val {
    let row = row.map(|row| {
        let fields = columns.iter().zip(row);
        let fields = fields.map(|(c, value)| (label('c', c.name()), lower(c, value)));
        Val::Record(fields.collect())
    });
    option(row)
}

fn read_bytes(values: Vec<Val>) -> Vec<u8> {
    let byte = |value| match value {
        Val::U8(byte) => byte,
        _ => 0,
    };
    values.into_iter().map(byte).collect()
}

fn lift(value: Val) -> Datum {
    match value {
        Val::Bool(value) => Value::Bool(value),
        Val::S8(value) => Value::Int(value.into()),
        Val::U8(value) => Value::Int(value.into()),
        Val::S16(value) => Value::Int(value.into()),
        Val::U16(value) => Value::Int(value.into()),
        Val::S32(value) => Value::Int(value.into()),
        Val::U32(value) => Value::Int(value.into()),
        Val::S64(value) => Value::Int(value.into()),
        Val::U64(value) => Value::Int(value.into()),
        Val::Float32(value) => Value::Float(value.into()),
        Val::Float64(value) => Value::Float(value),
        Val::String(text) => Value::String(Cow::Owned(text)),
        Val::List(values) => Value::Bytes(Cow::Owned(read_bytes(values))),
        Val::Option(Some(value)) => lift(*value),
        _ => Value::Null,
    }
}

pub fn parse(kind: &str, text: &str) -> Result<Datum> {
    let wrong = || invalid(format!("not a {kind}: {}", repr(text)));
    match kind {
        "decimal" => match text.parse() {
            Ok(number) => Ok(Value::Decimal(number)),
            Err(()) => wrong(),
        },
        "date" => moment::read_date(text).map_or_else(wrong, |days| Ok(Value::Date(days))),
        "time" => match moment::read_time(text) {
            Some((time, false)) => Ok(Value::Time(time)),
            Some((_, true)) => read_moment(text, Kind::Time),
            None => wrong(),
        },
        _ => match moment::read_timestamp(text) {
            Some(Read::Aware(at)) if TIMESTAMPS.contains(&at) => Ok(Value::Timestamp(at)),
            Some(_) => read_moment(text, Kind::Timestamp),
            None => wrong(),
        },
    }
}

fn lift_rows(columns: &[Column], rows: Val) -> Result<Vec<Vec<Datum>>> {
    let Val::List(rows) = rows else {
        return Ok(Vec::new());
    };
    let read = |row| {
        let Val::Record(fields) = row else {
            return Ok(Vec::new());
        };
        let values = columns.iter().zip(fields).map(|(column, (_, value))| {
            let name = column.name();
            match (lift(value), text_kind(column.field.ty)) {
                (Value::String(text), Some(kind)) => match parse(kind, &text) {
                    Ok(value) => Ok(value),
                    Err(e) => {
                        let shown = e.to_string();
                        let shown = if shown.starts_with("not a ") {
                            format!("{name} is {shown}")
                        } else {
                            format!("{name}: {shown}")
                        };
                        invalid(shown)
                    }
                },
                (value, _) => Ok(value),
            }
        });
        values.collect()
    };
    rows.into_iter().map(read).collect()
}

fn read_parameter(value: Val) -> Result<Datum> {
    let Val::Variant(kind, payload) = value else {
        return Ok(Value::Null);
    };
    let value = payload.map_or(Value::Null, |payload| lift(*payload));
    match (&kind[..], value) {
        (kind @ ("decimal" | "date" | "time" | "timestamp"), Value::String(text)) => {
            parse(kind, &text)
        }
        (_, value) => Ok(value),
    }
}

fn read_parameters(value: Val) -> Hosted<Vec<Datum>> {
    let Val::List(values) = value else {
        return Ok(Vec::new());
    };
    let read = values.into_iter().map(read_parameter);
    let read: Result<_> = read.collect();
    read.map_err(|e| HostError::Statement(format!("Invalid parameter: {e}")))
}

fn lower_value(value: &Datum) -> Hosted<Val> {
    let made = |kind: &str, value| Ok(Val::Variant(kind.into(), Some(Box::new(value))));
    let text = |kind| made(kind, Val::String(plain_text(value).unwrap_or_default()));
    match value {
        Value::Null => Ok(Val::Variant("null".into(), None)),
        Value::Bool(value) => made("boolean", Val::Bool(*value)),
        Value::Int(value) => {
            if let Ok(value) = i64::try_from(*value) {
                made("signed", Val::S64(value))
            } else if let Ok(value) = u64::try_from(*value) {
                made("unsigned", Val::U64(value))
            } else {
                let message = format!("A trigger cannot receive this value: {value}");
                Err(HostError::Statement(message))
            }
        }
        Value::Float(value) => made("float", Val::Float64(*value)),
        Value::String(text) => made("text", Val::String(text.to_string())),
        Value::Bytes(data) => made("bytes", bytes(data)),
        Value::Decimal(_) => text("decimal"),
        Value::Date(_) => text("date"),
        Value::Time(_) => text("time"),
        Value::Timestamp(_) => text("timestamp"),
    }
}

fn lower_output(output: &Output) -> Hosted<Val> {
    let columns = output.columns.iter().cloned().map(Val::String).collect();
    let rows = output.rows.iter().map(|row| {
        let values = row.iter().map(lower_value);
        values.collect::<Hosted<Vec<_>>>().map(Val::List)
    });
    Ok(record([
        ("columns", Val::List(columns)),
        ("rows", Val::List(rows.collect::<Hosted<_>>()?)),
        ("count", Val::U64(output.count)),
    ]))
}

fn text_of(value: &Val) -> &str {
    match value {
        Val::String(text) => text,
        _ => "",
    }
}

fn add_hosted(
    linker: &mut Linker<State>,
    module: &str,
    name: &str,
    call: impl Fn(&[Val]) -> Hosted<Option<Val>> + Send + Sync + 'static,
) -> wasmtime::Result<()> {
    let answer =
        move |mut store: StoreContextMut<'_, State>, given: &[Val], results: &mut [Val]| {
            let budget = store.data().memory.budget.clone();
            budget.set_fuel(store.get_fuel()?);
            let called = call(given);
            store.set_fuel(budget.fuel())?;
            let made = match called {
                Ok(value) => Ok(value.map(Box::new)),
                Err(HostError::Statement(message)) => Err(Some(Box::new(Val::String(message)))),
                Err(HostError::Stopped(e)) => {
                    store.data_mut().stopped = Some(e);
                    wasmtime::bail!("stopped");
                }
            };
            results[0] = Val::Result(made);
            Ok(())
        };
    let mut instance = linker.instance(module)?;
    instance.func_new(name, move |store, _, given, results| {
        answer(store, given, results)
    })
}

fn add_host(
    linker: &mut Linker<State>,
    host: &Arc<dyn Host>,
    inserts: Vec<Inserting>,
) -> wasmtime::Result<()> {
    let one = host.clone();
    add_hosted(linker, DATABASE, "execute", move |given| {
        let parameters = read_parameters(given[1].clone())?;
        let output = one.execute(text_of(&given[0]), vec![parameters], false)?;
        lower_output(&output).map(Some)
    })?;
    let many = host.clone();
    add_hosted(linker, DATABASE, "execute-many", move |given| {
        let Val::List(rows) = &given[1] else {
            return Ok(None);
        };
        let rows = rows.iter().cloned().map(read_parameters);
        let rows = rows.collect::<Hosted<Vec<_>>>()?;
        let output = many.execute(text_of(&given[0]), rows, true)?;
        Ok(Some(Val::U64(output.count)))
    })?;
    for insert in inserts {
        let host = host.clone();
        let fields: Vec<_> = insert.columns.iter().map(|c| c.field.id).collect();
        add_hosted(linker, &insert.module, "insert", move |given| {
            let rows = lift_rows(&insert.columns, given[0].clone());
            let rows = rows.map_err(|e| HostError::Statement(e.to_string()))?;
            host.insert(insert.table, &fields, rows).map(|()| None)
        })?;
    }
    Ok(())
}

fn add_service(
    linker: &mut Linker<State>,
    service: &Arc<ServiceDef>,
    caller: &Arc<dyn Caller>,
) -> wasmtime::Result<()> {
    let module = versioned(&service.interface());
    for at in 0..service.functions.len() {
        let (service, caller) = (service.clone(), caller.clone());
        let label = service.functions[at].label();
        add_hosted(linker, &module, &label, move |given| {
            let function = &service.functions[at];
            let read = function
                .parameters
                .iter()
                .zip(given)
                .map(|(parameter, value)| {
                    let (name, shape) = parameter;
                    let value = lift_argument(shape, value.clone());
                    value.map_err(|e| HostError::Statement(format!("{name}: {e}")))
                });
            let returned = caller.call(&service, function, read.collect::<Hosted<_>>()?)?;
            let shapes = function.result.as_ref().zip(returned);
            Ok(shapes.map(|(shape, value)| lower_argument(shape, &value)))
        })?;
    }
    Ok(())
}

fn add_class(
    linker: &mut Linker<State>,
    store: &mut Store<State>,
    class: &ClassDef,
) -> std::result::Result<(), Stopped> {
    let (_, component) = loaded(&class.wasm)?;
    let instance = linker
        .instantiate(&mut *store, &component)
        .map_err(|e| Failure::Value(format!("{}: {}", class.name, summary(&e))))
        .map_err(Stopped::Failed)?;
    let name = versioned(&class.interface());
    let exported = instance.get_export_index(&mut *store, None, &name);
    let mut target = linker.instance(&name)?;
    for (function, _) in class.functions()? {
        let index = instance.get_export_index(&mut *store, exported.as_ref(), &function);
        let found = index.and_then(|index| instance.get_func(&mut *store, index));
        let shown = format!("{}.{function}", class.name);
        let Some(found) = found else {
            let message = format!("{} has no function {function}", class.name);
            return Err(Stopped::Failed(Failure::Value(message)));
        };
        target.func_new(&function, move |store, _, given, results| {
            forward(store, &found, &shown, given, results)
        })?;
    }
    Ok(())
}

fn forward(
    mut store: StoreContextMut<'_, State>,
    function: &Func,
    shown: &str,
    given: &[Val],
    results: &mut [Val],
) -> wasmtime::Result<()> {
    let done = function.call(&mut store, given, results);
    if let Err(e) = &done {
        let stopped = &mut store.data_mut().stopped;
        if stopped.is_none() {
            *stopped = Some(Failure::Value(format!("{shown}: {}", summary(e))));
        }
    }
    done
}

fn rejected(records: Val, count: usize) -> Stopped {
    let Val::List(records) = records else {
        return Stopped::Rejected(Vec::new());
    };
    if records.is_empty() {
        let message = "The trigger failed without an error message";
        return Stopped::Failed(Failure::Value(message.into()));
    }
    let read = |found: Val| {
        let Val::Record(fields) = found else {
            return (None, String::new());
        };
        let (mut change, mut message) = (None, String::new());
        for (name, value) in fields {
            match (&name[..], value) {
                ("change", Val::Option(Some(value))) => {
                    if let Val::U32(value) = *value {
                        change = Some(value as usize).filter(|change| *change < count);
                    }
                }
                ("message", Val::String(text)) => message = text,
                _ => {}
            }
        }
        (change, message)
    };
    Stopped::Rejected(records.into_iter().map(read).collect())
}

fn started(engine: &Engine, budget: &Arc<Budget>) -> wasmtime::Result<Store<State>> {
    let memory = Memory {
        budget: budget.clone(),
        used: 0,
    };
    let mut store = Store::new(
        engine,
        State {
            memory,
            stopped: None,
        },
    );
    store.set_fuel(budget.fuel())?;
    store.limiter(|state| &mut state.memory);
    Ok(store)
}

pub fn run(call: Call<'_>) -> std::result::Result<Vec<Vec<Datum>>, Stopped> {
    let (engine, component): (Engine, Component) = loaded(call.wasm)?;
    let mut store = started(&engine, call.budget)?;
    let budget = call.budget.clone();
    let done = run_in(&mut store, &engine, &component, call);
    budget.set_fuel(store.get_fuel()?);
    done
}

fn run_in(
    mut store: &mut Store<State>,
    engine: &Engine,
    component: &Component,
    call: Call<'_>,
) -> std::result::Result<Vec<Vec<Datum>>, Stopped> {
    let (columns, count) = (call.columns, call.changes.len());
    let mut linker = Linker::new(engine);
    let hosted = call.host.is_some();
    if let Some((host, inserts)) = call.host {
        add_host(&mut linker, &host, inserts)?;
    }
    for service in matched_services(call.wasm, call.timing, call.services)? {
        add_service(&mut linker, &service, &call.caller)?;
    }
    for class in call.classes {
        add_class(&mut linker, store, class)?;
    }
    let instance = linker.instantiate(&mut store, component)?;
    let changes = call.changes.iter().map(|(old, new)| {
        record([
            ("old", lower_row(columns, old.as_ref())),
            ("new", lower_row(columns, new.as_ref())),
        ])
    });
    let batch = record([
        ("table", Val::String(call.table.into())),
        ("event", Val::Enum(call.event.text().into())),
        ("changes", Val::List(changes.collect())),
    ]);
    let Some(found) = instance.get_func(&mut store, "run") else {
        let message = "The function run is missing";
        return Err(Stopped::Failed(Failure::Value(message.into())));
    };
    let mut results = [Val::Bool(false)];
    if let Err(e) = found.call(&mut store, &[batch], &mut results) {
        return Err(match store.data_mut().stopped.take() {
            Some(stopped) => Stopped::Failed(stopped),
            None => e.into(),
        });
    }
    let [Val::Result(returned)] = results else {
        return Ok(Vec::new());
    };
    let returned = match returned {
        Err(records) => return Err(rejected(records.map_or(Val::Bool(false), |r| *r), count)),
        Ok(_) if hosted => return Ok(Vec::new()),
        Ok(rows) => rows.map_or(Val::Bool(false), |rows| *rows),
    };
    let rows = lift_rows(columns, returned)?;
    let expected = call.changes.iter().filter(|(_, new)| new.is_some()).count();
    if rows.len() != expected {
        let message = format!("{} rows returned instead of {expected}", rows.len());
        return Err(Stopped::Failed(Failure::Value(message)));
    }
    Ok(rows)
}
