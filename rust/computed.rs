use std::collections::{BTreeMap, BTreeSet};

use crate::catalog::Column;
use crate::errors::{Failure, Outcome};
use crate::settings::{Step, reached};
use crate::sql::expression::{Datum, Env, Expression, Node as Built, Row, accepted};
use crate::sql::functions::known_as;
use crate::sql::parser::parse_expression;
use crate::sql::scope::{Aggregating, Scope, missing};
use crate::sql::syntax::{Kind, Node};
use crate::value::Value;

const FUNCTIONS: &str = "functions-1";

#[derive(Clone, Debug)]
pub struct Computed {
    table: String,
    column: Column,
    expression: Expression,
    pub sources: Vec<(String, Vec<String>)>,
}

impl Computed {
    pub fn column(&self) -> &Column {
        &self.column
    }

    pub fn value(&self, rows: Vec<Option<Row>>) -> Outcome<Datum> {
        reached(Step::Compute)?;
        let env = Env {
            rows,
            slots: Vec::new(),
        };
        let field = &self.column.field;
        let value = self.expression.value(&env).and_then(|value| {
            let codec = crate::codec::RecordCodec::new(vec![field.clone()])?;
            let record = codec.encode(&[accepted(field, value)?])?;
            Ok(codec.get(&record, 0)?.into_owned())
        });
        value.map_err(|e| {
            let shown = format!("Cannot compute {}.{}: {e}", self.table, field.name);
            Failure::Value(shown)
        })
    }
}

pub struct Parent<'a> {
    pub alias: &'a str,
    pub columns: &'a [Column],
}

struct Known<'a> {
    sql: &'a str,
    sources: Vec<Parent<'a>>,
    aggregating: Aggregating,
}

impl Scope for Known<'_> {
    fn sql(&self) -> &str {
        self.sql
    }

    fn aggregating(&mut self) -> &mut Aggregating {
        &mut self.aggregating
    }

    fn parameter(&self, _: usize, _: usize) -> Outcome<Value<'static>> {
        Err(Failure::programming("No parameters are allowed"))
    }

    fn fail(&self, _: usize, message: &str) -> Failure {
        Failure::programming(message)
    }

    fn column(&self, _: &Node, parts: &[String]) -> Outcome<Expression> {
        let wrong = |message: String| Err(Failure::programming(message));
        let shown = parts.join(".");
        let (alias, name) = match parts {
            [name] => ("", name),
            [alias, name] => (alias.as_str(), name),
            _ => return wrong(format!("Only a direct parent can be used: {shown}")),
        };
        let Some(source) = self.sources.iter().find(|source| source.alias == alias) else {
            return wrong(format!("No such foreign key: {alias}"));
        };
        let known = source.columns.iter();
        match known.clone().find(|column| column.field.name == *name) {
            Some(column) if !column.computed.is_empty() => {
                wrong(format!("{shown} is also computed"))
            }
            Some(column) => {
                let node = Built::Column {
                    source: alias.into(),
                    name: name.clone(),
                    place: Default::default(),
                };
                Ok(Expression::new(column.shown_type(), node))
            }
            None => {
                let stored = known.filter(|column| column.computed.is_empty());
                let names = stored.map(|column| column.field.name.as_str());
                wrong(missing("column", &shown, names))
            }
        }
    }
}

fn invalid(column: &Column, e: &Failure) -> Failure {
    let name = &column.field.name;
    Failure::Value(format!("Invalid computed column {name}: {e}"))
}

pub fn checked(column: &Column) -> Outcome<Option<Node>> {
    if column.computed.is_empty() {
        return Ok(None);
    }
    let node = parse_expression(&column.computed).map_err(|e| invalid(column, &e))?;
    if node.any(&|part| matches!(part.kind, Kind::Parameter(_))) {
        let e = Failure::programming("No parameters are allowed");
        return Err(invalid(column, &e));
    }
    Ok(Some(node))
}

pub fn function_version<'a>(columns: impl IntoIterator<Item = &'a Column>) -> Outcome<String> {
    let mut version = String::new();
    for column in columns {
        let Some(node) = checked(column)? else {
            continue;
        };
        if version.is_empty() {
            version = FUNCTIONS.into();
        }
        let calls = |part: &Node, names: &[&str]| match &part.kind {
            Kind::Call { name, .. } => names.contains(&known_as(name)),
            _ => false,
        };
        if node.any(&|part| calls(part, &["power"])) {
            return Err(Failure::Value(format!(
                "{} cannot be indexed: power can give different results on different computers",
                column.field.name
            )));
        }
        let unicode = |part: &Node| {
            calls(part, &["lower", "upper"])
                || matches!(
                    part.kind,
                    Kind::Cast(..) | Kind::Like { caseless: true, .. }
                )
        };
        if node.any(&unicode) {
            version = format!(
                "{FUNCTIONS}/unicode-{}",
                crate::settings::settings().unicode
            );
        }
    }
    Ok(version)
}

pub fn compute(table: &str, columns: &[Column], parents: &[Parent]) -> Outcome<Vec<Computed>> {
    let mut found = Vec::new();
    for column in columns {
        let Some(node) = checked(column)? else {
            continue;
        };
        let own = Parent { alias: "", columns };
        let others = parents.iter().map(|parent| Parent {
            alias: parent.alias,
            columns: parent.columns,
        });
        let mut scope = Known {
            sql: &column.computed,
            sources: [own].into_iter().chain(others).collect(),
            aggregating: Aggregating::No,
        };
        let made = scope.bind(&node).and_then(|expression| {
            if expression.is_null_constant() {
                return Ok(expression);
            }
            scope.assigned(&node, expression, column)
        });
        let mut expression = made.map_err(|e| invalid(column, &e))?;
        let mut used: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        expression.walk(&mut |part| {
            if let Built::Column { source, name, .. } = &part.node {
                used.entry(source.clone()).or_default().insert(name.clone());
            }
        });
        let used = used.into_iter();
        let sources: Vec<(String, Vec<String>)> = used
            .map(|(alias, names)| (alias, names.into_iter().collect()))
            .collect();
        expression.place(&|source, name| {
            let row = sources.iter().position(|(alias, _)| alias == source);
            let row = row.unwrap_or_default();
            let place = sources[row].1.iter().position(|known| known == name);
            (row, place.unwrap_or_default())
        });
        found.push(Computed {
            table: table.into(),
            column: column.clone(),
            expression,
            sources,
        });
    }
    Ok(found)
}
