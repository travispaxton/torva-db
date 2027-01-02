use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

use crate::access::{AccessDef, FieldAccess, Permission, Relation};
use crate::catalog::{
    CATALOG, Catalog, Column, FIRST_COLUMN_ID, FIRST_ID, ForeignKey, ForeignKeyDef, Index,
    IndexDef, NewColumn, OnDelete, Schema, TableDef, TriggerDef, TtlDef, check_sequence,
};
use crate::codec::{Field, RecordCodec};
use crate::errors::{Failure, Kind, Outcome};
use crate::sql::expression::Datum;
use crate::trigger::{ClassDef, EVENTS, InsertDef, Timing};
use crate::value::Value;

const NEXT_ID: &str = "next_id";
const NEXT_COLUMN_ID: &str = "next_column_id";

pub type Record = Vec<Datum>;
pub type Rows = BTreeMap<u32, Vec<Record>>;

fn column(name: &str, ty: &str) -> NewColumn {
    NewColumn {
        name: name.trim_end_matches('?').into(),
        ty: ty.into(),
        nullable: name.ends_with('?'),
        default: None,
        auto: false,
        mask: String::new(),
        computed: String::new(),
    }
}

fn columns(given: &[&str]) -> Vec<NewColumn> {
    let made = given.iter().map(|text| match text.split_once(' ') {
        Some((name, ty)) => column(name, ty),
        None => column(text, "uint32"),
    });
    made.collect()
}

fn key(name: &str, columns: &[&str], table: &str, references: &[&str]) -> ForeignKey {
    let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    ForeignKey {
        name: name.into(),
        columns: owned(columns),
        table: format!("catalog.{table}"),
        references: owned(references),
        on_delete: OnDelete::Restrict,
    }
}

type Layout = (
    &'static str,
    Vec<NewColumn>,
    &'static [&'static str],
    Vec<ForeignKey>,
);

type Unique = (&'static str, &'static [&'static str]);

fn owned(name: &str, table: &str) -> ForeignKey {
    let column = format!("{name}_id");
    let mut made = key(&format!("{name}_fkey"), &[&column], table, &["id"]);
    made.on_delete = OnDelete::Cascade;
    made
}

fn granted(name: &'static str, subject: &str, table: &str) -> (Layout, Vec<Unique>) {
    let by_subject: &'static [&'static str] = match subject {
        "user" => &["user_id", "table_id", "relation", "key"],
        _ => &["group_id", "table_id", "relation", "key"],
    };
    let subject_id = format!("{} int64", by_subject[0]);
    let columns = columns(&[&subject_id, "table_id", "relation string", "key bytes"]);
    let by_object: Unique = match subject {
        "user" => ("by_object", &["table_id", "key", "relation", "user_id"]),
        _ => ("by_object", &["table_id", "key", "relation", "group_id"]),
    };
    let layout = (name, columns, by_subject, vec![owned(subject, table)]);
    (layout, vec![by_object])
}

fn access_layouts() -> Vec<(Layout, Vec<Unique>)> {
    let numbered = |names: &[&str]| {
        let mut made = columns(names);
        made[0].auto = true;
        made
    };
    let by_name: Unique = ("by_unique_name", &["unique_name"]);
    let users = [
        "id int64",
        "name string",
        "unique_name string",
        "disabled bool",
    ];
    let members = [
        "id int64",
        "group_id int64",
        "user_id? int64",
        "member_group_id? int64",
    ];
    let callouts = [
        "id int64",
        "service string",
        "function string",
        "arguments string",
        "queued timestamp",
        "attempts int64",
        "error? string",
    ];
    vec![
        (("users", numbered(&users), &["id"], vec![]), vec![by_name]),
        (
            ("groups", numbered(&users[..3]), &["id"], vec![]),
            vec![by_name],
        ),
        (
            (
                "group_members",
                numbered(&members),
                &["id"],
                vec![
                    owned("group", "groups"),
                    owned("user", "users"),
                    owned("member_group", "groups"),
                ],
            ),
            vec![
                ("by_user", &["group_id", "user_id"]),
                ("by_member_group", &["group_id", "member_group_id"]),
            ],
        ),
        granted("user_grants", "user", "users"),
        granted("group_grants", "group", "groups"),
        (
            (
                "changes",
                columns(&["table_id", "number uint64"]),
                &["table_id"],
                vec![],
            ),
            vec![],
        ),
        (("callouts", numbered(&callouts), &["id"], vec![]), vec![]),
    ]
}

fn layouts() -> Vec<Layout> {
    let of_table = || key("table_id_fkey", &["table_id"], "tables", &["id"]);
    let of_class = |name| key(&format!("{name}_fkey"), &[name], "classes", &["name"]);
    let of_trigger = || {
        let (columns, references) = (["table_id", "trigger"], ["table_id", "name"]);
        key("table_id_trigger_fkey", &columns, "triggers", &references)
    };
    let of_column = || key("column_id_fkey", &["column_id"], "columns", &["id"]);
    let positions = ["table_id", "trigger string", "position", "column_id"];
    let described = [
        "name string",
        "type string",
        "mask string",
        "computed string",
        "nullable bool",
        "key_position?",
        "default? bytes",
    ];
    let described = |keys: &[&'static str]| columns(&[keys, &described].concat());
    vec![
        ("schemas", columns(&["id", "name string"]), &["id"], vec![]),
        (
            "tables",
            columns(&[
                "id",
                "schema_id",
                "name string",
                "version",
                "ttl_column_id?",
                "ttl_microseconds? int64",
            ]),
            &["id"],
            vec![key("schema_id_fkey", &["schema_id"], "schemas", &["id"])],
        ),
        (
            "columns",
            described(&["id", "table_id", "position"]),
            &["id"],
            vec![of_table()],
        ),
        (
            "column_versions",
            described(&["table_id", "version", "position", "column_id"]),
            &["table_id", "version", "position"],
            vec![of_table()],
        ),
        (
            "indexes",
            columns(&[
                "table_id",
                "id",
                "name string",
                "unique bool",
                "tokenizer string",
                "functions string",
            ]),
            &["table_id", "id"],
            vec![of_table()],
        ),
        (
            "index_columns",
            columns(&["table_id", "index_id", "position", "column_id"]),
            &["table_id", "index_id", "position"],
            vec![
                key(
                    "table_id_index_id_fkey",
                    &["table_id", "index_id"],
                    "indexes",
                    &["table_id", "id"],
                ),
                of_column(),
            ],
        ),
        (
            "foreign_keys",
            columns(&["table_id", "name string", "parent_id", "on_delete string"]),
            &["table_id", "name"],
            vec![
                of_table(),
                key("parent_id_fkey", &["parent_id"], "tables", &["id"]),
            ],
        ),
        (
            "foreign_key_columns",
            columns(&["table_id", "foreign_key string", "position", "column_id"]),
            &["table_id", "foreign_key", "position"],
            vec![
                key(
                    "table_id_foreign_key_fkey",
                    &["table_id", "foreign_key"],
                    "foreign_keys",
                    &["table_id", "name"],
                ),
                of_column(),
            ],
        ),
        (
            "sequences",
            columns(&["table_id", "column_id", "last_value uint64"]),
            &["table_id", "column_id"],
            vec![of_table(), of_column()],
        ),
        (
            "counters",
            columns(&["name string", "value"]),
            &["name"],
            vec![],
        ),
        (
            "triggers",
            columns(&[
                "table_id",
                "name string",
                "timing string",
                "on_insert bool",
                "on_update bool",
                "on_delete bool",
                "wasm bytes",
            ]),
            &["table_id", "name"],
            vec![of_table()],
        ),
        (
            "trigger_columns",
            columns(&positions),
            &["table_id", "trigger", "position"],
            vec![of_trigger(), of_column()],
        ),
        (
            "trigger_update_columns",
            columns(&positions),
            &["table_id", "trigger", "position"],
            vec![of_trigger(), of_column()],
        ),
        (
            "trigger_insert_columns",
            columns(&[
                "table_id",
                "trigger string",
                "target_id",
                "position",
                "column_id",
            ]),
            &["table_id", "trigger", "target_id", "position"],
            vec![
                of_trigger(),
                of_column(),
                key("target_id_fkey", &["target_id"], "tables", &["id"]),
            ],
        ),
        (
            "classes",
            columns(&["name string", "wasm bytes"]),
            &["name"],
            vec![],
        ),
        (
            "class_imports",
            columns(&["class string", "imported string"]),
            &["class", "imported"],
            vec![of_class("class"), of_class("imported")],
        ),
        (
            "trigger_imports",
            columns(&["table_id", "trigger string", "imported string"]),
            &["table_id", "trigger", "imported"],
            vec![of_trigger(), of_class("imported")],
        ),
        (
            "relations",
            columns(&[
                "table_id",
                "name string",
                "granted_by string",
                "to_creator bool",
            ]),
            &["table_id", "name"],
            vec![of_table()],
        ),
        (
            "permissions",
            columns(&["table_id", "name string", "rule string"]),
            &["table_id", "name"],
            vec![of_table()],
        ),
        (
            "column_rules",
            columns(&[
                "table_id",
                "column_id",
                "view_rule string",
                "edit_rule string",
            ]),
            &["table_id", "column_id"],
            vec![of_table(), of_column()],
        ),
    ]
}

fn with_layout(catalog: &Catalog, layout: Layout, uniques: &[Unique]) -> Outcome<Catalog> {
    let (name, columns, primary_key, foreign_keys) = layout;
    let id = catalog.next_id;
    let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let primary_key: Vec<_> = owned(primary_key);
    let mut table = TableDef::create(
        id,
        name,
        &columns,
        &primary_key,
        CATALOG,
        catalog.next_column_id,
    )?;
    let next = |table: &TableDef| id + table.indexes.len() as u32 + 1;
    for (name, columns) in uniques {
        let index = Index {
            name: name.to_string(),
            columns: owned(columns),
            unique: true,
            text: false,
        };
        table = table.add_index(next(&table), &index)?;
    }
    for key in &foreign_keys {
        table = catalog.add_foreign_key(&table, key, next(&table))?;
    }
    catalog.with_table(table)
}

fn system_tables() -> Outcome<Catalog> {
    let made = layouts()
        .into_iter()
        .try_fold(Catalog::empty(1, 1), |catalog, layout| {
            with_layout(&catalog, layout, &[])
        })?;
    let key = key("ttl_column_id_fkey", &["ttl_column_id"], "columns", &["id"]);
    let mut tables = made.tables.values();
    let Some(table) = tables.find(|table| table.name == "tables") else {
        return Err(inconsistent());
    };
    made.with_table(made.add_foreign_key(table, &key, made.next_id)?)
}

fn access_tables() -> Outcome<Catalog> {
    let mut made = Catalog::empty(SYSTEM.next_id, SYSTEM.next_column_id);
    for (layout, uniques) in access_layouts() {
        made = with_layout(&made, layout, &uniques)?;
    }
    if made.next_id > FIRST_ID || made.next_column_id > FIRST_COLUMN_ID {
        return Err(inconsistent());
    }
    (made.next_id, made.next_column_id) = (FIRST_ID, FIRST_COLUMN_ID);
    Ok(made)
}

pub static SYSTEM: LazyLock<Catalog> = LazyLock::new(|| {
    system_tables().unwrap_or_else(|e| panic!("The system tables are wrong: {e}"))
});

pub static ACCESS: LazyLock<Catalog> = LazyLock::new(|| {
    access_tables().unwrap_or_else(|e| panic!("The access tables are wrong: {e}"))
});

fn id_in(catalog: &Catalog, name: &str) -> u32 {
    let mut tables = catalog.tables.values();
    let found = tables.find(|table| table.name == name);
    found.map_or(0, |table| table.id)
}

fn id_of(name: &str) -> u32 {
    id_in(&SYSTEM, name)
}

pub static USERS: LazyLock<u32> = LazyLock::new(|| id_in(&ACCESS, "users"));
pub static GROUPS: LazyLock<u32> = LazyLock::new(|| id_in(&ACCESS, "groups"));
pub static GROUP_MEMBERS: LazyLock<u32> = LazyLock::new(|| id_in(&ACCESS, "group_members"));

pub static USER_GRANTS: LazyLock<u32> = LazyLock::new(|| id_in(&ACCESS, "user_grants"));
pub static GROUP_GRANTS: LazyLock<u32> = LazyLock::new(|| id_in(&ACCESS, "group_grants"));
pub static CHANGES: LazyLock<u32> = LazyLock::new(|| id_in(&ACCESS, "changes"));
pub static CALLOUTS: LazyLock<u32> = LazyLock::new(|| id_in(&ACCESS, "callouts"));

pub static SEQUENCES: LazyLock<u32> = LazyLock::new(|| id_of("sequences"));

fn number(value: impl Into<i128>) -> Datum {
    Value::Int(value.into())
}

fn text(value: &str) -> Datum {
    Value::String(value.to_string().into())
}

fn bytes(value: &[u8]) -> Datum {
    Value::Bytes(value.to_vec().into())
}

struct Dump(Rows);

impl Dump {
    fn add(&mut self, table: &str, rows: impl IntoIterator<Item = Record>) {
        self.0.entry(id_of(table)).or_default().extend(rows);
    }

    fn positions(&mut self, table: &str, owner: &[Datum], fields: &[u64]) {
        let rows = (0_u32..).zip(fields).map(|(position, id)| {
            let mut row = owner.to_vec();
            row.extend([number(position), number(*id)]);
            row
        });
        self.add(table, rows);
    }
}

pub fn dump(catalog: &Catalog) -> Outcome<Rows> {
    let empty = SYSTEM.tables.keys().map(|id| (*id, Vec::new()));
    let mut rows = Dump(empty.collect());
    let counters = [
        vec![text(NEXT_COLUMN_ID), number(catalog.next_column_id)],
        vec![text(NEXT_ID), number(catalog.next_id)],
    ];
    rows.add("counters", counters);
    let schemas = catalog.namespaces.iter();
    rows.add(
        "schemas",
        schemas.map(|(id, name)| vec![number(*id), text(name)]),
    );
    for class in catalog.classes.values() {
        let name = &class.name;
        rows.add("classes", [vec![text(name), bytes(&class.wasm)]]);
        let imports = class.imports.iter();
        rows.add(
            "class_imports",
            imports.map(|other| vec![text(name), text(other)]),
        );
    }
    for table in SYSTEM.tables.values().chain(catalog.tables.values()) {
        dump_table(catalog, table, &mut rows)?;
    }
    let columns = rows.0.entry(id_of("columns")).or_default();
    columns.sort_by_key(|row| match row[0] {
        Value::Int(id) => id,
        _ => 0,
    });
    Ok(rows.0)
}

fn dump_table(catalog: &Catalog, table: &TableDef, rows: &mut Dump) -> Outcome<()> {
    let id = number(table.id);
    rows.add(
        "tables",
        [vec![
            id.clone(),
            number(table.namespace),
            text(&table.name),
            number(table.schema().id),
            table.ttl.map_or(Value::Null, |ttl| number(ttl.field)),
            table
                .ttl
                .map_or(Value::Null, |ttl| number(ttl.microseconds)),
        ]],
    );
    for schema in &table.schemas {
        for (position, column) in (0_u32..).zip(schema.columns.iter()) {
            let field = &column.field;
            let key = schema.primary_key.iter().position(|key| *key == field.id);
            let default = match table.defaults.get(&field.id) {
                None => Value::Null,
                Some(value) => {
                    let codec = RecordCodec::new(vec![column.stored()])?;
                    Value::Bytes(codec.encode(&[value.borrow()])?.into())
                }
            };
            let (name, mut row) = if schema.id == table.schema().id {
                (
                    "columns",
                    vec![number(field.id), id.clone(), number(position)],
                )
            } else {
                let version = number(schema.id);
                let place = vec![id.clone(), version, number(position), number(field.id)];
                ("column_versions", place)
            };
            row.extend([
                text(&field.name),
                text(&field.ty.to_string()),
                text(&column.mask),
                text(&column.computed),
                Value::Bool(field.nullable),
                key.map_or(Value::Null, |at| number(at as u32)),
                default,
            ]);
            rows.add(name, [row]);
        }
    }
    for field in &table.sequences {
        let last = catalog.last_values.get(&(table.id, *field));
        let last = last.copied().unwrap_or_default();
        rows.add("sequences", [sequence_row(table.id, *field, last)]);
    }
    for index in &table.indexes {
        let index_id = number(index.id);
        rows.add(
            "indexes",
            [vec![
                id.clone(),
                index_id.clone(),
                text(&index.name),
                Value::Bool(index.unique),
                text(&index.tokenizer),
                text(&index.functions),
            ]],
        );
        rows.positions("index_columns", &[id.clone(), index_id], &index.fields);
    }
    for trigger in &table.triggers {
        let owner = [id.clone(), text(&trigger.name)];
        let mut row = owner.to_vec();
        row.push(text(trigger.timing.text()));
        row.extend(EVENTS.map(|event| Value::Bool(trigger.events.contains(&event))));
        row.push(bytes(&trigger.wasm));
        rows.add("triggers", [row]);
        let imports = trigger.classes.iter().map(|name| {
            let mut row = owner.to_vec();
            row.push(text(name));
            row
        });
        rows.add("trigger_imports", imports);
        rows.positions("trigger_columns", &owner, &trigger.fields);
        rows.positions("trigger_update_columns", &owner, &trigger.update_of);
        for insert in &trigger.inserts {
            let owner = [owner[0].clone(), owner[1].clone(), number(insert.table)];
            rows.positions("trigger_insert_columns", &owner, &insert.fields);
        }
    }
    for key in &table.foreign_keys {
        let owner = [id.clone(), text(&key.name)];
        let mut row = owner.to_vec();
        row.extend([number(key.table), text(key.on_delete.text())]);
        rows.add("foreign_keys", [row]);
        rows.positions("foreign_key_columns", &owner, &key.fields);
    }
    if let Some(access) = &table.access {
        let relations = access.relations.iter().map(|relation| {
            vec![
                id.clone(),
                text(&relation.name),
                text(&relation.granted_by),
                Value::Bool(relation.to_creator),
            ]
        });
        rows.add("relations", relations);
        let permissions = access.permissions.iter();
        let permissions = permissions.map(|p| vec![id.clone(), text(&p.name), text(&p.rule)]);
        rows.add("permissions", permissions);
        let fields = access.fields.iter().map(|field| {
            let rules = [text(&field.view), text(&field.edit)];
            let mut row = vec![id.clone(), number(field.field)];
            row.extend(rules);
            row
        });
        rows.add("column_rules", fields);
    }
    Ok(())
}

pub fn sequence_row(table: u32, field: u64, last: u64) -> Record {
    vec![number(table), number(field), number(last)]
}

fn inconsistent() -> Failure {
    Failure::new(Kind::CorruptionError, "Inconsistent table definitions")
}

pub fn load(rows: &Rows) -> Outcome<Catalog> {
    if rows.values().all(Vec::is_empty) {
        return Ok(Catalog::default());
    }
    let read = || {
        let catalog = load_rows(rows)?;
        let complete = dump(&catalog)? == *rows;
        Ok((catalog, complete))
    };
    match read() {
        Ok((catalog, true)) => Ok(catalog),
        Ok(_) => Err(inconsistent()),
        Err(e) => {
            let shown = Failure::new(Kind::CorruptionError, "Invalid table definitions");
            Err(Failure::Caused(Box::new(shown), Box::new(e)))
        }
    }
}

#[derive(Clone, Copy)]
struct Reading<'a> {
    table: &'a TableDef,
    row: &'a Record,
}

fn missing(name: &str) -> Failure {
    Failure::Value(format!("Invalid value: {name}"))
}

impl<'a> Reading<'a> {
    fn value(self, name: &str) -> &'a Datum {
        let columns = &self.table.schema().columns;
        let place = columns.iter().position(|column| column.name() == name);
        place.map_or(&Value::Null, |place| &self.row[place])
    }

    fn optional<T: TryFrom<i128>>(self, name: &str) -> Outcome<Option<T>> {
        match self.value(name) {
            Value::Null => Ok(None),
            Value::Int(value) => match T::try_from(*value) {
                Ok(value) => Ok(Some(value)),
                Err(_) => Err(missing(name)),
            },
            _ => Err(missing(name)),
        }
    }

    fn number<T: TryFrom<i128>>(self, name: &str) -> Outcome<T> {
        self.optional(name)?.ok_or_else(|| missing(name))
    }

    fn text(self, name: &str) -> Outcome<&'a str> {
        match self.value(name) {
            Value::String(text) => Ok(text),
            _ => Err(missing(name)),
        }
    }

    fn flag(self, name: &str) -> bool {
        *self.value(name) == Value::Bool(true)
    }

    fn bytes(self, name: &str) -> Option<&'a [u8]> {
        match self.value(name) {
            Value::Bytes(bytes) => Some(bytes),
            _ => None,
        }
    }

    fn wasm(self) -> Outcome<Arc<[u8]>> {
        let found = self.bytes("wasm").ok_or_else(|| missing("wasm"))?;
        Ok(found.into())
    }
}

struct Stored<'a>(&'a Rows);

impl<'a> Stored<'a> {
    fn all(&self, table: &str) -> Vec<Reading<'a>> {
        let id = id_of(table);
        let (table, rows) = (&SYSTEM.tables[&id], self.0.get(&id));
        let rows = rows.into_iter().flatten();
        rows.map(|row| Reading { table, row }).collect()
    }

    fn of(&self, table: &str, owner: &[Datum]) -> Vec<Reading<'a>> {
        let id = id_of(table);
        let (table, rows) = (&SYSTEM.tables[&id], self.0.get(&id));
        let rows = rows.map(Vec::as_slice).unwrap_or_default();
        let start = rows.partition_point(|row| row[0] < owner[0]);
        let owned = rows[start..].iter().take_while(|row| row[0] == owner[0]);
        let found = owned.filter(|row| row.starts_with(owner));
        found.map(|row| Reading { table, row }).collect()
    }

    fn fields(&self, table: &str, owner: &[Datum]) -> Outcome<Vec<u64>> {
        let rows = self.of(table, owner).into_iter();
        rows.map(|row| row.number("column_id")).collect()
    }
}

fn load_column(row: Reading, id: &str) -> Outcome<Column> {
    let field = Field {
        id: row.number(id)?,
        name: row.text("name")?.into(),
        ty: row.text("type")?.parse()?,
        nullable: row.flag("nullable"),
    };
    let (mask, computed) = (row.text("mask")?, row.text("computed")?);
    Ok(Column::new(field, mask.into(), computed.into())?)
}

fn load_schema(version: u32, rows: &[Reading], id: &str) -> Outcome<Schema> {
    let columns = rows.iter().map(|row| load_column(*row, id));
    let mut keys: Vec<(u32, u64)> = Vec::new();
    for row in rows {
        if let Some(at) = row.optional("key_position")? {
            keys.push((at, row.number(id)?));
        }
    }
    keys.sort_unstable();
    let keys = keys.into_iter().map(|(_, id)| id).collect();
    Ok(Schema::new(
        version,
        columns.collect::<Outcome<_>>()?,
        keys,
    )?)
}

fn load_trigger(rows: &Stored, table: u32, row: Reading) -> Outcome<TriggerDef> {
    let name = row.text("name")?;
    let owner = [number(table), text(name)];
    let given = EVENTS.map(|event| event.text().to_string());
    let given = given
        .into_iter()
        .filter(|event| row.flag(&format!("on_{event}")));
    let inserts = rows.of("trigger_insert_columns", &owner);
    let mut targets = BTreeSet::new();
    for insert in &inserts {
        targets.insert(insert.number::<u32>("target_id")?);
    }
    let insert = |target| {
        let owner = [owner[0].clone(), owner[1].clone(), number(target)];
        Ok(InsertDef {
            table: target,
            fields: rows.fields("trigger_insert_columns", &owner)?,
        })
    };
    let classes = rows.of("trigger_imports", &owner).into_iter();
    let classes = classes.map(|used| Ok(used.text("imported")?.to_string()));
    Ok(TriggerDef {
        name: name.into(),
        events: crate::trigger::checked_events(&given.collect::<Vec<_>>())?,
        timing: Timing::read(row.text("timing")?)?,
        fields: rows.fields("trigger_columns", &owner)?,
        wasm: row.wasm()?,
        update_of: rows.fields("trigger_update_columns", &owner)?,
        inserts: targets.into_iter().map(insert).collect::<Outcome<_>>()?,
        classes: classes.collect::<Outcome<_>>()?,
    })
}

fn load_access(rows: &Stored, owner: &[Datum]) -> Outcome<Option<AccessDef>> {
    let relations = rows.of("relations", owner).into_iter().map(|row| {
        Ok(Relation {
            name: row.text("name")?.into(),
            granted_by: row.text("granted_by")?.into(),
            to_creator: row.flag("to_creator"),
        })
    });
    let permissions = rows.of("permissions", owner).into_iter().map(|row| {
        Ok(Permission {
            name: row.text("name")?.into(),
            rule: row.text("rule")?.into(),
        })
    });
    let fields = rows.of("column_rules", owner).into_iter().map(|row| {
        Ok(FieldAccess {
            field: row.number("column_id")?,
            view: row.text("view_rule")?.into(),
            edit: row.text("edit_rule")?.into(),
        })
    });
    let access = AccessDef {
        relations: relations.collect::<Outcome<_>>()?,
        permissions: permissions.collect::<Outcome<_>>()?,
        fields: fields.collect::<Outcome<_>>()?,
    };
    Ok((access != AccessDef::default()).then_some(access))
}

fn load_table(rows: &Stored, table: Reading, last: &[Reading]) -> Outcome<TableDef> {
    let (id, name): (u32, _) = (table.number("id")?, table.text("name")?);
    let owner = [number(id)];
    let current: u32 = table.number("version")?;
    let mut schemas = Vec::new();
    for version in 1..current {
        let rows = rows.of("column_versions", &[number(id), number(version)]);
        schemas.push(load_schema(version, &rows, "column_id")?);
    }
    schemas.push(load_schema(current, last, "id")?);
    let mut defaults = BTreeMap::new();
    for row in last {
        if let Some(default) = row.bytes("default") {
            let column = load_column(*row, "id")?;
            let codec = RecordCodec::new(vec![column.stored()])?;
            defaults.insert(column.field.id, codec.get(default, 0)?.into_owned());
        }
    }
    let indexes = rows.of("indexes", &owner).into_iter().map(|row| {
        let owner = [number(id), row.value("id").clone()];
        Ok(IndexDef {
            id: row.number("id")?,
            name: row.text("name")?.into(),
            fields: rows.fields("index_columns", &owner)?,
            unique: row.flag("unique"),
            tokenizer: row.text("tokenizer")?.into(),
            functions: row.text("functions")?.into(),
        })
    });
    let foreign_keys = rows.of("foreign_keys", &owner).into_iter().map(|row| {
        let owner = [number(id), row.value("name").clone()];
        Ok(ForeignKeyDef {
            name: row.text("name")?.into(),
            fields: rows.fields("foreign_key_columns", &owner)?,
            table: row.number("parent_id")?,
            on_delete: OnDelete::read(row.text("on_delete")?)?,
        })
    });
    let triggers = rows.of("triggers", &owner).into_iter();
    let triggers = triggers.map(|row| load_trigger(rows, id, row));
    let ttl = match table.optional("ttl_column_id")? {
        Some(field) => Some(TtlDef {
            field,
            microseconds: table.number("ttl_microseconds")?,
        }),
        None => None,
    };
    let sequences = rows.fields("sequences", &owner)?;
    let loaded = TableDef {
        id,
        name: name.into(),
        schemas,
        defaults,
        indexes: indexes.collect::<Outcome<_>>()?,
        foreign_keys: foreign_keys.collect::<Outcome<_>>()?,
        namespace: table.number("schema_id")?,
        sequences: sequences.into_iter().collect(),
        ttl,
        triggers: triggers.collect::<Outcome<_>>()?,
        access: load_access(rows, &owner)?,
    };
    check_loaded(&loaded)?;
    Ok(loaded)
}

fn check_loaded(table: &TableDef) -> Outcome<()> {
    let invalid = |what, name: &str| Err(Failure::Value(format!("Invalid {what}: {name}")));
    for id in &table.sequences {
        match table.schema().column(*id) {
            Some(column) => check_sequence(column)?,
            None => return invalid("sequences", &table.name),
        }
    }
    let indexes = table
        .indexes
        .iter()
        .map(|index| (&index.name, &index.fields));
    let keys = table
        .foreign_keys
        .iter()
        .map(|key| (&key.name, &key.fields));
    let triggers = table.triggers.iter();
    let triggers = triggers.map(|trigger| (&trigger.name, &trigger.fields));
    for (name, fields) in indexes.chain(keys).chain(triggers) {
        if fields.is_empty() || !Catalog::is_known(table, fields) {
            return invalid("columns", name);
        }
    }
    for trigger in &table.triggers {
        if !Catalog::is_known(table, &trigger.update_of) {
            return invalid("columns", &trigger.name);
        }
    }
    Ok(table.check()?)
}

fn load_rows(rows: &Rows) -> Outcome<Catalog> {
    let rows = Stored(rows);
    let mut catalog = Catalog {
        namespaces: BTreeMap::new(),
        ..Catalog::empty(0, 0)
    };
    for row in rows.all("schemas") {
        let name = row.text("name")?.to_string();
        catalog.namespaces.insert(row.number("id")?, name);
    }
    let mut columns: BTreeMap<u32, Vec<Reading>> = BTreeMap::new();
    for row in rows.all("columns") {
        columns
            .entry(row.number("table_id")?)
            .or_default()
            .push(row);
    }
    for table in rows.all("tables") {
        if !catalog.namespaces.contains_key(&table.number("schema_id")?) {
            let message = format!("Unknown schema: {}", table.text("name")?);
            return Err(Failure::Value(message));
        }
        if !SYSTEM.tables.contains_key(&table.number("id")?) {
            let last = columns.remove(&table.number("id")?).unwrap_or_default();
            let loaded = load_table(&rows, table, &last)?;
            catalog.tables.insert(loaded.id, Arc::new(loaded));
        }
    }
    for (id, table) in &ACCESS.tables {
        if catalog.tables.get(id) != Some(table) {
            return Err(inconsistent());
        }
    }
    for table in catalog.tables.values() {
        for key in &table.foreign_keys {
            if !catalog.tables.contains_key(&key.table) {
                let message = "A foreign key refers to an unknown table";
                return Err(Failure::Value(message.into()));
            }
        }
        for trigger in &table.triggers {
            for insert in &trigger.inserts {
                if !Catalog::is_known(catalog.table(insert.table)?, &insert.fields) {
                    let message = format!("Invalid columns: {}", trigger.name);
                    return Err(Failure::Value(message));
                }
            }
        }
    }
    for row in rows.all("sequences") {
        let id = (row.number("table_id")?, row.number("column_id")?);
        catalog.last_values.insert(id, row.number("last_value")?);
    }
    for row in rows.all("classes") {
        let name = row.text("name")?;
        let imports = rows.of("class_imports", &[text(name)]).into_iter();
        let imports = imports.map(|used| Ok(used.text("imported")?.to_string()));
        let class = ClassDef {
            name: name.into(),
            wasm: row.wasm()?,
            imports: imports.collect::<Outcome<_>>()?,
        };
        catalog.classes.insert(name.into(), class);
    }
    let counters = rows.all("counters");
    let counter = |name| {
        let mut found = counters
            .iter()
            .filter(|row| row.text("name").is_ok_and(|n| n == name));
        found.next().ok_or_else(|| missing(name))
    };
    catalog.next_id = counter(NEXT_ID)?.number("value")?;
    catalog.next_column_id = counter(NEXT_COLUMN_ID)?.number("value")?;
    catalog.linked(catalog.classes.keys())?;
    for table in catalog.tables.values() {
        for trigger in &table.triggers {
            catalog.linked(&trigger.classes)?;
        }
        catalog.computed(table)?;
    }
    catalog.check_access()?;
    Ok(catalog)
}
