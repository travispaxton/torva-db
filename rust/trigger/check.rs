use std::fmt;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use wasmtime::component::Component;
use wasmtime::component::types::{ComponentFunc, ComponentItem, Record, Type as Wit};
use wasmtime::{Config, Engine, OptLevel};

use super::wit::{distinct_targets, escaped, type_of};
use super::{
    CLASS, ClassDef, DATABASE, InsertDef, SERVICE, ServiceDef, TEXTS, TYPES, Target, Timing,
    by_wit_name, class_interface, versioned,
};
use crate::catalog::Column;
use crate::{Result, invalid};

const MAGIC: &[u8] = b"\0asm";
const COMPONENT: &[u8] = b"\0asm\x0d\x00\x01\x00";
const STACK: usize = 256 * 1024;
const KEPT: usize = 64;
const VALUE: &str = "variant{null, boolean(bool), signed(s64), unsigned(u64), float(f64), \
                     text(string), bytes(list<u8>), decimal(string), date(string), \
                     time(string), timestamp(string)}";
const EVENT: &str = "enum{insert, update, delete}";
const ROW_ERROR: &str = "record{change: option<u32>, message: string}";
const CLASS_TYPES: [&str; 12] = [
    "bool", "f32", "f64", "string", "s8", "s16", "s32", "s64", "u8", "u16", "u32", "u64",
];

struct Loaded {
    process: u32,
    engine: Engine,
    components: Mutex<Vec<(Arc<[u8]>, Component)>>,
}

static LOADED: AtomicPtr<Loaded> = AtomicPtr::new(null_mut());

fn new_engine() -> wasmtime::Result<Engine> {
    let mut config = Config::new();
    config.consume_fuel(true);
    config.max_wasm_stack(STACK);
    config.cranelift_opt_level(OptLevel::None);
    config.cranelift_nan_canonicalization(true);
    config.macos_use_mach_ports(false);
    config.wasm_relaxed_simd(false);
    config.wasm_component_model(true);
    Engine::new(&config)
}

fn of_process() -> wasmtime::Result<&'static Loaded> {
    let process = std::process::id();
    let mut current = LOADED.load(Ordering::Acquire);
    loop {
        if let Some(loaded) = unsafe { current.as_ref() }
            && loaded.process == process
        {
            return Ok(loaded);
        }
        let made = Box::into_raw(Box::new(Loaded {
            process,
            engine: new_engine()?,
            components: Mutex::default(),
        }));
        let stored = LOADED.compare_exchange(current, made, Ordering::AcqRel, Ordering::Acquire);
        if let Err(other) = stored {
            drop(unsafe { Box::from_raw(made) });
            current = other;
        } else {
            current = made;
        }
    }
}

pub fn loaded(wasm: &Arc<[u8]>) -> wasmtime::Result<(Engine, Component)> {
    let loaded = of_process()?;
    let components = loaded.components.lock();
    let mut components = components.unwrap_or_else(PoisonError::into_inner);
    let same = |(known, _): &(Arc<[u8]>, Component)| Arc::ptr_eq(known, wasm) || known == wasm;
    let entry = match components.iter().position(same) {
        Some(at) => components.remove(at),
        None => (wasm.clone(), Component::new(&loaded.engine, wasm)?),
    };
    let component = entry.1.clone();
    components.push(entry);
    if components.len() > KEPT {
        components.remove(0);
    }
    Ok((loaded.engine.clone(), component))
}

pub fn summary(e: &wasmtime::Error) -> String {
    let shown = format!("{e:?}");
    let mut lines = shown.lines().map(str::trim).filter(|line| !line.is_empty());
    let trapped = lines.clone().find(|line| line.contains("wasm trap:"));
    trapped
        .or_else(|| lines.next())
        .unwrap_or("unknown error")
        .to_string()
}

fn component(wasm: &Arc<[u8]>, kind: &str) -> Result<(Engine, Component)> {
    if !wasm.starts_with(MAGIC) {
        return invalid(format!("A {kind} requires compiled WASM"));
    }
    if !wasm.starts_with(COMPONENT) {
        let message = format!("A {kind} requires a WASM component, not a core module");
        return invalid(message);
    }
    loaded(wasm).or_else(|e| invalid(format!("Invalid WASM component: {}", summary(&e))))
}

fn shape_or_none(ty: Option<Wit>) -> String {
    ty.map_or_else(|| "_".into(), |ty| shape(&ty))
}

fn joined(parts: impl Iterator<Item = String>) -> String {
    parts.collect::<Vec<_>>().join(", ")
}

fn record_shape(record: &Record) -> String {
    let fields = record.fields();
    let fields = fields.map(|f| format!("{}: {}", f.name, shape(&f.ty)));
    format!("record{{{}}}", joined(fields))
}

fn shape(ty: &Wit) -> String {
    match ty {
        Wit::Bool => "bool".into(),
        Wit::S8 => "s8".into(),
        Wit::U8 => "u8".into(),
        Wit::S16 => "s16".into(),
        Wit::U16 => "u16".into(),
        Wit::S32 => "s32".into(),
        Wit::U32 => "u32".into(),
        Wit::S64 => "s64".into(),
        Wit::U64 => "u64".into(),
        Wit::Float32 => "f32".into(),
        Wit::Float64 => "f64".into(),
        Wit::Char => "char".into(),
        Wit::String => "string".into(),
        Wit::List(list) => format!("list<{}>", shape(&list.ty())),
        Wit::Option(option) => format!("option<{}>", shape(&option.ty())),
        Wit::Result(result) => {
            let (ok, err) = (shape_or_none(result.ok()), shape_or_none(result.err()));
            format!("result<{ok}, {err}>")
        }
        Wit::Record(record) => record_shape(record),
        Wit::Variant(variant) => {
            let cases = variant.cases().map(|case| match case.ty {
                None => case.name.to_string(),
                Some(ty) => format!("{}({})", case.name, shape(&ty)),
            });
            format!("variant{{{}}}", joined(cases))
        }
        Wit::Enum(names) => format!("enum{{{}}}", joined(names.names().map(Into::into))),
        Wit::Tuple(_) => "tuple".into(),
        Wit::Flags(_) => "flags".into(),
        Wit::Own(_) => "own".into(),
        Wit::Borrow(_) => "borrow".into(),
        Wit::Future(_) => "future".into(),
        Wit::Stream(_) => "stream".into(),
        Wit::ErrorContext => "error-context".into(),
        Wit::Map(_) => "map".into(),
        _ => "unknown".into(),
    }
}

fn function_shape(function: &ComponentFunc) -> String {
    let given = function.params();
    let given = given.map(|(name, ty)| format!("{name}: {}", shape(&ty)));
    let result = shape_or_none(function.results().next());
    format!("func({}) -> {result}", joined(given))
}

fn item_shape(item: &ComponentItem) -> String {
    match item {
        ComponentItem::ComponentFunc(function) => function_shape(function),
        ComponentItem::Type(ty) => shape(ty),
        ComponentItem::CoreFunc(_) => "core-func".into(),
        ComponentItem::Module(_) => "module".into(),
        ComponentItem::Component(_) => "component".into(),
        ComponentItem::ComponentInstance(_) => "instance".into(),
        ComponentItem::Resource(_) => "resource".into(),
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Signature {
    pub parameters: Vec<(String, String)>,
    pub result: Option<String>,
}

impl Signature {
    fn fits(&self, other: &Self) -> bool {
        let types = |f: &Self| {
            f.parameters
                .iter()
                .map(|(_, ty)| ty.clone())
                .collect::<Vec<_>>()
        };
        types(self) == types(other) && self.result == other.result
    }
}

impl fmt::Display for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let given = self.parameters.iter();
        let given = joined(given.map(|(name, ty)| format!("{}: {ty}", escaped(name))));
        write!(f, "func({given})")?;
        match &self.result {
            Some(result) => write!(f, " -> {result}"),
            None => Ok(()),
        }
    }
}

fn class_type(ty: &Wit, lists: bool, options: bool) -> std::result::Result<String, String> {
    match ty {
        Wit::List(list) if matches!(list.ty(), Wit::U8) => return Ok("list<u8>".into()),
        Wit::List(list) if lists => {
            return Ok(format!("list<{}>", class_type(&list.ty(), false, true)?));
        }
        Wit::Option(option) if options => {
            let inner = class_type(&option.ty(), false, false)?;
            return Ok(format!("option<{inner}>"));
        }
        Wit::Record(record) => {
            let mut fields = record.fields();
            if let (Some(field), None) = (fields.next(), fields.next())
                && TEXTS.contains(&field.name)
                && matches!(field.ty, Wit::String)
            {
                return Ok(field.name.into());
            }
        }
        _ => {}
    }
    let shape = shape(ty);
    if CLASS_TYPES.contains(&&shape[..]) {
        Ok(shape)
    } else {
        Err(format!("a type that classes cannot share: {shape}"))
    }
}

type Functions = Vec<(String, Signature)>;

fn hosted_type(ty: &Wit) -> std::result::Result<String, String> {
    if let Wit::Result(result) = ty
        && matches!(result.err(), Some(Wit::String))
    {
        let ok = result.ok().map(|ty| class_type(&ty, true, true));
        let ok = ok.transpose()?.unwrap_or_else(|| "_".into());
        return Ok(format!("result<{ok}, string>"));
    }
    Err(format!(
        "a result that a service cannot have: {}",
        shape(ty)
    ))
}

fn functions(engine: &Engine, interface: &str, item: &ComponentItem) -> Result<Functions> {
    let mut found = Vec::new();
    let is_service = interface.starts_with(SERVICE);
    let ComponentItem::ComponentInstance(instance) = item else {
        return Ok(found);
    };
    for (name, item) in instance.exports(engine) {
        match item.ty {
            ComponentItem::ComponentFunc(function) => {
                let wrong = |e| crate::Error::Value(format!("{interface}: {name} uses {e}"));
                let mut parameters = Vec::new();
                for (name, ty) in function.params() {
                    let ty = class_type(&ty, true, true).map_err(wrong)?;
                    parameters.push((name.to_string(), ty));
                }
                let result = function.results().next();
                let result = result.map(|ty| match is_service {
                    true => hosted_type(&ty),
                    false => class_type(&ty, true, true),
                });
                let result = result.transpose();
                let result = result.map_err(wrong)?;
                found.push((name.into(), Signature { parameters, result }));
            }
            ComponentItem::Type(_) => {}
            _ => return invalid(format!("{interface} can only have functions, not {name}")),
        }
    }
    Ok(found)
}

pub fn class_functions(interface: &str, wasm: &Arc<[u8]>) -> Result<Functions> {
    let (engine, component) = component(wasm, "class")?;
    let export = versioned(interface);
    let ty = component.component_type();
    match ty.exports(&engine).find(|(name, _)| *name == export) {
        Some((_, item)) => functions(&engine, interface, &item.ty),
        None => Ok(Vec::new()),
    }
}

fn is_plain(text: &str) -> bool {
    let known = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
    !text.is_empty() && text.bytes().all(known)
}

fn own_interface<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    let inner = name.strip_prefix("torva-db:trigger/")?;
    let interface = inner.strip_suffix("@1.0.0")?;
    let rest = interface.strip_prefix(prefix)?;
    is_plain(rest).then_some(interface)
}

fn class_name(name: &str) -> Option<&str> {
    own_interface(name, CLASS)
}

fn table_name(name: &str) -> Option<&str> {
    own_interface(name, "table-").or_else(|| {
        let (package, interface) = name.split_once('/')?;
        let (schema, package) = package.split_once(':')?;
        let plain = is_plain(schema) && !schema.contains('-');
        (plain && is_plain(package) && is_plain(interface)).then_some(name)
    })
}

fn used_functions(wasm: &Arc<[u8]>, prefix: &str) -> Result<Vec<(String, Functions)>> {
    let (engine, component) = component(wasm, "trigger")?;
    let mut found = Vec::new();
    for (name, item) in component.component_type().imports(&engine) {
        if let Some(interface) = own_interface(name, prefix) {
            let used = functions(&engine, interface, &item.ty)?;
            found.push((interface.to_string(), used));
        }
    }
    Ok(found)
}

fn matched_classes(wasm: &Arc<[u8]>, classes: &[ClassDef]) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for (interface, _) in used_functions(wasm, CLASS)? {
        let Some(class) = classes.iter().rfind(|c| c.interface() == interface) else {
            return invalid(format!("The WASM uses an unknown class: {interface}"));
        };
        check_class_use(wasm, class)?;
        found.push(class.name.clone());
    }
    found.sort();
    Ok(found)
}

pub fn check_class_use(wasm: &Arc<[u8]>, class: &ClassDef) -> Result<()> {
    let (interface, known) = (class.interface(), class.functions()?);
    for (used, functions) in used_functions(wasm, CLASS)? {
        if used == interface {
            check_use("class", &class.name, &functions, &known)?;
        }
    }
    Ok(())
}

fn check_use(kind: &str, owner: &str, used: &Functions, known: &Functions) -> Result<()> {
    for (name, function) in used {
        let Some((_, found)) = known.iter().find(|(other, _)| other == name) else {
            return invalid(format!("The {kind} {owner} has no function {name}"));
        };
        if !found.fits(function) {
            return invalid(format!(
                "The WASM uses {owner}.{name} as {function}, but it is {found}"
            ));
        }
    }
    Ok(())
}

pub fn matched_services(
    wasm: &Arc<[u8]>,
    timing: Timing,
    services: &[Arc<ServiceDef>],
) -> Result<Vec<Arc<ServiceDef>>> {
    let mut found = Vec::new();
    for (interface, used) in used_functions(wasm, SERVICE)? {
        let Some(service) = services.iter().find(|s| s.interface() == interface) else {
            let name = interface.trim_start_matches(SERVICE);
            return invalid(format!(
                "The WASM needs a service that the database was not opened with: {name}"
            ));
        };
        check_use("service", &service.name, &used, &service.signatures())?;
        let is_used = |label: &str| used.iter().any(|(name, _)| name == label);
        let mut late = service.functions.iter().filter(|f| f.after_commit);
        if timing == Timing::Before
            && let Some(function) = late.find(|f| is_used(&f.label()))
        {
            return invalid(format!(
                "A before trigger cannot call {}.{}, because it runs after the commit",
                service.name, function.name
            ));
        }
        found.push(service.clone());
    }
    Ok(found)
}

pub fn checked_class(name: &str, wasm: Arc<[u8]>, classes: &[ClassDef]) -> Result<ClassDef> {
    let (engine, component) = component(&wasm, "class")?;
    let export = versioned(&class_interface(name));
    let ty = component.component_type();
    for (other, _) in ty.exports(&engine) {
        if other != export {
            let message = format!("The class {name} can only export {export}, not {other}");
            return invalid(message);
        }
    }
    for (other, _) in ty.imports(&engine) {
        if class_name(other).is_none() {
            return invalid(format!(
                "A class can only import other classes, not {other}"
            ));
        }
    }
    let imports = matched_classes(&wasm, classes)?;
    let added = ClassDef {
        name: name.into(),
        wasm,
        imports,
    };
    if added.functions()?.is_empty() {
        return invalid(format!("The class {name} has no functions"));
    }
    Ok(added)
}

pub struct Used {
    pub fields: Vec<u64>,
    pub inserts: Vec<InsertDef>,
    pub classes: Vec<String>,
}

pub fn checked_wasm(
    wasm: &Arc<[u8]>,
    timing: Timing,
    columns: &[Column],
    targets: &[Target],
    classes: &[ClassDef],
    services: &[Arc<ServiceDef>],
) -> Result<Used> {
    let (engine, component) = component(wasm, "trigger")?;
    let (row, inserted) = check_world(&engine, &component, timing)?;
    let plain = |c: &Column, plain| type_of(c, c.field.nullable, plain);
    let fields = matched(&row, columns, plain)?;
    let classes = matched_classes(wasm, classes)?;
    matched_services(wasm, timing, services)?;
    Ok(Used {
        fields,
        inserts: matched_inserts(&inserted, targets)?,
        classes,
    })
}

type Known = Vec<(String, Vec<(&'static str, String)>)>;

fn batch_shape(row: &str) -> (String, String) {
    let change = format!("record{{old: option<{row}>, new: option<{row}>}}");
    let batch = format!("record{{table: string, event: {EVENT}, changes: list<{change}>}}");
    (change, batch)
}

fn with_texts(mut parts: Vec<(&'static str, String)>) -> Vec<(&'static str, String)> {
    parts.extend(TEXTS.map(|kind| (kind, "string".to_string())));
    parts
}

fn shared(row: &str, timing: Timing) -> Known {
    let (change, batch) = batch_shape(row);
    let types = with_texts(vec![
        ("row", row.into()),
        ("event", EVENT.into()),
        ("row-error", ROW_ERROR.into()),
        ("change", change),
        ("batch", batch),
    ]);
    let mut known = vec![(TYPES.into(), types)];
    if timing == Timing::After {
        let output =
            format!("record{{columns: list<string>, rows: list<list<{VALUE}>>, count: u64}}");
        let one =
            format!("func(sql: string, parameters: list<{VALUE}>) -> result<{output}, string>");
        let many =
            format!("func(sql: string, parameters: list<list<{VALUE}>>) -> result<u64, string>");
        let queries = vec![
            ("value", VALUE.into()),
            ("output", output),
            ("execute", one),
            ("execute-many", many),
        ];
        known.push((DATABASE.into(), queries));
    }
    known
}

fn table_parts(row: &str) -> Vec<(&'static str, String)> {
    let insert = format!("func(rows: list<{row}>) -> result<_, string>");
    with_texts(vec![("row", row.into()), ("insert", insert)])
}

fn list_of_records(ty: &Wit) -> Option<Record> {
    let Wit::List(list) = ty else { return None };
    match list.ty() {
        Wit::Record(record) => Some(record),
        _ => None,
    }
}

fn inserted_type(item: &ComponentItem) -> Option<Record> {
    let ComponentItem::ComponentFunc(function) = item else {
        return None;
    };
    let mut given = function.params();
    match (given.next(), given.next()) {
        (Some((_, ty)), None) => list_of_records(&ty),
        _ => None,
    }
}

fn row_type(run: &ComponentItem) -> Option<Record> {
    let ComponentItem::ComponentFunc(function) = run else {
        return None;
    };
    let mut given = function.params();
    let (Some((_, Wit::Record(batch))), None) = (given.next(), given.next()) else {
        return None;
    };
    let changes = batch.fields().filter(|f| f.name == "changes").last()?;
    let change = list_of_records(&changes.ty)?;
    let mut fields = change.fields();
    let (Some(_), Some(new), None) = (fields.next(), fields.next(), fields.next()) else {
        return None;
    };
    match new.ty {
        Wit::Option(option) => match option.ty() {
            Wit::Record(row) => Some(row),
            _ => None,
        },
        _ => None,
    }
}

fn check_run(shape: &str, row: &str, timing: Timing) -> Result<()> {
    let given = format!("func(batch: {})", batch_shape(row).1);
    let expected = |timing| match timing {
        Timing::Before => format!("{given} -> result<list<{row}>, list<{ROW_ERROR}>>"),
        Timing::After => format!("{given} -> result<_, list<{ROW_ERROR}>>"),
    };
    if shape == expected(timing) {
        return Ok(());
    }
    for other in [Timing::Before, Timing::After] {
        if shape == expected(other) {
            let (other, timing) = (other.text(), timing.text());
            return invalid(format!(
                "The WASM has the world {other}-trigger, not {timing}-trigger"
            ));
        }
    }
    invalid(format!("run does not match the WIT: {shape}"))
}

type Inserted = Vec<(String, Record)>;

fn check_world(
    engine: &Engine,
    component: &Component,
    timing: Timing,
) -> Result<(Record, Inserted)> {
    let ty = component.component_type();
    let run = ty.exports(engine).find(|(name, _)| *name == "run");
    let run = run.map(|(_, item)| item.ty);
    let row = run.as_ref().and_then(row_type);
    if let (Some(run), Some(row)) = (&run, &row) {
        check_run(&item_shape(run), &record_shape(row), timing)?;
    }
    let row_shape = row.as_ref().map(record_shape).unwrap_or_default();
    let mut known = shared(&row_shape, timing);
    let mut inserted = Vec::new();
    for (name, item) in ty.imports(engine) {
        let parts = match item.ty {
            ComponentItem::ComponentInstance(instance) => {
                let parts = instance.exports(engine);
                parts
                    .map(|(part, item)| (part.to_string(), item.ty))
                    .collect()
            }
            other => vec![(name.to_string(), other)],
        };
        if timing == Timing::After
            && let Some(interface) = table_name(name)
            && let Some((_, insert)) = parts.iter().find(|(part, _)| part == "insert")
            && let Some(into) = inserted_type(insert)
        {
            known.push((name.into(), table_parts(&record_shape(&into))));
            inserted.push((interface.to_string(), into));
        }
        if class_name(name).is_some() || own_interface(name, SERVICE).is_some() {
            continue;
        }
        let expected = known.iter().find(|(other, _)| other == name);
        for (part, item) in &parts {
            match expected {
                Some((_, expected)) => {
                    let expected = expected.iter().find(|(other, _)| other == part);
                    if expected.is_none_or(|(_, expected)| item_shape(item) != *expected) {
                        return invalid(format!("{name} does not match the WIT: {part}"));
                    }
                }
                None if matches!(item, ComponentItem::Type(_)) => {}
                None => {
                    let timing = timing.text();
                    return invalid(format!("A {timing} trigger cannot import {name}"));
                }
            }
        }
    }
    match (run, row) {
        (Some(ComponentItem::ComponentFunc(_)), Some(row)) => Ok((row, inserted)),
        (Some(run @ ComponentItem::ComponentFunc(_)), None) => {
            invalid(format!("run does not match the WIT: {}", item_shape(&run)))
        }
        _ => invalid("A trigger must export the function run"),
    }
}

fn matched(
    row: &Record,
    columns: &[Column],
    type_of: impl Fn(&Column, bool) -> String,
) -> Result<Vec<u64>> {
    let known = by_wit_name(columns)?;
    let mut ids = Vec::new();
    for field in row.fields() {
        let name = field.name;
        let Some(column) = known.get(name) else {
            return invalid(format!(
                "The WASM has a column that the table lacks: {name}"
            ));
        };
        let found = shape(&field.ty);
        if found != type_of(column, true) {
            let needed = type_of(column, false);
            return invalid(format!(
                "The WASM has {name} as {found} instead of {needed}"
            ));
        }
        ids.push(column.field.id);
    }
    Ok(ids)
}

fn matched_inserts(inserted: &Inserted, targets: &[Target]) -> Result<Vec<InsertDef>> {
    let mut found = Vec::new();
    for (interface, row) in inserted {
        let named = targets.iter().filter(|t| t.interface() == *interface);
        let named: Vec<_> = named.cloned().collect();
        let Some(target) = distinct_targets(&named)?.into_iter().next() else {
            return invalid(format!(
                "The WASM inserts into an unknown table: {interface}"
            ));
        };
        let wrong = |e| crate::Error::Value(format!("{}: {e}", target.name));
        let type_of = |column: &Column, plain| target.type_of(column, plain);
        let fields = matched(row, &target.columns, type_of).map_err(wrong)?;
        for column in &target.columns {
            if !fields.contains(&column.field.id) && !target.is_optional(column) {
                let name = column.name();
                return invalid(format!("{}: The WASM leaves out {name}", target.name));
            }
        }
        found.push(InsertDef {
            table: target.id,
            fields,
        });
    }
    found.sort_by_key(|insert| insert.table);
    Ok(found)
}
