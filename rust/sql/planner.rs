use std::sync::Arc;

use super::binder::{Edge, Ordering, Query, Source};
use super::expression::{
    Comparison, Expression, Kind, Node, accepted, compared, ordered, pattern_of,
};
use crate::catalog::Column;
use crate::codec::normal;
use crate::engine::KeyRange;
use crate::errors::Outcome;
use crate::sql::expression::Datum;
use crate::value::Value;

const MAX_RANGES: usize = 1000;
const CHEAP: f64 = 100.0;
const EQUAL: f64 = 0.05;
const RANGE: f64 = 0.3;
const PREFIX: f64 = 0.1;
const FOUND: f64 = 0.02;
const OTHER: f64 = 0.5;
const FETCH: f64 = 2.5;

#[derive(Clone)]
pub struct Access {
    pub source: Arc<Source>,
    pub index: Option<String>,
    pub ranges: Vec<Option<KeyRange>>,
    pub search: Option<String>,
    pub reverse: bool,
    condition: String,
    columns: Vec<String>,
    rows: f64,
    cost: f64,
}

pub struct Step {
    pub edge: Edge,
    pub source: Arc<Source>,
    pub to_parent: bool,
    pub filters: Vec<Expression>,
}

pub struct Plan {
    pub query: Query,
    pub access: Option<Access>,
    pub filters: Vec<Expression>,
    pub steps: Vec<Step>,
    pub last: Vec<Expression>,
    pub sorts: bool,
    cost: f64,
}

fn called(source: &Source) -> String {
    let (name, alias) = (&source.name, &source.alias);
    if name == alias || name.rsplit('.').next() == Some(alias) {
        return name.clone();
    }
    format!("{name} {alias}")
}

fn shown_filters(filters: &[Expression]) -> impl Iterator<Item = String> {
    filters
        .iter()
        .map(|filter| format!("  filter {}", filter.show()))
}

impl Access {
    fn show(&self) -> String {
        let (name, condition) = (called(&self.source), &self.condition);
        let path = self.index.as_deref();
        if self.search.is_some() {
            return format!("search {name} by {}: {condition}", path.unwrap_or_default());
        }
        let path = path.unwrap_or("primary key");
        let way = if self.reverse { " backwards" } else { "" };
        if condition.is_empty() {
            return format!("scan {name} by {path}{way}");
        }
        format!("read {name} by {path}{way}: {condition}")
    }
}

impl Plan {
    pub fn describe(&self) -> Vec<String> {
        let (query, mut lines) = (&self.query, Vec::new());
        lines.extend(self.access.iter().map(Access::show));
        lines.extend(shown_filters(&self.filters));
        for step in &self.steps {
            let edge = &step.edge;
            let way = if step.to_parent { "parent" } else { "children" };
            let join = if edge.outer { "left join" } else { "join" };
            let onward = step.source.alias == edge.right;
            let other = if onward { &edge.left } else { &edge.right };
            lines.push(format!(
                "{join} {}: {way} of {other} by {}.{}",
                called(&step.source),
                edge.child,
                edge.foreign_key
            ));
            lines.extend(shown_filters(&step.filters));
        }
        lines.extend(shown_filters(&self.last));
        if query.grouped {
            let keys: Vec<_> = query.groups.iter().map(Expression::show).collect();
            lines.push(if keys.is_empty() {
                "group all rows".into()
            } else {
                format!("group by {}", keys.join(", "))
            });
            let having = query.having.iter();
            lines.extend(having.map(|having| format!("  having {}", having.show())));
        }
        if self.sorts {
            let keys = query.order.iter().map(|ordering| {
                let way = if ordering.descending { " desc" } else { "" };
                format!("{}{way}", ordering.expression.show())
            });
            lines.push(format!("sort by {}", keys.collect::<Vec<_>>().join(", ")));
        }
        if query.distinct {
            lines.push("distinct".into());
        }
        if query.limit.is_some() || query.offset > 0 {
            let limit = query.limit.map_or("all".into(), |limit| limit.to_string());
            let offset = match query.offset {
                0 => String::new(),
                offset => format!(" offset {offset}"),
            };
            lines.push(format!("limit {limit}{offset}"));
        }
        if lines.is_empty() {
            lines.push("one row".into());
        }
        lines
    }
}

#[derive(Clone, Debug)]
struct Known {
    shown: Datum,
    stored: Datum,
}

fn stored(column: &Column, value: &Datum) -> Option<Known> {
    let field = column.stored();
    let shown = match value {
        Value::Decimal(number) if Kind::from(column.field.ty) == Kind::Integer => {
            Value::Int(number.to_int()?)
        }
        Value::Float(number) if Kind::from(column.field.ty) == Kind::Integer => {
            let whole = *number as i128;
            Value::Int(whole)
        }
        value => value.clone(),
    };
    if compared(&shown, value).is_ne() {
        return None;
    }
    let given = accepted(&field, column.read(shown.clone()).ok()?).ok()?;
    let stored = normal(&field, &given).ok()?;
    let same = compared(&stored, &given).is_eq();
    same.then_some(Known { shown, stored })
}

#[derive(Default)]
struct Limits {
    equal: Vec<(String, Vec<Known>)>,
    lower: Vec<(String, Known, bool)>,
    upper: Vec<(String, Known, bool)>,
    prefix: Vec<(String, String)>,
    matches: Vec<(String, String)>,
}

fn limit_of<'a>(
    limits: &'a [(String, Known, bool)],
    column: &str,
) -> Option<&'a (String, Known, bool)> {
    limits.iter().find(|(name, ..)| name == column)
}

impl Limits {
    fn equal(&self, column: &str) -> Option<&Vec<Known>> {
        let found = self.equal.iter().find(|(name, _)| name == column);
        found.map(|(_, values)| values)
    }

    fn equals(&mut self, column: &str, values: Vec<Known>) {
        match self.equal.iter_mut().find(|(name, _)| name == column) {
            Some((_, known)) if values.len() < known.len() => *known = values,
            Some(_) => {}
            None => self.equal.push((column.into(), values)),
        }
    }

    fn within(&mut self, name: &str, operator: Comparison, value: Known) {
        let inclusive = matches!(operator, Comparison::GreaterEqual | Comparison::LessEqual);
        let limits = match operator {
            Comparison::Equal => return self.equals(name, vec![value]),
            Comparison::Greater | Comparison::GreaterEqual => &mut self.lower,
            Comparison::Less | Comparison::LessEqual => &mut self.upper,
            Comparison::NotEqual => return,
        };
        if limit_of(limits, name).is_none() {
            limits.push((name.into(), value, inclusive));
        }
    }

    fn read(source: &Source, filters: &[Expression]) -> Outcome<Self> {
        let mut limits = Limits::default();
        let own = |expression: &Expression| match &expression.node {
            Node::Column {
                source: alias,
                name,
                ..
            } if *alias == source.alias => source.column(name).cloned(),
            _ => None,
        };
        for part in filters {
            match &part.node {
                Node::Match {
                    source: alias,
                    index,
                    text,
                    ..
                } if *alias == source.alias => {
                    limits.matches.push((index.clone(), text.clone()));
                }
                Node::IsNull(operand) => {
                    if let Some(column) = own(operand).filter(|c| c.field.nullable) {
                        let null = Known {
                            shown: Value::Null,
                            stored: Value::Null,
                        };
                        limits.equals(column.name(), vec![null]);
                    }
                }
                Node::Like {
                    operand,
                    pattern,
                    caseless: false,
                    ..
                } => {
                    if let (Some(column), Some(Value::String(pattern))) =
                        (own(operand), pattern.as_constant())
                    {
                        let prefix = pattern_of(pattern, false)?.prefix;
                        let known = limits.prefix.iter().any(|(n, _)| n == column.name());
                        if !prefix.is_empty() && column.mask.is_empty() && !known {
                            limits.prefix.push((column.name().into(), prefix));
                        }
                    }
                }
                Node::In(tests) => {
                    let constants = tests.iter().map(|test| test.right.as_constant());
                    let Some(constants) = constants.collect::<Option<Vec<_>>>() else {
                        continue;
                    };
                    let Some(column) = own(&tests[0].left) else {
                        continue;
                    };
                    let given = constants.into_iter().filter(|value| !value.is_null());
                    let mut values: Vec<_> = given.filter_map(|v| stored(&column, v)).collect();
                    let ty = column.shown_type();
                    let order = |a: &Known, b: &Known| {
                        let order = ordered(&ty, &a.shown, &b.shown);
                        order.unwrap_or(std::cmp::Ordering::Equal)
                    };
                    values.reverse();
                    values.sort_by(order);
                    values.dedup_by(|a, b| order(a, b).is_eq());
                    if !values.is_empty() {
                        limits.equals(column.name(), values);
                    }
                }
                Node::Compare(test) => {
                    let turned = test.left.as_constant().is_some();
                    let (left, right, operator) = if turned {
                        (&test.right, &test.left, test.operator.flipped())
                    } else {
                        (&test.left, &test.right, test.operator)
                    };
                    let value = right.as_constant().filter(|value| !value.is_null());
                    if let (Some(column), Some(value)) = (own(left), value)
                        && let Some(value) = stored(&column, value)
                    {
                        limits.within(column.name(), operator, value);
                    }
                }
                _ => {}
            }
        }
        Ok(limits)
    }

    fn fixed(&self) -> Vec<&str> {
        let single = self.equal.iter().filter(|(_, values)| values.len() == 1);
        single.map(|(name, _)| name.as_str()).collect()
    }
}

struct Path {
    index: Option<String>,
    indexed: usize,
    columns: Vec<String>,
    unique: bool,
    covered: bool,
}

fn estimated(source: &Source) -> Outcome<f64> {
    Ok(source.table.stored_rows()? as f64)
}

fn accesses(source: &Arc<Source>, limits: &Limits, needed: &[String]) -> Outcome<Vec<Access>> {
    let total = estimated(source)?.max(1.0);
    let mut found = Vec::new();
    let mut paths = vec![Path {
        index: None,
        indexed: source.key.len(),
        columns: source.key.clone(),
        unique: true,
        covered: true,
    }];
    for index in &source.state.indexes {
        if index
            .indexed
            .iter()
            .any(|c| source.hidden.iter().any(|name| name == c.name()))
        {
            continue;
        }
        if !index.text {
            paths.push(Path {
                index: Some(index.name.clone()),
                indexed: index.indexed.len(),
                columns: index.fields.iter().map(|c| c.name().into()).collect(),
                unique: index.unique,
                covered: !source.guarded && needed.iter().all(|name| index.covers(name)),
            });
            continue;
        }
        for (_, text) in limits
            .matches
            .iter()
            .filter(|(name, _)| *name == index.name)
        {
            let rows = (total * FOUND).max(1.0);
            found.push(Access {
                source: source.clone(),
                index: Some(index.name.clone()),
                ranges: vec![None],
                search: Some(text.clone()),
                reverse: false,
                condition: Value::String(text.as_str().into()).repr(),
                columns: Vec::new(),
                rows,
                cost: rows * FETCH,
            });
        }
    }
    let made = paths
        .into_iter()
        .map(|path| access(source, limits, path, total));
    found.extend(made);
    Ok(found)
}

fn product(chosen: &[&Vec<Known>]) -> Vec<Vec<Datum>> {
    let mut found = vec![Vec::new()];
    for values in chosen {
        let longer = found.iter().flat_map(|exact: &Vec<Datum>| {
            values.iter().map(|value| {
                let mut longer = exact.clone();
                longer.push(value.stored.clone());
                longer
            })
        });
        found = longer.collect();
    }
    found
}

fn access(source: &Arc<Source>, limits: &Limits, path: Path, total: f64) -> Access {
    let mut chosen: Vec<&Vec<Known>> = Vec::new();
    let (mut shown, mut count) = (Vec::new(), 1);
    for column in &path.columns {
        let Some(values) = limits.equal(column) else {
            break;
        };
        if count * values.len() > MAX_RANGES {
            break;
        }
        count *= values.len();
        chosen.push(values);
        shown.push(shown_values(source, column, values));
    }
    let mut share = EQUAL.powi(chosen.len() as i32) * count as f64;
    let (mut low, mut high, mut prefix) = (None, None, None);
    if let Some(column) = path.columns.get(chosen.len()) {
        low = limit_of(&limits.lower, column);
        high = limit_of(&limits.upper, column);
        prefix = limits.prefix.iter().find(|(name, _)| name == column);
        if let Some((_, prefix)) = prefix {
            let text = Value::String(format!("{prefix}%").into()).repr();
            shown.push(format!("{column} like {text}"));
            share *= PREFIX;
        } else {
            for (operator, bound) in [(">", low), ("<", high)] {
                if let Some((_, value, inclusive)) = bound {
                    let equal = if *inclusive { "=" } else { "" };
                    let text = shown_value(source, column, value);
                    shown.push(format!("{column} {operator}{equal} {text}"));
                    share *= RANGE;
                }
            }
        }
    }
    let ranges = product(&chosen).into_iter().map(|exact| {
        if let Some((_, prefix)) = prefix {
            return Some(KeyRange::starts_with(&exact, prefix));
        }
        let bound = |limit: Option<&(String, Known, bool)>| {
            let mut values = exact.clone();
            values.extend(limit.map(|(_, value, _)| value.stored.clone()));
            (!values.is_empty()).then_some(values)
        };
        let (lower, upper) = (bound(low), bound(high));
        (lower.is_some() || upper.is_some()).then(|| KeyRange {
            lower,
            upper,
            lower_inclusive: low.is_none_or(|(_, _, inclusive)| *inclusive),
            upper_inclusive: high.is_none_or(|(_, _, inclusive)| *inclusive),
        })
    });
    let count = count as f64;
    let single = path.unique && chosen.len() >= path.indexed;
    let rows = if single {
        count
    } else {
        (total * share).max(1.0)
    };
    let rows = rows.min(total);
    let each = if path.covered { 1.0 } else { FETCH };
    Access {
        source: source.clone(),
        index: path.index,
        ranges: ranges.collect(),
        search: None,
        reverse: false,
        condition: shown.join(" and "),
        columns: path.columns,
        rows,
        cost: rows * each + count,
    }
}

fn shown_value(source: &Source, column: &str, value: &Known) -> String {
    let ty = source.column(column).map(Column::shown_type);
    let ty = ty.unwrap_or_else(|| Kind::Null.into());
    Expression::typed(ty, value.shown.clone(), false).show()
}

fn shown_values(source: &Source, column: &str, values: &[Known]) -> String {
    if let [value] = values {
        if value.shown.is_null() {
            return format!("{column} is null");
        }
        return format!("{column} = {}", shown_value(source, column, value));
    }
    let texts = values
        .iter()
        .map(|value| shown_value(source, column, value));
    let texts: Vec<_> = texts.collect();
    format!("{column} in ({})", texts.join(", "))
}

fn direction(order: &[Ordering], access: &Access, fixed: &[&str]) -> Option<bool> {
    let columns = access.columns.iter().map(String::as_str);
    let mut remaining = columns.filter(|name| !fixed.contains(name)).peekable();
    let mut seen = fixed.to_vec();
    let mut direction = None;
    for ordering in order {
        let (alias, name) = match &ordering.expression.node {
            Node::Const(..) => continue,
            Node::Column { source, name, .. } => (source, name.as_str()),
            _ => return None,
        };
        if *alias != access.source.alias {
            return None;
        }
        let complete = !access.columns.is_empty() && remaining.peek().is_none();
        if seen.contains(&name) || complete {
            continue;
        }
        let turned = direction.is_some_and(|known| known != ordering.descending);
        if remaining.next() != Some(name) || turned {
            return None;
        }
        direction = Some(ordering.descending);
        seen.push(name);
    }
    Some(direction.unwrap_or(false))
}

fn share(part: &Expression) -> f64 {
    match &part.node {
        Node::Compare(test) => match test.operator {
            Comparison::Equal => EQUAL,
            Comparison::NotEqual => 1.0 - EQUAL,
            _ => RANGE,
        },
        Node::In(tests) => (EQUAL * tests.len() as f64).min(1.0),
        Node::Like { .. } => PREFIX,
        Node::Match { .. } => FOUND,
        Node::IsNull(_) => EQUAL,
        _ => OTHER,
    }
}

fn shares(parts: &[Expression]) -> f64 {
    parts.iter().map(share).product()
}

fn core(query: &Query) -> Vec<&Arc<Source>> {
    let mut core: Vec<_> = query.sources.first().into_iter().collect();
    for edge in query.edges.iter().filter(|edge| !edge.outer) {
        if core.iter().any(|source| source.alias == edge.left) {
            core.push(query.source(&edge.right));
        }
    }
    core
}

fn uses_only(expression: &Expression, known: &[String]) -> bool {
    !expression.any(&|part| match &part.node {
        Node::Column { source, .. } | Node::Match { source, .. } => !known.contains(source),
        _ => false,
    })
}

fn visible(source: &Arc<Source>) -> Outcome<Option<Access>> {
    if !source.guarded {
        return Ok(None);
    }
    let Some(keys) = source.table.reachable(MAX_RANGES)? else {
        return Ok(None);
    };
    let count = keys.len() as f64;
    Ok(Some(Access {
        source: source.clone(),
        index: None,
        ranges: keys
            .into_iter()
            .map(|key| Some(KeyRange::prefix(key)))
            .collect(),
        search: None,
        reverse: false,
        condition: "visible rows".into(),
        columns: source.key.clone(),
        rows: count,
        cost: count * 2.0,
    }))
}

pub fn plans(query: &Query) -> Outcome<Vec<Plan>> {
    let mut found = ordinary(query)?;
    found.extend(visible_plans(query)?);
    Ok(found)
}

fn visible_plans(query: &Query) -> Outcome<Vec<Plan>> {
    let filters = query.filters.iter().cloned();
    let (safe, last): (Vec<_>, Vec<_>) = filters.partition(Expression::is_safe);
    let mut found = Vec::new();
    for source in core(query) {
        if let Some(access) = visible(source)? {
            found.push(joined(query, access, &safe, &last, &[])?);
        }
    }
    Ok(found)
}

fn ordinary(query: &Query) -> Outcome<Vec<Plan>> {
    let filters = query.filters.iter().cloned();
    let (safe, last): (Vec<_>, Vec<_>) = filters.partition(Expression::is_safe);
    if query.sources.is_empty() {
        return Ok(vec![Plan {
            query: query.clone(),
            access: None,
            filters: safe,
            steps: Vec::new(),
            last,
            sorts: !query.order.is_empty(),
            cost: 1.0,
        }]);
    }
    let needed = query.columns();
    let mut found = Vec::new();
    for source in core(query) {
        let limits = Limits::read(source, &query.filters)?;
        for access in accesses(source, &limits, &needed[query.place(&source.alias)])? {
            found.push(joined(query, access, &safe, &last, &limits.fixed())?);
        }
    }
    Ok(found)
}

fn joined(
    query: &Query,
    mut access: Access,
    safe: &[Expression],
    last: &[Expression],
    fixed: &[&str],
) -> Outcome<Plan> {
    let direction = if query.grouped {
        None
    } else {
        direction(&query.order, &access, fixed)
    };
    let mut known = vec![access.source.alias.clone()];
    let mut waiting = safe.to_vec();
    let mut ready = |known: &[String]| {
        let parts = std::mem::take(&mut waiting).into_iter();
        let (found, left) = parts.partition(|part| uses_only(part, known));
        waiting = left;
        let found: Vec<Expression> = found;
        found
    };
    let filters = ready(&known);
    let total = estimated(&access.source)?.max(1.0);
    let mut rows = access.rows.min(total * shares(&filters));
    let mut cost = access.cost;
    let (mut edges, mut steps) = (query.edges.clone(), Vec::new());
    while !edges.is_empty() {
        let mut best: Option<(f64, usize)> = None;
        for (i, edge) in edges.iter().enumerate() {
            let onward = known.contains(&edge.left);
            if onward || known.contains(&edge.right) && !edge.outer {
                let fan = fan(query, edge, &known)?;
                if best.is_none_or(|(least, _)| fan < least) {
                    best = Some((fan, i));
                }
            }
        }
        let Some((fan, place)) = best else { break };
        let edge = edges.remove(place);
        let onward = known.contains(&edge.left);
        let alias = if onward { &edge.right } else { &edge.left };
        known.push(alias.clone());
        cost += rows * (1.0 + fan * FETCH);
        rows *= fan;
        let filters = ready(&known);
        rows *= shares(&filters);
        steps.push(Step {
            source: query.source(alias).clone(),
            to_parent: *alias == edge.parent,
            edge,
            filters,
        });
    }
    let sorts = !query.order.is_empty() && direction.is_none();
    if sorts {
        cost += rows * (rows + 2.0).log2();
    } else if let Some(limit) = query.limit.filter(|_| !query.grouped) {
        let wanted = limit.saturating_add(query.offset) as f64;
        cost *= (wanted / rows.max(1.0)).min(1.0);
    }
    if direction == Some(true) {
        access.ranges.reverse();
        access.reverse = true;
    }
    Ok(Plan {
        query: query.clone(),
        access: Some(access),
        filters,
        steps,
        last: last.to_vec(),
        sorts,
        cost,
    })
}

fn fan(query: &Query, edge: &Edge, known: &[String]) -> Outcome<f64> {
    if known.contains(&edge.child) {
        return Ok(1.0);
    }
    let parents = estimated(query.source(&edge.parent))?.max(1.0);
    Ok(estimated(query.source(&edge.child))? / parents)
}

pub fn plan(query: &Query) -> Outcome<Plan> {
    let cheaper = |best: Plan, plan: Plan| if plan.cost < best.cost { plan } else { best };
    let ordinary = ordinary(query)?.into_iter().reduce(cheaper);
    let best = ordinary.ok_or_else(|| crate::errors::Failure::data("The statement has no plan"))?;
    if best.cost <= CHEAP {
        return Ok(best);
    }
    Ok(visible_plans(query)?.into_iter().fold(best, cheaper))
}
