//! Conditions, made ready to run: names become column positions and types are
//! checked once, before any row is read.

use std::cmp::Ordering;

use crate::ast::{AggregateFunction, Column, ColumnName, CompareOp, Expr, MathOp};
use crate::error::{Error, Result};
use crate::value::{DataType, Value};

/// A table that the names in an expression may refer to. A query works on one
/// long row: the columns of its first table, then of its second, and so on.
pub struct ScopeTable<'a> {
    pub name: &'a str,
    pub columns: &'a [Column],
}

#[derive(Clone, PartialEq)]
pub enum Bound {
    /// Position in the long row.
    Column(usize),
    Literal(Value),
    Math(Box<Bound>, Vec<(MathOp, Bound)>),
    Compare(Box<Bound>, CompareOp, Box<Bound>),
    IsNull {
        expr: Box<Bound>,
        negated: bool,
    },
    Like {
        expr: Box<Bound>,
        pattern: Box<Bound>,
        negated: bool,
    },
    In {
        expr: Box<Bound>,
        list: Vec<Bound>,
        negated: bool,
    },
    Between {
        expr: Box<Bound>,
        low: Box<Bound>,
        high: Box<Bound>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Bound>>,
        branches: Vec<(Bound, Bound)>,
        /// NULL if there was no ELSE.
        otherwise: Box<Bound>,
        /// Some results are INT and some FLOAT, so make all of them FLOAT.
        to_float: bool,
    },
    Not(Box<Bound>),
    And(Vec<Bound>),
    Or(Vec<Bound>),
}

pub fn column_index(name: &str, columns: &[Column]) -> Result<usize> {
    columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| Error::Query(format!("no column \"{name}\"")))
}

/// Finds a column's position in the long row, and its type.
pub fn resolve(name: &ColumnName, scope: &[ScopeTable]) -> Result<(usize, DataType)> {
    if let Some(table) = &name.table
        && !scope.iter().any(|t| t.name == table)
    {
        return Err(Error::Query(format!("no table \"{table}\" in this query")));
    }
    let mut found = None;
    let mut position = 0;
    for table in scope {
        let searched = name.table.as_ref().is_none_or(|t| t == table.name);
        for column in table.columns {
            if searched && column.name == name.name {
                if found.is_some() {
                    return Err(Error::Query(format!(
                        "column \"{0}\" is in several tables; write table.{0}",
                        name.name
                    )));
                }
                found = Some((position, column.data_type));
            }
            position += 1;
        }
    }
    found.ok_or_else(|| Error::Query(format!("no column \"{}\"", name.name)))
}

/// Binds an expression that must not contain aggregates. Returns its type too;
/// `None` is the type of a bare NULL.
pub fn bind(expr: &Expr, scope: &[ScopeTable]) -> Result<(Bound, Option<DataType>)> {
    let aggregates = None;
    Binder { scope, aggregates }.bind(expr)
}

/// The same for a condition.
pub fn bind_bool(expr: &Expr, scope: &[ScopeTable]) -> Result<Bound> {
    let aggregates = None;
    Binder { scope, aggregates }.bind_bool(expr)
}

#[derive(PartialEq)]
pub struct Aggregate {
    pub function: AggregateFunction,
    pub distinct: bool,
    /// `None` for COUNT(*).
    pub argument: Option<Bound>,
}

pub struct Binder<'a> {
    pub scope: &'a [ScopeTable<'a>],
    /// The aggregates found so far, or `None` where they are not allowed. Each
    /// becomes a column after the last one of the long row.
    pub aggregates: Option<Vec<Aggregate>>,
}

impl Binder<'_> {
    /// Returns the type too; `None` is the type of a bare NULL.
    pub fn bind(&mut self, expr: &Expr) -> Result<(Bound, Option<DataType>)> {
        let bool_type = Some(DataType::Bool);
        Ok(match expr {
            Expr::Column(name) => {
                let (position, data_type) = resolve(name, self.scope)?;
                (Bound::Column(position), Some(data_type))
            }
            Expr::Literal(v) => (Bound::Literal(v.clone()), v.data_type()),
            Expr::Parameter(n) => {
                return Err(Error::Query(format!("no value for ${n}")));
            }
            Expr::Aggregate {
                function,
                distinct,
                argument,
            } => self.bind_aggregate(*function, *distinct, argument.as_deref())?,
            Expr::Math(first, rest) => {
                let (first, mut data_type) = self.bind_number(first)?;
                let mut bound = Vec::new();
                for (op, part) in rest {
                    let (part, part_type) = self.bind_number(part)?;
                    bound.push((*op, part));
                    data_type = number_type(data_type, part_type);
                }
                (Bound::Math(Box::new(first), bound), data_type)
            }
            Expr::Compare(left, op, right) => {
                let (left, left_type) = self.bind(left)?;
                let (right, right_type) = self.bind(right)?;
                check_comparable(left_type, right_type)?;
                (
                    Bound::Compare(Box::new(left), *op, Box::new(right)),
                    bool_type,
                )
            }
            Expr::IsNull { expr, negated } => {
                let expr = Box::new(self.bind(expr)?.0);
                let negated = *negated;
                (Bound::IsNull { expr, negated }, bool_type)
            }
            Expr::Like {
                expr,
                pattern,
                negated,
            } => (
                Bound::Like {
                    expr: Box::new(self.bind_text(expr)?),
                    pattern: Box::new(self.bind_text(pattern)?),
                    negated: *negated,
                },
                bool_type,
            ),
            Expr::In {
                expr,
                list,
                negated,
            } => {
                let (expr, data_type) = self.bind(expr)?;
                let mut bound = Vec::new();
                for item in list {
                    let (item, item_type) = self.bind(item)?;
                    check_comparable(data_type, item_type)?;
                    bound.push(item);
                }
                let expr = Box::new(expr);
                let (list, negated) = (bound, *negated);
                (
                    Bound::In {
                        expr,
                        list,
                        negated,
                    },
                    bool_type,
                )
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let (expr, data_type) = self.bind(expr)?;
                let (low, low_type) = self.bind(low)?;
                let (high, high_type) = self.bind(high)?;
                check_comparable(data_type, low_type)?;
                check_comparable(data_type, high_type)?;
                let bound = Bound::Between {
                    expr: Box::new(expr),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated: *negated,
                };
                (bound, bool_type)
            }
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => self.bind_case(operand.as_deref(), branches, otherwise.as_deref())?,
            Expr::Not(e) => (Bound::Not(Box::new(self.bind_bool(e)?)), bool_type),
            Expr::And(parts) => (Bound::And(self.bind_all(parts)?), bool_type),
            Expr::Or(parts) => (Bound::Or(self.bind_all(parts)?), bool_type),
        })
    }

    fn bind_number(&mut self, expr: &Expr) -> Result<(Bound, Option<DataType>)> {
        match self.bind(expr)? {
            (_, Some(other @ (DataType::Text | DataType::Bool))) => {
                Err(Error::Query(format!("cannot calculate with {other}")))
            }
            number => Ok(number),
        }
    }

    fn bind_text(&mut self, expr: &Expr) -> Result<Bound> {
        match self.bind(expr)? {
            (bound, None | Some(DataType::Text)) => Ok(bound),
            (_, Some(other)) => Err(Error::Query(format!("LIKE needs TEXT, got {other}"))),
        }
    }

    fn bind_case(
        &mut self,
        operand: Option<&Expr>,
        branches: &[(Expr, Expr)],
        otherwise: Option<&Expr>,
    ) -> Result<(Bound, Option<DataType>)> {
        let operand = operand.map(|o| self.bind(o)).transpose()?;
        let mut types = Vec::new();
        let mut bound = Vec::new();
        for (when, then) in branches {
            let when = match &operand {
                None => self.bind_bool(when)?,
                Some((_, data_type)) => {
                    let (when, when_type) = self.bind(when)?;
                    check_comparable(*data_type, when_type)?;
                    when
                }
            };
            let (then, then_type) = self.bind(then)?;
            types.push(then_type);
            bound.push((when, then));
        }
        let otherwise = match otherwise {
            None => Bound::Literal(Value::Null),
            Some(expr) => {
                let (expr, data_type) = self.bind(expr)?;
                types.push(data_type);
                expr
            }
        };
        let data_type = types.iter().copied().fold(None, number_type);
        for other in types.iter().flatten() {
            if let Some(data_type) = data_type
                && !comparable(data_type, *other)
            {
                return Err(Error::Query(format!(
                    "CASE cannot give both {data_type} and {other}"
                )));
            }
        }
        let is_int = |t: &Option<DataType>| *t == Some(DataType::Int);
        let case = Bound::Case {
            operand: operand.map(|(operand, _)| Box::new(operand)),
            branches: bound,
            otherwise: Box::new(otherwise),
            to_float: data_type == Some(DataType::Float) && types.iter().any(is_int),
        };
        Ok((case, data_type))
    }

    /// Binds a condition.
    pub fn bind_bool(&mut self, expr: &Expr) -> Result<Bound> {
        match self.bind(expr)? {
            (bound, None | Some(DataType::Bool)) => Ok(bound),
            (_, Some(other)) => Err(Error::Query(format!(
                "a condition must be BOOL, this one is {other}"
            ))),
        }
    }

    fn bind_all(&mut self, parts: &[Expr]) -> Result<Vec<Bound>> {
        parts.iter().map(|p| self.bind_bool(p)).collect()
    }

    fn bind_aggregate(
        &mut self,
        function: AggregateFunction,
        distinct: bool,
        argument: Option<&Expr>,
    ) -> Result<(Bound, Option<DataType>)> {
        // While it is taken out, an aggregate inside this one is an error.
        let Some(mut aggregates) = self.aggregates.take() else {
            return Err(Error::Query(format!(
                "{function} cannot be used here; to filter groups, use HAVING"
            )));
        };
        let (argument, argument_type) = match (argument, function) {
            (None, _) => (None, None),
            (Some(expr), AggregateFunction::Sum | AggregateFunction::Avg) => {
                let (bound, data_type) = self.bind_number(expr)?;
                (Some(bound), data_type)
            }
            (Some(expr), _) => {
                let (bound, data_type) = self.bind(expr)?;
                (Some(bound), data_type)
            }
        };
        let data_type = match function {
            AggregateFunction::Count => Some(DataType::Int),
            AggregateFunction::Avg => Some(DataType::Float),
            _ => argument_type,
        };
        let aggregate = Aggregate {
            function,
            distinct,
            argument,
        };
        // The same one in SELECT and ORDER BY is worked out once.
        let known = aggregates.iter().position(|a| *a == aggregate);
        let i = known.unwrap_or(aggregates.len());
        if known.is_none() {
            aggregates.push(aggregate);
        }
        self.aggregates = Some(aggregates);
        let width: usize = self.scope.iter().map(|t| t.columns.len()).sum();
        Ok((Bound::Column(width + i), data_type))
    }
}

/// FLOAT if one of them is, otherwise the first that is known.
pub fn number_type(a: Option<DataType>, b: Option<DataType>) -> Option<DataType> {
    match (a, b) {
        (Some(DataType::Float), _) | (_, Some(DataType::Float)) => Some(DataType::Float),
        (a, b) => a.or(b),
    }
}

fn check_comparable(a: Option<DataType>, b: Option<DataType>) -> Result<()> {
    match (a, b) {
        (Some(a), Some(b)) if !comparable(a, b) => {
            Err(Error::Query(format!("cannot compare {a} with {b}")))
        }
        _ => Ok(()),
    }
}

fn comparable(a: DataType, b: DataType) -> bool {
    let numeric = |t| matches!(t, DataType::Int | DataType::Float);
    a == b || (numeric(a) && numeric(b))
}

impl Bound {
    /// Takes `a AND b AND c` apart. A row passes if it passes every part.
    pub fn into_parts(self) -> Vec<Bound> {
        match self {
            Bound::And(parts) => parts.into_iter().flat_map(Bound::into_parts).collect(),
            other => vec![other],
        }
    }

    /// The expressions directly inside this one.
    pub fn parts(&self) -> Vec<&Bound> {
        match self {
            Bound::Column(_) | Bound::Literal(_) => Vec::new(),
            Bound::Math(first, rest) => {
                let rest = rest.iter().map(|(_, part)| part);
                std::iter::once(&**first).chain(rest).collect()
            }
            Bound::Compare(left, _, right) => vec![left, right],
            Bound::IsNull { expr, .. } | Bound::Not(expr) => vec![expr],
            Bound::Like { expr, pattern, .. } => vec![expr, pattern],
            Bound::In { expr, list, .. } => std::iter::once(&**expr).chain(list).collect(),
            Bound::Between {
                expr, low, high, ..
            } => vec![expr, low, high],
            Bound::Case {
                operand,
                branches,
                otherwise,
                ..
            } => {
                let branches = branches.iter().flat_map(|(when, then)| [when, then]);
                let operand = operand.iter().map(|o| &**o);
                operand.chain(branches).chain([&**otherwise]).collect()
            }
            Bound::And(parts) | Bound::Or(parts) => parts.iter().collect(),
        }
    }

    /// The same, to change them.
    pub fn parts_mut(&mut self) -> Vec<&mut Bound> {
        match self {
            Bound::Column(_) | Bound::Literal(_) => Vec::new(),
            Bound::Math(first, rest) => {
                let rest = rest.iter_mut().map(|(_, part)| part);
                std::iter::once(&mut **first).chain(rest).collect()
            }
            Bound::Compare(left, _, right) => vec![left, right],
            Bound::IsNull { expr, .. } | Bound::Not(expr) => vec![expr],
            Bound::Like { expr, pattern, .. } => vec![expr, pattern],
            Bound::In { expr, list, .. } => std::iter::once(&mut **expr).chain(list).collect(),
            Bound::Between {
                expr, low, high, ..
            } => vec![expr, low, high],
            Bound::Case {
                operand,
                branches,
                otherwise,
                ..
            } => {
                let branches = branches.iter_mut().flat_map(|(when, then)| [when, then]);
                let operand = operand.iter_mut().map(|o| &mut **o);
                operand.chain(branches).chain([&mut **otherwise]).collect()
            }
            Bound::And(parts) | Bound::Or(parts) => parts.iter_mut().collect(),
        }
    }

    /// The type of the result, given the types of the long row's columns.
    pub fn data_type(&self, columns: &[DataType]) -> Option<DataType> {
        match self {
            Bound::Column(i) => Some(columns[*i]),
            Bound::Literal(v) => v.data_type(),
            Bound::Math(first, rest) => {
                let parts = rest.iter().map(|(_, part)| part.data_type(columns));
                parts.fold(first.data_type(columns), number_type)
            }
            Bound::Case {
                branches,
                otherwise,
                ..
            } => {
                let results = branches.iter().map(|(_, then)| then.data_type(columns));
                results.fold(otherwise.data_type(columns), number_type)
            }
            _ => Some(DataType::Bool),
        }
    }

    /// Calls `visit` with the position of every column used.
    pub fn visit_columns(&self, visit: &mut impl FnMut(usize)) {
        if let Bound::Column(i) = self {
            visit(*i);
        }
        for part in self.parts() {
            part.visit_columns(visit);
        }
    }

    /// A row is kept only if the condition is true; unknown (NULL) drops it.
    pub fn matches(&self, row: &[Value]) -> Result<bool> {
        Ok(self.eval(row)? == Value::Bool(true))
    }

    pub fn eval(&self, row: &[Value]) -> Result<Value> {
        Ok(match self {
            Bound::Column(i) => row[*i].clone(),
            Bound::Literal(v) => v.clone(),
            Bound::Math(first, rest) => {
                let mut result = first.eval(row)?;
                for (op, part) in rest {
                    result = calculate(&result, *op, &part.eval(row)?)?;
                }
                result
            }
            Bound::Compare(left, op, right) => match left.eval(row)?.compare(&right.eval(row)?) {
                None => Value::Null,
                Some(ord) => Value::Bool(match op {
                    CompareOp::Eq => ord == Ordering::Equal,
                    CompareOp::NotEq => ord != Ordering::Equal,
                    CompareOp::Lt => ord == Ordering::Less,
                    CompareOp::LtEq => ord != Ordering::Greater,
                    CompareOp::Gt => ord == Ordering::Greater,
                    CompareOp::GtEq => ord != Ordering::Less,
                }),
            },
            Bound::IsNull { expr, negated } => {
                Value::Bool((expr.eval(row)? == Value::Null) != *negated)
            }
            Bound::Like {
                expr,
                pattern,
                negated,
            } => match (expr.eval(row)?, pattern.eval(row)?) {
                (Value::Text(text), Value::Text(pattern)) => {
                    Value::Bool(is_like(&text, &pattern)? != *negated)
                }
                _ => Value::Null,
            },
            Bound::In {
                expr,
                list,
                negated,
            } => {
                let value = expr.eval(row)?;
                let mut result = Value::Bool(*negated);
                for item in list {
                    match value.compare(&item.eval(row)?) {
                        Some(Ordering::Equal) => return Ok(Value::Bool(!negated)),
                        Some(_) => {}
                        None => result = Value::Null, // it might have been equal
                    }
                }
                result
            }
            Bound::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let value = expr.eval(row)?;
                let above = value.compare(&low.eval(row)?).map(Ordering::is_ge);
                let below = value.compare(&high.eval(row)?).map(Ordering::is_le);
                match (above, below) {
                    (Some(false), _) | (_, Some(false)) => Value::Bool(*negated),
                    (Some(true), Some(true)) => Value::Bool(!negated),
                    _ => Value::Null,
                }
            }
            Bound::Case {
                operand,
                branches,
                otherwise,
                to_float,
            } => {
                let operand = operand.as_ref().map(|o| o.eval(row)).transpose()?;
                let mut result = &**otherwise;
                for (when, then) in branches {
                    let found = match &operand {
                        None => when.matches(row)?,
                        Some(value) => value.compare(&when.eval(row)?) == Some(Ordering::Equal),
                    };
                    if found {
                        result = then;
                        break;
                    }
                }
                match result.eval(row)? {
                    Value::Int(n) if *to_float => Value::Float(n as f64),
                    value => value,
                }
            }
            Bound::Not(e) => match e.eval(row)? {
                Value::Bool(b) => Value::Bool(!b),
                _ => Value::Null,
            },
            Bound::And(parts) => eval_until(parts, row, false)?,
            Bound::Or(parts) => eval_until(parts, row, true)?,
        })
    }
}

/// `%` stands for any text, `_` for one character, and `\\` makes the next
/// character an ordinary one.
fn is_like(text: &str, pattern: &str) -> Result<bool> {
    let (mut text, mut pattern) = (text.chars(), pattern.chars());
    // Where to go on after a mismatch: behind the last `%`, which then takes
    // one character more. Earlier ones never need to change.
    let mut retry = None;
    loop {
        let (mut rest, mut left) = (pattern.clone(), text.clone());
        let matched = match rest.next() {
            Some('%') => {
                retry = Some((rest.clone(), text.clone()));
                pattern = rest;
                continue;
            }
            None => match left.next() {
                None => return Ok(true),
                Some(_) => false,
            },
            Some('_') => left.next().is_some(),
            Some('\\') => {
                let Some(c) = rest.next() else {
                    return Err(Error::Query("a LIKE pattern cannot end with \\".into()));
                };
                left.next() == Some(c)
            }
            Some(c) => left.next() == Some(c),
        };
        if matched {
            (pattern, text) = (rest, left);
            continue;
        }
        let Some((after, from)) = &mut retry else {
            return Ok(false);
        };
        if from.next().is_none() {
            return Ok(false);
        }
        (pattern, text) = (after.clone(), from.clone());
    }
}

/// The fixed text that everything matching the pattern begins with.
pub fn like_prefix(pattern: &str) -> String {
    let mut prefix = String::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '%' | '_' => break,
            '\\' => prefix.extend(chars.next()),
            c => prefix.push(c),
        }
    }
    prefix
}

/// AND stops at the first false, OR at the first true. Otherwise one unknown
/// part makes the whole result unknown.
fn eval_until(parts: &[Bound], row: &[Value], stop: bool) -> Result<Value> {
    let mut result = Value::Bool(!stop);
    for part in parts {
        match part.eval(row)? {
            Value::Bool(b) if b == stop => return Ok(Value::Bool(stop)),
            Value::Bool(_) => {}
            _ => result = Value::Null,
        }
    }
    Ok(result)
}

/// INT with INT gives INT (so 7 / 2 is 3), anything with FLOAT gives FLOAT,
/// anything with NULL gives NULL.
fn calculate(left: &Value, op: MathOp, right: &Value) -> Result<Value> {
    if matches!(op, MathOp::Divide) && matches!(right, Value::Int(0) | Value::Float(0.0)) {
        // NULL / 0 is still NULL.
        if *left != Value::Null {
            return Err(Error::Query("division by zero".into()));
        }
    }
    let result = match (left, right) {
        (Value::Int(a), Value::Int(b)) => match op {
            MathOp::Add => a.checked_add(*b),
            MathOp::Subtract => a.checked_sub(*b),
            MathOp::Multiply => a.checked_mul(*b),
            MathOp::Divide => a.checked_div(*b),
        }
        .map(Value::Int),
        _ => {
            let (Some(a), Some(b)) = (as_float(left), as_float(right)) else {
                return Ok(Value::Null);
            };
            let n = match op {
                MathOp::Add => a + b,
                MathOp::Subtract => a - b,
                MathOp::Multiply => a * b,
                MathOp::Divide => a / b,
            };
            n.is_finite().then_some(Value::Float(n))
        }
    };
    result.ok_or_else(|| Error::Query("the result of a calculation is out of range".into()))
}

fn as_float(value: &Value) -> Option<f64> {
    match value {
        Value::Int(n) => Some(*n as f64),
        Value::Float(n) => Some(*n),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_matches_patterns() {
        for (text, pattern, wanted) in [
            ("", "", true),
            ("", "%", true),
            ("", "_", false),
            ("Gəncə", "G_nc_", true),
            ("Gəncə", "gəncə", false),
            ("Gəncə", "%n%", true),
            ("Gəncə", "Gən", false),
            ("Gəncə", "ən%", false),
            ("aXbXc", "a%X_", true),
            ("aab", "%ab", true),
            ("abab", "%ab", true),
            ("ababc", "%ab", false),
            ("a%b", r"a\%b", true),
            ("axb", r"a\%b", false),
            ("a_", r"_\_", true),
            (r"a\", r"a\\", true),
            ("mississippi", "%s%ss%p%", true),
            ("mississippi", "%ss%ss%ss%", false),
        ] {
            assert_eq!(is_like(text, pattern).unwrap(), wanted, "{text} {pattern}");
            assert!(!wanted || text.starts_with(&like_prefix(pattern)));
        }
        assert!(is_like("a", "a\\").is_err());
        assert_eq!(like_prefix(r"a\%b_c"), "a%b");
        // Many `%` must not try every combination.
        let pattern = "%a".repeat(50) + "b";
        assert!(!is_like(&"a".repeat(2000), &pattern).unwrap());
    }
}
