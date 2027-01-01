use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::{Catalog, ForeignKeyDef, TableDef, check_name, repr};
use crate::errors::{Failure, Outcome};
use crate::sql::parser::parse_expression;
use crate::sql::scope::missing;
use crate::sql::syntax::{Kind, Literal, Node};
use crate::system::{GROUPS, USERS};
use crate::value::Value;

pub const VIEW: &str = "view";
pub const CREATE: &str = "create";
pub const EDIT: &str = "edit";
pub const DELETE: &str = "delete";

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Relation {
    pub name: String,
    pub granted_by: String,
    pub to_creator: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Permission {
    pub name: String,
    pub rule: String,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FieldAccess {
    pub field: u64,
    pub view: String,
    pub edit: String,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct AccessDef {
    pub relations: Vec<Relation>,
    pub permissions: Vec<Permission>,
    pub fields: Vec<FieldAccess>,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct NewAccess {
    pub relations: Vec<(String, String)>,
    pub permissions: Vec<(String, String)>,
    pub fields: Vec<(String, String, String)>,
    pub creator: String,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Rule {
    Always(bool),
    Granted(String),
    Holder { key: ForeignKeyDef, group: bool },
    Own(String),
    Parent { key: ForeignKeyDef, name: String },
    ParentField { key: ForeignKeyDef, column: String },
    Not(Box<Rule>),
    All(Vec<Rule>),
    Any(Vec<Rule>),
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Rules {
    pub granted_by: BTreeMap<String, Rule>,
    pub creator: Option<String>,
    pub permissions: BTreeMap<String, Rule>,
    pub views: BTreeMap<String, Rule>,
    pub edits: BTreeMap<String, Rule>,
}

fn wrong<T>(message: impl Into<String>) -> Outcome<T> {
    Err(Failure::Value(message.into()))
}

impl AccessDef {
    pub fn new(table: &TableDef, given: &NewAccess) -> Outcome<Self> {
        for given in [&given.relations, &given.permissions] {
            let mut names = BTreeSet::new();
            for (name, _) in given {
                check_name("access rule", name)?;
                if !names.insert(name) {
                    return wrong(format!("{name} is defined twice"));
                }
            }
        }
        if given.permissions.is_empty() {
            return wrong("Access rules need at least one permission");
        }
        if let Some((name, _)) = given.permissions.iter().find(|(_, rule)| rule.is_empty()) {
            return wrong(format!("The permission {name} needs a rule"));
        }
        let creator = &given.creator;
        let known = given.relations.iter().any(|(name, _)| name == creator);
        if !creator.is_empty() && !known {
            return wrong(format!("The creator needs a relation: {creator}"));
        }
        let mut fields: Vec<FieldAccess> = Vec::new();
        for (name, view, edit) in &given.fields {
            let Some(column) = table.schema().named(name) else {
                return wrong(format!("Unknown column: {name}"));
            };
            let field = column.field.id;
            if table.schema().primary_key.contains(&field) {
                return wrong(format!("A primary-key column cannot have a rule: {name}"));
            }
            if column.is_computed() && !edit.is_empty() {
                return wrong(format!("{name} is computed and cannot be edited"));
            }
            if fields.iter().any(|other| other.field == field) {
                return wrong(format!("{name} is defined twice"));
            }
            fields.push(FieldAccess {
                field,
                view: view.clone(),
                edit: edit.clone(),
            });
        }
        let relations = given.relations.iter().map(|(name, granted_by)| Relation {
            name: name.clone(),
            granted_by: granted_by.clone(),
            to_creator: name == creator,
        });
        let permissions = given.permissions.iter().map(|(name, rule)| Permission {
            name: name.clone(),
            rule: rule.clone(),
        });
        let mut made = AccessDef {
            relations: relations.collect(),
            permissions: permissions.collect(),
            fields,
        };
        made.relations.sort_by(|a, b| a.name.cmp(&b.name));
        made.permissions.sort_by(|a, b| a.name.cmp(&b.name));
        made.fields.sort_by_key(|field| field.field);
        Ok(made)
    }

    fn has(&self, name: &str) -> bool {
        self.relation(name).is_some() || self.permissions.iter().any(|p| p.name == name)
    }

    pub fn relation(&self, name: &str) -> Option<&Relation> {
        self.relations.iter().find(|relation| relation.name == name)
    }
}

fn holder(key: &ForeignKeyDef) -> Option<Rule> {
    let group = key.table == *GROUPS;
    (group || key.table == *USERS).then(|| Rule::Holder {
        key: key.clone(),
        group,
    })
}

fn known_names(table: &TableDef, access: &AccessDef) -> Vec<String> {
    let relations = access.relations.iter().map(|r| r.name.clone());
    let permissions = access.permissions.iter().map(|p| p.name.clone());
    let keys = table
        .foreign_keys
        .iter()
        .filter(|key| holder(key).is_some());
    let keys = keys.map(|key| key.name.clone());
    relations.chain(permissions).chain(keys).collect()
}

struct Compiler<'a> {
    catalog: &'a Catalog,
    table: &'a TableDef,
    access: &'a AccessDef,
}

impl Compiler<'_> {
    fn rule(&self, what: &str, text: &str) -> Outcome<Rule> {
        let made = parse_expression(text).and_then(|node| self.node(&node));
        made.map_err(|e| {
            let table = self.catalog.full_name(self.table);
            Failure::Value(format!("Invalid access rule of {table}, {what}: {e}"))
        })
    }

    fn node(&self, node: &Node) -> Outcome<Rule> {
        Ok(match &node.kind {
            Kind::Literal(Literal::Value(Value::Bool(value))) => Rule::Always(*value),
            Kind::Not(inner) => Rule::Not(Box::new(self.node(inner)?)),
            Kind::Binary {
                operator: "and",
                left,
                right,
            } => Rule::All(vec![self.node(left)?, self.node(right)?]),
            Kind::Binary {
                operator: "or",
                left,
                right,
            } => Rule::Any(vec![self.node(left)?, self.node(right)?]),
            Kind::Name(parts) => self.name(parts)?,
            _ => {
                return wrong(
                    "A rule can only use names, true, false, AND, OR, NOT and parentheses",
                );
            }
        })
    }

    fn name(&self, parts: &[String]) -> Outcome<Rule> {
        match parts {
            [name] => {
                if self.access.relation(name).is_some() {
                    return Ok(Rule::Granted(name.clone()));
                }
                if self.access.has(name) {
                    return Ok(Rule::Own(name.clone()));
                }
                let mut keys = self.table.foreign_keys.iter();
                if let Some(rule) = keys.find(|key| key.name == *name).and_then(holder) {
                    return Ok(rule);
                }
                let known = known_names(self.table, self.access);
                let known = known.iter().map(String::as_str);
                wrong(missing("relation or permission", name, known))
            }
            [alias, name] => {
                let mut keys = self.table.foreign_keys.iter();
                let Some(key) = keys.find(|key| key.name == *alias) else {
                    let known = self.table.foreign_keys.iter().map(|key| key.name.as_str());
                    return wrong(missing("foreign key", alias, known));
                };
                let parent = if key.table == self.table.id {
                    self.table
                } else {
                    self.catalog.table(key.table)?
                };
                let none = AccessDef::default();
                let access = parent.access.as_ref().unwrap_or(&none);
                let known = known_names(parent, access);
                if !known.contains(name) {
                    let shown = format!("{alias}.{name}");
                    let known = known.iter().map(String::as_str);
                    return wrong(missing("relation or permission", &shown, known));
                }
                Ok(Rule::Parent {
                    key: key.clone(),
                    name: name.clone(),
                })
            }
            _ => wrong(format!(
                "Only a direct parent can be used: {}",
                parts.join(".")
            )),
        }
    }
}

fn walk<'a>(rule: &'a Rule, negated: bool, visit: &mut dyn FnMut(&'a Rule, bool)) {
    visit(rule, negated);
    match rule {
        Rule::Not(inner) => walk(inner, true, visit),
        Rule::All(parts) | Rule::Any(parts) => {
            parts.iter().for_each(|part| walk(part, negated, visit));
        }
        _ => {}
    }
}

impl Rules {
    pub fn all(&self) -> impl Iterator<Item = &Rule> {
        let permissions = self.permissions.values().chain(self.granted_by.values());
        permissions
            .chain(self.views.values())
            .chain(self.edits.values())
    }

    pub fn parents(&self) -> BTreeSet<u32> {
        let mut found = BTreeSet::new();
        for rule in self.all() {
            walk(rule, false, &mut |part, _| {
                if let Rule::Parent { key, .. } | Rule::ParentField { key, .. } = part {
                    found.insert(key.table);
                }
            });
        }
        found
    }
}

type Place = (u32, String);

impl Catalog {
    pub fn has_access(&self) -> bool {
        self.tables.values().any(|table| table.access.is_some())
    }

    pub fn rules(&self, table: &TableDef) -> Outcome<Option<Rules>> {
        let Some(access) = &table.access else {
            return Ok(None);
        };
        let compiler = Compiler {
            catalog: self,
            table,
            access,
        };
        for key in &table.foreign_keys {
            if access.has(&key.name) {
                return wrong(format!(
                    "{} cannot be both a foreign key and an access rule of {}",
                    key.name, table.name
                ));
            }
        }
        let mut made = Rules::default();
        for relation in &access.relations {
            let rule = if relation.granted_by.is_empty() {
                Rule::Always(false)
            } else {
                compiler.rule(&relation.name, &relation.granted_by)?
            };
            made.granted_by.insert(relation.name.clone(), rule);
            if relation.to_creator {
                made.creator = Some(relation.name.clone());
            }
        }
        for permission in &access.permissions {
            if access.relation(&permission.name).is_some() {
                return wrong(format!("{} is defined twice", permission.name));
            }
            let rule = compiler.rule(&permission.name, &permission.rule)?;
            made.permissions.insert(permission.name.clone(), rule);
        }
        for field in &access.fields {
            let Some(column) = table.schema().column(field.field) else {
                return wrong("An access rule refers to an unknown column");
            };
            if field.view.is_empty() && field.edit.is_empty() {
                return wrong(format!("The field {} needs a rule", column.name()));
            }
            for (action, text, rules) in [
                (VIEW, &field.view, &mut made.views),
                (EDIT, &field.edit, &mut made.edits),
            ] {
                if !text.is_empty() {
                    let what = format!("{action} {}", column.name());
                    rules.insert(column.name().into(), compiler.rule(&what, text)?);
                }
            }
        }
        self.inherit(table, &mut made)?;
        Ok(Some(made))
    }

    fn inherit(&self, table: &TableDef, made: &mut Rules) -> Outcome<()> {
        let own = made.views.clone();
        for computed in self.computed(table)? {
            let name = computed.column().name();
            if own.contains_key(name) {
                continue;
            }
            let mut needed = Vec::new();
            for (alias, columns) in &computed.sources {
                if alias.is_empty() {
                    needed.extend(columns.iter().filter_map(|column| own.get(column)).cloned());
                    continue;
                }
                let key = table.foreign_key(alias)?;
                let parent = if key.table == table.id {
                    table
                } else {
                    self.table(key.table)?
                };
                let hidden = |column: &&String| {
                    let field = parent.schema().named(column).map(|c| c.field.id);
                    let fields = parent.access.iter().flat_map(|access| &access.fields);
                    let mut fields = fields.filter(|field| !field.view.is_empty());
                    fields.any(|ruled| Some(ruled.field) == field)
                };
                for column in columns.iter().filter(hidden) {
                    needed.push(Rule::ParentField {
                        key: key.clone(),
                        column: column.clone(),
                    });
                }
            }
            if !needed.is_empty() {
                made.views.insert(name.into(), Rule::All(needed));
            }
        }
        Ok(())
    }

    pub fn check_access(&self) -> Outcome<()> {
        let mut edges: BTreeMap<Place, BTreeSet<(Place, bool)>> = BTreeMap::new();
        for table in self.tables.values() {
            let Some(rules) = self.rules(table)? else {
                continue;
            };
            for (name, rule) in &rules.permissions {
                let found = edges.entry((table.id, name.clone())).or_default();
                walk(rule, false, &mut |part, negated| match part {
                    Rule::Own(name) => {
                        found.insert(((table.id, name.clone()), negated));
                    }
                    Rule::Parent { key, name } => {
                        found.insert(((key.table, name.clone()), negated));
                    }
                    _ => {}
                });
            }
        }
        for (from, found) in &edges {
            for (to, _) in found.iter().filter(|(_, negated)| *negated) {
                if reaches(&edges, to, from) {
                    let table = self.full_name(self.table(from.0)?);
                    return wrong(format!(
                        "Invalid access rule of {table}, {}: it depends on NOT itself",
                        from.1
                    ));
                }
            }
        }
        Ok(())
    }
}

fn reaches(edges: &BTreeMap<Place, BTreeSet<(Place, bool)>>, from: &Place, to: &Place) -> bool {
    let (mut seen, mut left) = (BTreeSet::new(), vec![from]);
    while let Some(place) = left.pop() {
        if place == to {
            return true;
        }
        if seen.insert(place) {
            left.extend(edges.get(place).into_iter().flatten().map(|(next, _)| next));
        }
    }
    false
}

pub fn unknown(table: &str, name: &str) -> Failure {
    Failure::Value(format!(
        "{table} has no permission or relation {}",
        repr(name)
    ))
}
