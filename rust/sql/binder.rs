use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::sync::Arc;

use super::expression::{
    AGGREGATES, Bound, Expression, Ignored, Kind, Node as Built, Refused, condition, invalid,
};
use super::scope::{Aggregating, Scope, missing};
use super::syntax::{self, Kind as Syntax, Literal, Node};
use crate::catalog::{Column, ForeignKeyDef};
use crate::engine::{Database, Table, TableState};
use crate::errors::{Failure, Outcome};
use crate::text::words;
use crate::value::Value;

pub type Parameter = crate::Result<Value<'static>>;

pub struct Source {
    pub alias: String,
    pub name: String,
    pub table: Table,
    pub state: Arc<TableState>,
    pub key: Vec<String>,
    pub guarded: bool,
    pub hidden: Vec<String>,
}

impl Source {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.state.schema().named(name)
    }

    pub fn columns(&self) -> &[Column] {
        &self.state.schema().columns
    }

    fn expression(&self, column: &Column) -> Expression {
        let node = Built::Column {
            source: self.alias.clone(),
            name: column.name().into(),
            place: Ignored::default(),
        };
        Expression::new(column.shown_type(), node)
    }

    fn unknown(&self, name: &str) -> String {
        missing("column", name, self.columns().iter().map(Column::name))
    }

    fn pairs(&self, parent: &Source, key: &ForeignKeyDef) -> Vec<(String, String)> {
        let columns = self.state.schema().names(&key.fields);
        columns
            .into_iter()
            .zip(parent.key.iter().cloned())
            .collect()
    }

    fn keys_to<'a>(&'a self, parent: &Source) -> impl Iterator<Item = &'a ForeignKeyDef> {
        let id = parent.state.id();
        let keys = self.state.table.foreign_keys.iter();
        keys.filter(move |key| key.table == id)
    }
}

#[derive(Clone, Debug)]
pub struct Edge {
    pub left: String,
    pub right: String,
    pub child: String,
    pub parent: String,
    pub foreign_key: String,
    pub outer: bool,
}

#[derive(Clone, Debug)]
pub struct Output {
    pub name: String,
    pub expression: Expression,
    pub nullable: bool,
}

#[derive(Clone, Debug)]
pub struct Ordering {
    pub expression: Expression,
    pub descending: bool,
}

#[derive(Clone, Default)]
pub struct Query {
    pub sources: Vec<Arc<Source>>,
    pub edges: Vec<Edge>,
    pub filters: Vec<Expression>,
    pub grouped: bool,
    pub groups: Vec<Expression>,
    pub aggregates: Vec<Expression>,
    pub having: Option<Expression>,
    pub outputs: Vec<Output>,
    pub distinct: bool,
    pub order: Vec<Ordering>,
    pub limit: Option<i128>,
    pub offset: i128,
}

impl Query {
    pub fn place(&self, alias: &str) -> usize {
        let place = self.sources.iter().position(|s| s.alias == alias);
        place.unwrap_or_default()
    }

    pub fn source(&self, alias: &str) -> &Arc<Source> {
        &self.sources[self.place(alias)]
    }

    fn expressions(&self) -> impl Iterator<Item = &Expression> {
        let filters = self.filters.iter().chain(&self.groups);
        let grouped = filters.chain(&self.aggregates).chain(&self.having);
        let outputs = self.outputs.iter().map(|output| &output.expression);
        let order = self.order.iter().map(|ordering| &ordering.expression);
        grouped.chain(outputs).chain(order)
    }

    pub fn columns(&self) -> Vec<Vec<String>> {
        let mut needed: Vec<BTreeSet<String>> = vec![BTreeSet::new(); self.sources.len()];
        for expression in self.expressions() {
            expression.walk(&mut |part| match &part.node {
                Built::Column { source, name, .. } => {
                    needed[self.place(source)].insert(name.clone());
                }
                Built::Match {
                    source, columns, ..
                } => needed[self.place(source)].extend(columns.iter().cloned()),
                _ => {}
            });
        }
        for edge in &self.edges {
            let state = &self.source(&edge.child).state;
            if let Ok(key) = state.table.foreign_key(&edge.foreign_key) {
                needed[self.place(&edge.child)].extend(state.schema().names(&key.fields));
            }
            let key = self.source(&edge.parent).key.iter().cloned();
            needed[self.place(&edge.parent)].extend(key);
        }
        let sorted = needed.into_iter().map(|names| names.into_iter().collect());
        sorted.collect()
    }
}

pub type Assigned = Vec<(String, Expression)>;

pub struct Insert {
    pub source: Arc<Source>,
    pub rows: Vec<Assigned>,
    pub select: Option<Query>,
    pub columns: Vec<String>,
    pub returning: Vec<Output>,
}

pub struct Update {
    pub query: Query,
    pub source: Arc<Source>,
    pub assigned: Vec<String>,
}

pub struct Delete {
    pub query: Query,
    pub source: Arc<Source>,
}

pub struct Binder<'a> {
    sql: &'a str,
    database: &'a Database,
    parameters: &'a [Parameter],
    sources: Vec<Arc<Source>>,
    aggregating: Aggregating,
    started: OnceCell<i64>,
}

type Item = (String, Expression, usize);

impl Scope for Binder<'_> {
    fn sql(&self) -> &str {
        self.sql
    }

    fn aggregating(&mut self) -> &mut Aggregating {
        &mut self.aggregating
    }

    fn parameter(&self, position: usize, index: usize) -> Outcome<Value<'static>> {
        match self.parameters.get(index) {
            Some(Ok(value)) => Ok(value.clone()),
            Some(Err(crate::Error::Type(message))) => Err(self.fail(position, message)),
            Some(Err(e)) => Err(Failure::data(e.to_string())),
            None => Err(self.fail(position, "A parameter is missing")),
        }
    }

    fn column(&self, node: &Node, parts: &[String]) -> Outcome<Expression> {
        let shown = parts.join(".");
        let fail = |message: String| Err(self.fail(node.position, &message));
        let (name, table) = match parts {
            [table @ .., name] if table.len() <= 2 => (name, table),
            _ => return fail(format!("No such column: {shown}")),
        };
        let sources = self.sources.iter();
        let found: Vec<_> = match table {
            [] => sources.filter(|s| s.column(name).is_some()).collect(),
            [alias] => sources.filter(|s| s.alias == *alias).collect(),
            [schema, alias, ..] => {
                let full = if schema == "public" {
                    alias.clone()
                } else {
                    format!("{schema}.{alias}")
                };
                let same = sources.filter(|s| s.name == full && s.alias == *alias);
                same.collect()
            }
        };
        if table.is_empty() && found.len() > 1 {
            let tables: Vec<_> = found.iter().map(|s| s.alias.as_str()).collect();
            let tables = tables.join(" and ");
            return fail(format!("Ambiguous column: {name} is in {tables}"));
        }
        if !table.is_empty() && found.is_empty() {
            let known = self.sources.iter().map(|s| s.alias.as_str());
            return fail(missing("table", &table.join("."), known));
        }
        match found.first().and_then(|s| Some((s, s.column(name)?))) {
            Some((source, column)) => Ok(source.expression(column)),
            None => {
                let every: Vec<_> = self.sources.iter().collect();
                let known = if found.is_empty() { every } else { found };
                let known = known.iter().flat_map(|s| s.columns()).map(Column::name);
                fail(missing("column", &shown, known))
            }
        }
    }

    fn now(&self) -> Bound<Expression> {
        let now = match self.started.get() {
            Some(now) => *now,
            None => {
                let now = self.database.now()?;
                *self.started.get_or_init(|| now)
            }
        };
        Ok(Expression::constant(Value::Timestamp(now), false))
    }

    fn matching(&mut self, arguments: &[Node], distinct: bool) -> Bound<Expression> {
        let [name, given] = arguments else {
            return invalid("match requires a text index and the words to find");
        };
        if distinct {
            return invalid("match requires a text index and the words to find");
        }
        let parts = match &name.kind {
            Syntax::Name(parts) if parts.len() <= 2 => parts,
            _ => return invalid("match requires the name of a text index"),
        };
        let text = self.bind(given)?;
        let text = match text.as_constant() {
            Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.to_string()),
            _ => return invalid("match requires the words as a string"),
        };
        let wanted = parts.last().map_or("", String::as_str);
        let mut found = Vec::new();
        for source in &self.sources {
            if parts.len() == 1 || source.alias == parts[0] {
                let indexes = source.state.indexes.iter();
                let named = indexes.filter(|index| index.text && index.name == wanted);
                found.extend(named.map(|index| (source, index)));
            }
        }
        let [(source, index)] = found[..] else {
            let problem = if found.is_empty() {
                "No such"
            } else {
                "Ambiguous"
            };
            return invalid(format!("{problem} text index: {}", parts.join(".")));
        };
        let Some(text) = text else {
            return Ok(Expression::typed(Kind::Bool, Value::Null, false));
        };
        if let Err(e) = index.search(&text) {
            let known = matches!(e, Failure::Value(_) | Failure::Database(..));
            return if known {
                invalid(e.to_string())
            } else {
                Err(Refused::Failed(e))
            };
        }
        let columns = index.indexed.iter().map(|column| column.name().into());
        let node = Built::Match {
            source: source.alias.clone(),
            index: index.name.clone(),
            columns: columns.collect(),
            words: Ignored(words(&text)),
            text,
            places: Ignored::default(),
        };
        Ok(Expression::new(Kind::Bool, node))
    }
}

impl<'a> Binder<'a> {
    pub fn new(sql: &'a str, database: &'a Database, parameters: &'a [Parameter]) -> Self {
        Binder {
            sql,
            database,
            parameters,
            sources: Vec::new(),
            aggregating: Aggregating::No,
            started: OnceCell::new(),
        }
    }

    fn add_source(&mut self, name: &syntax::TableName) -> Outcome<Arc<Source>> {
        let table = match self.database.table(&name.name) {
            Ok(table) => table,
            Err(e @ (Failure::Value(_) | Failure::Database(..))) => {
                let mut known = Vec::new();
                for schema in self.database.schemas()? {
                    known.extend(self.database.tables(&schema)?);
                }
                let known = known.iter().map(String::as_str);
                let message = missing("table", &name.name, known);
                return Err(self.fail(name.position, &message).because(e));
            }
            Err(e) => return Err(e),
        };
        if self.sources.iter().any(|source| source.alias == name.alias) {
            let message = format!("Two tables are called {}; add an alias", name.alias);
            return Err(self.fail(name.position, &message));
        }
        let state = table.state()?;
        let key = state.key_columns.iter().map(|c| c.name().to_string());
        let hidden = table.guarded()?;
        let source = Arc::new(Source {
            guarded: hidden.is_some(),
            hidden: hidden.unwrap_or_default(),
            alias: name.alias.clone(),
            name: state.full_name.clone(),
            key: key.collect(),
            table,
            state,
        });
        self.sources.push(source.clone());
        Ok(source)
    }

    pub fn select(&mut self, node: &syntax::Select) -> Outcome<Query> {
        let mut edges = Vec::new();
        if let Some(table) = &node.table {
            self.add_source(table)?;
            for join in &node.joins {
                edges.push(self.join(join)?);
            }
        }
        inner_where_required(&mut edges);
        let filters = self.filters(node.filter.as_ref())?;
        let mut items: Vec<Item> = Vec::new();
        for item in &node.items {
            items.extend(self.item(item)?);
        }
        let groups = node.group.iter().map(|group| self.group(group, &items));
        let groups = groups.collect::<Outcome<Vec<_>>>()?;
        let mut having = None;
        if let Some(node) = &node.having {
            let bound = self.aggregated(node)?;
            having = Some(self.checked(node.position, condition("HAVING", bound))?);
        }
        let order = node.order.iter().map(|order| self.ordering(order, &items));
        let mut order = order.collect::<Outcome<Vec<_>>>()?;
        let shown = items.iter().map(|(_, e, _)| e);
        let every = shown
            .chain(order.iter().map(|o| &o.expression))
            .chain(&having);
        let aggregated = every.into_iter().any(|e| e.any(&Expression::is_aggregate));
        let grouped = !node.group.is_empty() || node.having.is_some() || aggregated;
        if node.distinct {
            for (ordering, given) in order.iter().zip(&node.order) {
                if items.iter().all(|(_, e, _)| *e != ordering.expression) {
                    let message = "ORDER BY must be in the select list with DISTINCT";
                    return Err(self.fail(given.expression.position, message));
                }
            }
        }
        let outer = edges.iter().filter(|edge| edge.outer);
        let outer: Vec<_> = outer.map(|edge| edge.right.clone()).collect();
        let nullable = items.iter().map(|(_, e, _)| self.nullable(e, &outer));
        let nullable: Vec<_> = nullable.collect();
        let mut slots = Slots {
            groups: &groups,
            aggregates: Vec::new(),
        };
        if grouped {
            for (_, expression, at) in &mut items {
                self.checked(*at, slots.apply(expression))?;
            }
            for (ordering, given) in order.iter_mut().zip(&node.order) {
                let made = slots.apply(&mut ordering.expression);
                self.checked(given.expression.position, made)?;
            }
            if let (Some(having), Some(given)) = (&mut having, &node.having) {
                self.checked(given.position, slots.apply(having))?;
            }
        }
        let aggregates = slots.aggregates;
        let outputs = items.into_iter().zip(nullable);
        let outputs = outputs.map(|((name, expression, _), nullable)| Output {
            name,
            expression,
            nullable,
        });
        Ok(Query {
            sources: self.sources.clone(),
            edges,
            filters,
            grouped,
            groups,
            aggregates,
            having,
            outputs: outputs.collect(),
            distinct: node.distinct,
            order,
            limit: self.count(node.limit.as_ref(), "LIMIT")?,
            offset: self.count(node.offset.as_ref(), "OFFSET")?.unwrap_or(0),
        })
    }

    fn nullable(&self, expression: &Expression, outer: &[String]) -> bool {
        match &expression.node {
            Built::Column { source, name, .. } => {
                let known = self.sources.iter().find(|s| s.alias == *source);
                let column = known.and_then(|source| source.column(name));
                let hidden = known.is_some_and(|source| source.hidden.contains(name));
                hidden || column.is_some_and(|c| c.field.nullable) || outer.contains(source)
            }
            Built::Aggregate { name, .. } => *name != "count",
            _ => expression.as_constant().is_none_or(Value::is_null),
        }
    }

    fn filters(&mut self, node: Option<&Node>) -> Outcome<Vec<Expression>> {
        let Some(node) = node else {
            return Ok(Vec::new());
        };
        let bound = self.bind(node)?;
        let bound = self.checked(node.position, condition("WHERE", bound))?;
        Ok(bound.conjuncts())
    }

    fn join(&mut self, node: &syntax::Join) -> Outcome<Edge> {
        let known = self.sources.clone();
        let added = self.add_source(&node.table)?;
        let position = node.condition.position;
        let refused = || self.fail(position, &join_rule(&added, &known));
        let (mut pairs, mut others) = (BTreeSet::new(), BTreeSet::new());
        let mut equal = Vec::new();
        if !equalities(&node.condition, &mut equal) {
            return Err(refused());
        }
        for (left, right) in equal {
            let read = |node: &Node| -> Outcome<(String, String)> {
                let Syntax::Name(parts) = &node.kind else {
                    return Err(refused());
                };
                match self.column(node, parts)?.node {
                    Built::Column { source, name, .. } => Ok((source, name)),
                    _ => Err(refused()),
                }
            };
            let (mut left, mut right) = (read(left)?, read(right)?);
            if left.0 != added.alias {
                std::mem::swap(&mut left, &mut right);
            }
            if left.0 != added.alias || right.0 == added.alias {
                return Err(refused());
            }
            pairs.insert((left.1, right.1));
            others.insert(right.0);
        }
        let other = known.iter().find(|source| others.contains(&source.alias));
        let Some(other) = other.filter(|_| others.len() == 1) else {
            return Err(refused());
        };
        let turned: BTreeSet<_> = pairs.iter().map(|(a, b)| (b.clone(), a.clone())).collect();
        for (child, parent, wanted) in [(&added, other, &pairs), (other, &added, &turned)] {
            for key in child.keys_to(parent) {
                let linked: BTreeSet<_> = child.pairs(parent, key).into_iter().collect();
                if linked == *wanted {
                    return Ok(Edge {
                        left: other.alias.clone(),
                        right: added.alias.clone(),
                        child: child.alias.clone(),
                        parent: parent.alias.clone(),
                        foreign_key: key.name.clone(),
                        outer: node.outer,
                    });
                }
            }
        }
        Err(refused())
    }

    fn item(&mut self, node: &syntax::Item) -> Outcome<Vec<Item>> {
        let position = node.position;
        if let Syntax::Star(wanted) = &node.expression.kind {
            let known = |source: &&Arc<Source>| wanted.is_empty() || source.alias == *wanted;
            let sources: Vec<_> = self.sources.iter().filter(known).collect();
            if sources.is_empty() {
                return Err(if wanted.is_empty() {
                    self.fail(position, "* requires a table")
                } else {
                    self.fail(position, &format!("No such table: {wanted}"))
                });
            }
            let columns = sources.into_iter().flat_map(|source| {
                let columns = source.columns().iter();
                columns.map(|c| (c.name().to_string(), source.expression(c), position))
            });
            return Ok(columns.collect());
        }
        let expression = self.aggregated(&node.expression)?;
        let name = match &node.expression.kind {
            _ if !node.alias.is_empty() => node.alias.clone(),
            Syntax::Name(parts) => parts.last().cloned().unwrap_or_default(),
            Syntax::Call { name, .. } => name.clone(),
            _ => String::new(),
        };
        let name = if name.is_empty() {
            expression.show()
        } else {
            name
        };
        Ok(vec![(name, expression, position)])
    }

    fn numbered(&self, node: &Node, items: &[Item]) -> Outcome<Option<Expression>> {
        let Syntax::Literal(Literal::Value(value)) = &node.kind else {
            return Ok(None);
        };
        let shown = match value {
            Value::Int(value) => {
                let place = usize::try_from(*value).ok().and_then(|n| n.checked_sub(1));
                if let Some((_, expression, _)) = place.and_then(|place| items.get(place)) {
                    return Ok(Some(expression.clone()));
                }
                value.to_string()
            }
            Value::Bool(_) => value.repr(),
            _ => return Ok(None),
        };
        let message = format!("There is no column {shown} in the select list");
        Err(self.fail(node.position, &message))
    }

    fn named(&self, node: &Node, items: &[Item]) -> Outcome<Option<Expression>> {
        let Syntax::Name(parts) = &node.kind else {
            return Ok(None);
        };
        let [wanted] = &parts[..] else {
            return Ok(None);
        };
        let mut found = items.iter().filter(|(name, _, _)| name == wanted);
        let Some((_, first, _)) = found.next() else {
            return Ok(None);
        };
        if found.any(|(_, other, _)| other != first) {
            return Err(self.fail(node.position, &format!("Ambiguous column: {wanted}")));
        }
        Ok(Some(first.clone()))
    }

    fn group(&mut self, node: &Node, items: &[Item]) -> Outcome<Expression> {
        let mut found = self.numbered(node, items)?;
        if found.is_none()
            && let Syntax::Name(parts) = &node.kind
            && self.sources.iter().all(|s| s.column(&parts[0]).is_none())
        {
            found = self.named(node, items)?;
        }
        let found = match found {
            Some(found) => found,
            None => self.bind(node)?,
        };
        if found.any(&Expression::is_aggregate) {
            let message = "GROUP BY cannot contain an aggregate";
            return Err(self.fail(node.position, message));
        }
        Ok(found)
    }

    fn ordering(&mut self, node: &syntax::Order, items: &[Item]) -> Outcome<Ordering> {
        let given = &node.expression;
        let found = match self.numbered(given, items)? {
            Some(found) => Some(found),
            None => self.named(given, items)?,
        };
        Ok(Ordering {
            expression: match found {
                Some(found) => found,
                None => self.aggregated(given)?,
            },
            descending: node.descending,
        })
    }

    fn count(&mut self, node: Option<&Node>, name: &str) -> Outcome<Option<i128>> {
        let Some(node) = node else { return Ok(None) };
        if node.any(&|part| matches!(part.kind, Syntax::Name(_))) {
            return Err(self.fail(node.position, &format!("{name} cannot use columns")));
        }
        let bound = self.bind(node)?;
        let problem = match bound.as_constant() {
            Some(Value::Null) if bound.ty.kind == Kind::Null || bound.ty.kind == Kind::Integer => {
                return Ok(None);
            }
            Some(Value::Int(value)) if *value >= 0 => return Ok(Some(*value)),
            Some(Value::Int(_)) => "cannot be negative",
            _ => "requires a whole number",
        };
        Err(self.fail(node.position, &format!("{name} {problem}")))
    }

    fn check_given(&self, source: &Source, given: &[String]) -> Outcome<()> {
        let table = &source.state.table;
        let optional = |id: &u64| table.defaults.contains_key(id) || table.sequences.contains(id);
        let absent = source.columns().iter().filter(|column| {
            let field = &column.field;
            let required = !field.nullable && !column.is_computed() && !optional(&field.id);
            required && !given.contains(&field.name)
        });
        let absent: Vec<_> = absent.map(Column::name).collect();
        if absent.is_empty() {
            return Ok(());
        }
        let message = format!("Missing values for {}: {}", source.name, absent.join(", "));
        Err(Failure::integrity(message))
    }

    fn settable<'s>(&self, source: &'s Source, name: &str, at: usize) -> Outcome<&'s Column> {
        match source.column(name) {
            None => Err(self.fail(at, &source.unknown(name))),
            Some(column) if column.is_computed() => {
                Err(self.fail(at, &format!("{name} is computed and cannot be set")))
            }
            Some(column) => Ok(column),
        }
    }

    pub fn insert(&mut self, node: &syntax::Insert) -> Outcome<Insert> {
        let (source, at) = (self.add_source(&node.table)?, node.table.position);
        let names = node.columns.clone().unwrap_or_else(|| {
            let stored = source.columns().iter().filter(|c| !c.is_computed());
            stored.map(|column| column.name().into()).collect()
        });
        let columns = names.iter().map(|name| self.settable(&source, name, at));
        let columns = columns.collect::<Outcome<Vec<_>>>()?;
        if names.iter().collect::<BTreeSet<_>>().len() != names.len() {
            return Err(self.fail(at, "A column is given twice"));
        }
        self.sources.clear();
        let mut rows = Vec::new();
        for values in &node.rows {
            if values.len() != columns.len() {
                let at = values.first().map_or(node.position, |value| value.position);
                let (wanted, found) = (columns.len(), values.len());
                let message = format!("Expected {wanted} values, found {found}");
                return Err(self.fail(at, &message));
            }
            let mut row = Assigned::new();
            for (column, value) in columns.iter().zip(values) {
                if !matches!(value.kind, Syntax::Default) {
                    let bound = self.bind(value)?;
                    let bound = self.assigned(value, bound, column)?;
                    row.push((column.name().into(), bound));
                }
            }
            let given: Vec<_> = row.iter().map(|(name, _)| name.clone()).collect();
            self.check_given(&source, &given)?;
            rows.push(row);
        }
        let mut select = None;
        if let Some(given) = &node.select {
            let mut binder = Binder::new(self.sql, self.database, self.parameters);
            let mut query = binder.select(given)?;
            if query.outputs.len() != columns.len() {
                let (wanted, found) = (columns.len(), query.outputs.len());
                let message = format!("Expected {wanted} columns, found {found}");
                return Err(self.fail(given.position, &message));
            }
            self.check_given(&source, &names)?;
            let at = Node {
                position: given.position,
                height: 0,
                kind: Syntax::Default,
            };
            for (column, output) in columns.iter().zip(&mut query.outputs) {
                output.expression = self.assigned(&at, output.expression.clone(), column)?;
            }
            select = Some(query);
        }
        drop(columns);
        self.sources = vec![source.clone()];
        let mut returning = Vec::new();
        for item in &node.returning {
            let aggregate = |part: &Node| match &part.kind {
                Syntax::Call { name, .. } => AGGREGATES.contains(&&name[..]),
                _ => false,
            };
            if item.expression.any(&aggregate) {
                let message = "RETURNING cannot contain an aggregate";
                return Err(self.fail(item.position, message));
            }
            for (name, expression, _) in self.item(item)? {
                returning.push(Output {
                    name,
                    nullable: self.nullable(&expression, &[]),
                    expression,
                });
            }
        }
        Ok(Insert {
            source,
            rows,
            select,
            columns: names,
            returning,
        })
    }

    pub fn update(&mut self, node: &syntax::Update) -> Outcome<Update> {
        let source = self.add_source(&node.table)?;
        let mut assigned = Assigned::new();
        for assignment in &node.assignments {
            let (name, at) = (&assignment.name, assignment.position);
            let column = self.settable(&source, name, at)?;
            if assigned.iter().any(|(other, _)| other == name) {
                return Err(self.fail(at, &format!("{name} is set twice")));
            }
            let value = &assignment.value;
            let bound = if matches!(value.kind, Syntax::Default) {
                let (table, id) = (&source.state.table, column.field.id);
                if table.sequences.contains(&id) {
                    let message = format!("{name} is automatic and has no default");
                    return Err(self.fail(value.position, &message));
                }
                let default = table.defaults.get(&id).cloned().unwrap_or(Value::Null);
                Expression::constant(column.shown(default), false)
            } else {
                self.bind(value)?
            };
            assigned.push((name.clone(), self.assigned(value, bound, column)?));
        }
        let names = assigned.iter().map(|(name, _)| name.clone()).collect();
        Ok(Update {
            query: self.targets(&source, assigned, node.filter.as_ref())?,
            source,
            assigned: names,
        })
    }

    pub fn delete(&mut self, node: &syntax::Delete) -> Outcome<Delete> {
        let source = self.add_source(&node.table)?;
        Ok(Delete {
            query: self.targets(&source, Vec::new(), node.filter.as_ref())?,
            source,
        })
    }

    fn targets(
        &mut self,
        source: &Source,
        assigned: Assigned,
        filter: Option<&Node>,
    ) -> Outcome<Query> {
        let output = |(name, expression), nullable| Output {
            name,
            expression,
            nullable,
        };
        let keys = source.state.key_columns.iter();
        let keys = keys.map(|c| output((c.name().into(), source.expression(c)), false));
        let assigned = assigned.into_iter().map(|given| output(given, true));
        let outputs = keys.chain(assigned).collect();
        Ok(Query {
            filters: self.filters(filter)?,
            sources: self.sources.clone(),
            outputs,
            ..Query::default()
        })
    }
}

fn join_rule(added: &Source, known: &[Arc<Source>]) -> String {
    let mut allowed: Vec<String> = Vec::new();
    for other in known {
        for (child, parent) in [(added, &**other), (&**other, added)] {
            for key in child.keys_to(parent) {
                let pairs = child.pairs(parent, key).into_iter();
                let pairs =
                    pairs.map(|(a, b)| format!("{}.{a} = {}.{b}", child.alias, parent.alias));
                let rule = pairs.collect::<Vec<_>>().join(" and ");
                if !allowed.contains(&rule) {
                    allowed.push(rule);
                }
            }
        }
    }
    let rule = format!("{} can only be joined on a foreign key", added.alias);
    if allowed.is_empty() {
        return format!("{rule}, and none links it to the earlier tables");
    }
    format!("{rule}: {}", allowed.join(" or "))
}

fn equalities<'a>(node: &'a Node, found: &mut Vec<(&'a Node, &'a Node)>) -> bool {
    let Syntax::Binary {
        operator,
        left,
        right,
    } = &node.kind
    else {
        return false;
    };
    let is_name = |node: &Node| matches!(node.kind, Syntax::Name(_));
    match *operator {
        "and" => equalities(left, found) && equalities(right, found),
        "=" if is_name(left) && is_name(right) => {
            found.push((left, right));
            true
        }
        _ => false,
    }
}

fn inner_where_required(edges: &mut [Edge]) {
    let inner = edges.iter().filter(|edge| !edge.outer);
    let mut required: BTreeSet<_> = inner.map(|edge| edge.left.clone()).collect();
    for edge in edges.iter_mut().rev() {
        edge.outer &= !required.contains(&edge.right);
        if !edge.outer {
            required.insert(edge.left.clone());
        }
    }
}

struct Slots<'a> {
    groups: &'a [Expression],
    aggregates: Vec<Expression>,
}

impl Slots<'_> {
    fn apply(&mut self, expression: &mut Expression) -> Bound<()> {
        if expression.as_constant().is_some() {
            return Ok(());
        }
        let mut place = self.groups.iter().position(|group| group == expression);
        if place.is_none() && expression.is_aggregate() {
            let known = self.aggregates.iter().position(|a| a == expression);
            place = Some(self.groups.len() + known.unwrap_or(self.aggregates.len()));
            if known.is_none() {
                self.aggregates.push(expression.clone());
            }
        }
        if let Some(place) = place {
            expression.node = Built::Slot(place, Ignored(expression.show()));
            return Ok(());
        }
        if matches!(expression.node, Built::Column { .. } | Built::Match { .. }) {
            return invalid(format!(
                "{} must be in GROUP BY or inside an aggregate",
                expression.show()
            ));
        }
        expression.change(&mut |part| self.apply(part))
    }
}
