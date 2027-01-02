use super::expression::{
    AGGREGATES, Bound, Comparison, Expression, Kind, Node as Built, Refused, Test, Type, adapted,
    aggregate, arithmetic, cast, compare, condition, function, invalid, like, logic, negate,
    unified,
};
use super::parser::located;
use super::syntax::{Kind as Syntax, Literal, Node};
use crate::catalog::Column;
use crate::errors::{Failure, Outcome};
use crate::value::Value;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Aggregating {
    No,
    Allowed,
    Inside,
}

pub trait Scope {
    fn sql(&self) -> &str;

    fn aggregating(&mut self) -> &mut Aggregating;

    fn parameter(&self, position: usize, index: usize) -> Outcome<Value<'static>>;

    fn column(&self, node: &Node, parts: &[String]) -> Outcome<Expression>;

    fn matching(&mut self, _: &[Node], _: bool) -> Bound<Expression> {
        invalid("match is not allowed here")
    }

    fn now(&self) -> Bound<Expression> {
        invalid("now is not allowed here")
    }

    fn fail(&self, position: usize, message: &str) -> Failure {
        located(self.sql(), position, message)
    }

    fn checked<T>(&self, position: usize, made: Bound<T>) -> Outcome<T> {
        made.map_err(|e| match e {
            Refused::Invalid(message) => self.fail(position, &message),
            Refused::Failed(e) => e,
        })
    }

    fn aggregated(&mut self, node: &Node) -> Outcome<Expression> {
        let previous = std::mem::replace(self.aggregating(), Aggregating::Allowed);
        let made = self.bind(node);
        *self.aggregating() = previous;
        made
    }

    fn bind(&mut self, node: &Node) -> Outcome<Expression> {
        let made = self.bound(node);
        Ok(self.checked(node.position, made)?.folded())
    }

    fn bind_all(&mut self, nodes: &[Node]) -> Outcome<Vec<Expression>> {
        nodes.iter().map(|node| self.bind(node)).collect()
    }

    fn bound(&mut self, node: &Node) -> Bound<Expression> {
        let boolean = |node| Expression::new(Kind::Bool, node);
        Ok(match &node.kind {
            Syntax::Literal(Literal::Value(value)) => Expression::constant(value.clone(), true),
            Syntax::Literal(Literal::Invalid(message)) => {
                return Err(Failure::data(message).into());
            }
            Syntax::Parameter(index) => {
                Expression::constant(self.parameter(node.position, *index)?, false)
            }
            Syntax::Name(parts) => self.column(node, parts)?,
            Syntax::Not(operand) => {
                let operand = condition("NOT", self.bind(operand)?)?;
                boolean(Built::Not(Box::new(operand)))
            }
            Syntax::Negate(operand) => negate(self.bind(operand)?)?,
            Syntax::Binary {
                operator,
                left,
                right,
            } => {
                let (left, right) = (self.bind(left)?, self.bind(right)?);
                match (*operator, Comparison::read(operator)) {
                    ("and" | "or", _) => logic(*operator == "or", left, right)?,
                    (_, Some(operator)) => {
                        boolean(Built::Compare(Box::new(compare(operator, left, right)?)))
                    }
                    (operator, None) => arithmetic(operator, left, right)?,
                }
            }
            Syntax::IsNull(operand) => boolean(Built::IsNull(Box::new(self.bind(operand)?))),
            Syntax::In(operand, items) => {
                let value = self.bind(operand)?;
                let tests = items.iter().map(|item| {
                    let item = self.bind(item)?;
                    compare(Comparison::Equal, value.clone(), item)
                });
                boolean(Built::In(tests.collect::<Bound<Vec<Test>>>()?))
            }
            Syntax::Like {
                operand,
                pattern,
                caseless,
            } => like(self.bind(operand)?, self.bind(pattern)?, *caseless)?,
            Syntax::Case {
                operand,
                branches,
                otherwise,
            } => self.case(operand.as_deref(), branches, otherwise.as_deref())?,
            Syntax::Cast(operand, target) => cast(self.bind(operand)?, target)?,
            Syntax::Call {
                name,
                arguments,
                distinct,
            } => self.call(name, arguments, *distinct)?,
            Syntax::Default => return invalid("DEFAULT is only allowed as a whole value"),
            Syntax::Star(_) => return invalid("* is not allowed here"),
        })
    }

    fn case(
        &mut self,
        operand: Option<&Node>,
        branches: &[(Node, Node)],
        otherwise: Option<&Node>,
    ) -> Bound<Expression> {
        let operand = operand.map(|node| self.bind(node)).transpose()?;
        let mut conditions = Vec::new();
        for (when, _) in branches {
            let when = self.bind(when)?;
            conditions.push(match &operand {
                None => condition("WHEN", when)?,
                Some(operand) => {
                    let same = compare(Comparison::Equal, operand.clone(), when)?;
                    Expression::new(Kind::Bool, Built::Compare(Box::new(same)))
                }
            });
        }
        let mut results = Vec::new();
        for (_, then) in branches {
            results.push(self.bind(then)?);
        }
        results.push(match otherwise {
            None => Expression::constant(Value::Null, false),
            Some(node) => self.bind(node)?,
        });
        let (ty, mut results) = unified("CASE", results)?;
        let last = results.pop();
        let last = last.unwrap_or_else(|| Expression::constant(Value::Null, false));
        let node = Built::Case {
            branches: conditions.into_iter().zip(results).collect(),
            otherwise: Box::new(last),
        };
        Ok(Expression::new(ty, node))
    }

    fn call(&mut self, name: &str, arguments: &[Node], distinct: bool) -> Bound<Expression> {
        if name == "match" {
            return self.matching(arguments, distinct);
        }
        if name == "now" {
            if !arguments.is_empty() {
                return invalid("now takes no arguments");
            }
            return self.now();
        }
        if !AGGREGATES.contains(&name) {
            if distinct {
                return invalid(format!("{name} does not allow DISTINCT"));
            }
            return function(name, self.bind_all(arguments)?);
        }
        let place = match self.aggregating() {
            Aggregating::Allowed => None,
            Aggregating::Inside => Some("inside another aggregate"),
            Aggregating::No => Some("here"),
        };
        if let Some(place) = place {
            return invalid(format!("{name} is not allowed {place}"));
        }
        let [argument] = arguments else {
            return invalid(format!("{name} requires one argument"));
        };
        if matches!(argument.kind, Syntax::Star(_)) {
            return aggregate(name, None, false);
        }
        *self.aggregating() = Aggregating::Inside;
        let bound = self.bind(argument);
        *self.aggregating() = Aggregating::Allowed;
        aggregate(name, Some(bound?), distinct)
    }

    fn assigned(&self, node: &Node, value: Expression, column: &Column) -> Outcome<Expression> {
        self.checked(node.position, assigned(value, column))
    }
}

fn assigned(value: Expression, column: &Column) -> Bound<Expression> {
    let name = &column.field.name;
    let target = column.shown_type();
    let value = adapted(value, &target)?;
    if value.is_null_constant() && !column.field.nullable {
        return Err(Failure::integrity(format!("{name} cannot be null")).into());
    }
    let given = value.ty.kind;
    let wider = given == Kind::Integer && matches!(target.kind, Kind::Decimal | Kind::Float);
    if given != Kind::Null && given != target.kind && !wider {
        let ty = column.field.ty;
        let given = &value.ty;
        return invalid(format!("{name} requires {ty}, not {given}; CAST it"));
    }
    Ok(value)
}

pub fn missing<'a>(kind: &str, name: &str, known: impl IntoIterator<Item = &'a str>) -> String {
    let mut wanted = name.strip_prefix("public.").unwrap_or(name);
    if kind == "column" {
        wanted = name.rsplit('.').next().unwrap_or(name);
    }
    let folded = crate::text::casefold(wanted);
    for other in known {
        if other != wanted && crate::text::casefold(other) == folded {
            return format!(
                "No such {kind}: {name}. Names are case sensitive; did you mean {other}?"
            );
        }
    }
    format!("No such {kind}: {name}")
}

impl Column {
    pub fn shown_type(&self) -> Type {
        if self.mask.is_empty() {
            return Kind::from(self.field.ty).into();
        }
        Type {
            kind: Kind::String,
            mask: self.mask.as_str().into(),
        }
    }
}
