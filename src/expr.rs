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
            Expr::Aggregate(function, argument) => {
                self.bind_aggregate(*function, argument.as_deref())?
            }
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
                if let (Some(a), Some(b)) = (left_type, right_type)
                    && !comparable(a, b)
                {
                    return Err(Error::Query(format!("cannot compare {a} with {b}")));
                }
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
        let aggregate = Aggregate { function, argument };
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

pub fn number_type(a: Option<DataType>, b: Option<DataType>) -> Option<DataType> {
    match (a, b) {
        (Some(DataType::Float), _) | (_, Some(DataType::Float)) => Some(DataType::Float),
        (a, b) => a.or(b),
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
    pub fn parts_mut(&mut self) -> Vec<&mut Bound> {
        match self {
            Bound::Column(_) | Bound::Literal(_) => Vec::new(),
            Bound::Math(first, rest) => {
                let rest = rest.iter_mut().map(|(_, part)| part);
                std::iter::once(&mut **first).chain(rest).collect()
            }
            Bound::Compare(left, _, right) => vec![left, right],
            Bound::IsNull { expr, .. } | Bound::Not(expr) => vec![expr],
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
            _ => Some(DataType::Bool),
        }
    }

    /// Calls `visit` with the position of every column used.
    pub fn visit_columns(&self, visit: &mut impl FnMut(usize)) {
        match self {
            Bound::Column(i) => visit(*i),
            Bound::Literal(_) => {}
            Bound::Math(first, rest) => {
                first.visit_columns(visit);
                rest.iter().for_each(|(_, part)| part.visit_columns(visit));
            }
            Bound::Compare(left, _, right) => {
                left.visit_columns(visit);
                right.visit_columns(visit);
            }
            Bound::IsNull { expr, .. } | Bound::Not(expr) => expr.visit_columns(visit),
            Bound::And(parts) | Bound::Or(parts) => {
                parts.iter().for_each(|part| part.visit_columns(visit));
            }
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
            Bound::Not(e) => match e.eval(row)? {
                Value::Bool(b) => Value::Bool(!b),
                _ => Value::Null,
            },
            Bound::And(parts) => eval_until(parts, row, false)?,
            Bound::Or(parts) => eval_until(parts, row, true)?,
        })
    }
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
