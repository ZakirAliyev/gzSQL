//! Expressions that are ready to run: names have become column positions, and
//! types are checked. (`bind` makes them.)

use std::cmp::Ordering;
use std::rc::Rc;

use crate::ast::{CompareOp, MathOp};
use crate::datetime;
use crate::error::{Error, Result};
use crate::functions::Function;
use crate::json::Json;
use crate::query::{Found, Query};
use crate::value::{DataType, DecimalSize, Value, common_type};

/// Runs the queries inside an expression.
pub trait Queries {
    /// The first `max` rows of a query. `outer` holds its values from outside.
    fn rows(&mut self, query: &Query, outer: &[Value], max: usize) -> Result<Rc<Found>>;
}

/// For places where a query cannot be used.
pub struct NoQueries;

impl Queries for NoQueries {
    fn rows(&mut self, _: &Query, _: &[Value], _: usize) -> Result<Rc<Found>> {
        Err(Error::Query("a query cannot be used here".into()))
    }
}

/// A query inside another one. It cannot see the columns of the other, so what
/// it needs of them is handed in: `outer[i]` gives its `Bound::Outer(i)`.
#[derive(Clone)]
pub struct Nested {
    pub query: Rc<Query>,
    pub outer: Vec<Bound>,
}

impl Nested {
    pub fn outer_values(&self, row: &[Value], queries: &mut dyn Queries) -> Result<Vec<Value>> {
        let values = self.outer.iter().map(|expr| expr.eval(row, queries));
        values.collect()
    }
}

impl PartialEq for Nested {
    fn eq(&self, other: &Nested) -> bool {
        Rc::ptr_eq(&self.query, &other.query) && self.outer == other.outer
    }
}

#[derive(Clone, PartialEq)]
pub enum Bound {
    /// Position in the long row: the columns of the query's first table, then
    /// those of its second, and so on.
    Column(usize),
    /// A value from outside the query; it becomes a Literal before it runs.
    Outer(usize, DataType),
    /// The result of an aggregate or of a window function. These become columns
    /// once it is known where they stand in the row.
    Aggregate(usize),
    Window(usize),
    Literal(Value),
    /// The one value that a query gives.
    Query(Nested),
    Exists(Nested),
    InQuery {
        expr: Box<Bound>,
        query: Nested,
        /// What the values of the query must become to be compared.
        data_type: Option<DataType>,
        negated: bool,
    },
    Math(Box<Bound>, Vec<(MathOp, Bound)>),
    /// Also holds the type of the result.
    Call(Function, Vec<Bound>, Option<DataType>),
    Suffixes(Box<Bound>, Vec<BoundSuffix>),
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
    },
    Not(Box<Bound>),
    And(Vec<Bound>),
    Or(Vec<Bound>),
}

#[derive(Clone, PartialEq)]
pub enum BoundSuffix {
    Cast(DataType, Option<DecimalSize>),
    Part { key: Bound, as_text: bool },
}

/// The type of `a op b`. A date plus or minus a number of days is a date, and
/// the difference of two dates is a number of days.
pub fn math_type(a: Option<DataType>, op: MathOp, b: Option<DataType>) -> Result<Option<DataType>> {
    let date = Some(DataType::Date);
    if a != date && b != date {
        return Ok(common_type(a, b));
    }
    let is_days = |t: Option<DataType>| matches!(t, None | Some(DataType::Int));
    match op {
        MathOp::Subtract if a == date && b == date => Ok(Some(DataType::Int)),
        MathOp::Subtract if a == date && is_days(b) => Ok(date),
        MathOp::Add if is_days(a) || is_days(b) => Ok(date),
        _ => Err(Error::Query(
            "a DATE can only be moved by a whole number of days".into(),
        )),
    }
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
            Bound::Column(_)
            | Bound::Outer(..)
            | Bound::Aggregate(_)
            | Bound::Window(_)
            | Bound::Literal(_) => Vec::new(),
            Bound::Query(query) | Bound::Exists(query) => query.outer.iter().collect(),
            Bound::InQuery { expr, query, .. } => {
                std::iter::once(&**expr).chain(&query.outer).collect()
            }
            Bound::Math(first, rest) => {
                let rest = rest.iter().map(|(_, part)| part);
                std::iter::once(&**first).chain(rest).collect()
            }
            Bound::Call(_, values, _) => values.iter().collect(),
            Bound::Suffixes(expr, suffixes) => {
                let keys = suffixes.iter().filter_map(|suffix| match suffix {
                    BoundSuffix::Part { key, .. } => Some(key),
                    BoundSuffix::Cast(..) => None,
                });
                std::iter::once(&**expr).chain(keys).collect()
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
            Bound::Column(_)
            | Bound::Outer(..)
            | Bound::Aggregate(_)
            | Bound::Window(_)
            | Bound::Literal(_) => Vec::new(),
            Bound::Query(query) | Bound::Exists(query) => query.outer.iter_mut().collect(),
            Bound::InQuery { expr, query, .. } => std::iter::once(&mut **expr)
                .chain(&mut query.outer)
                .collect(),
            Bound::Math(first, rest) => {
                let rest = rest.iter_mut().map(|(_, part)| part);
                std::iter::once(&mut **first).chain(rest).collect()
            }
            Bound::Call(_, values, _) => values.iter_mut().collect(),
            Bound::Suffixes(expr, suffixes) => {
                let keys = suffixes.iter_mut().filter_map(|suffix| match suffix {
                    BoundSuffix::Part { key, .. } => Some(key),
                    BoundSuffix::Cast(..) => None,
                });
                std::iter::once(&mut **expr).chain(keys).collect()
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
            Bound::Outer(_, data_type) => Some(*data_type),
            Bound::Aggregate(_) | Bound::Window(_) => None,
            Bound::Literal(v) => v.data_type(),
            Bound::Query(nested) => nested.query.columns[0].1,
            Bound::Math(first, rest) => {
                let first = first.data_type(columns);
                rest.iter().fold(first, |sum, (op, part)| {
                    // Wrong types were found when the expression was bound.
                    math_type(sum, *op, part.data_type(columns)).unwrap_or(None)
                })
            }
            Bound::Call(_, _, data_type) => *data_type,
            Bound::Suffixes(expr, suffixes) => match suffixes.last() {
                None => expr.data_type(columns),
                Some(BoundSuffix::Cast(data_type, _)) => Some(*data_type),
                Some(BoundSuffix::Part { as_text: true, .. }) => Some(DataType::Text),
                Some(BoundSuffix::Part { .. }) => Some(DataType::Json),
            },
            Bound::Case {
                branches,
                otherwise,
                ..
            } => {
                let results = branches.iter().map(|(_, then)| then.data_type(columns));
                results.fold(otherwise.data_type(columns), common_type)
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

    /// Puts something else in the place of some parts: `change` returns it, or
    /// `None` to leave a part and look inside it.
    pub fn replace(&mut self, change: &mut dyn FnMut(&Bound) -> Option<Bound>) {
        match change(self) {
            Some(new) => *self = new,
            None => {
                for part in self.parts_mut() {
                    part.replace(change);
                }
            }
        }
    }

    /// Whether the value is the same for every row.
    pub fn is_fixed(&self) -> bool {
        let varies = matches!(
            self,
            Bound::Column(_) | Bound::Outer(..) | Bound::Aggregate(_) | Bound::Window(_)
        );
        !varies && self.parts().iter().all(|part| part.is_fixed())
    }

    /// Whether it needs a value from outside the query.
    pub fn uses_outer(&self) -> bool {
        matches!(self, Bound::Outer(..)) || self.parts().iter().any(|part| part.uses_outer())
    }

    pub fn has_query(&self) -> bool {
        matches!(
            self,
            Bound::Query(_) | Bound::Exists(_) | Bound::InQuery { .. }
        ) || self.parts().iter().any(|part| part.has_query())
    }

    /// A row is kept only if the condition is true; unknown (NULL) drops it.
    pub fn matches(&self, row: &[Value], queries: &mut dyn Queries) -> Result<bool> {
        Ok(self.eval(row, queries)? == Value::Bool(true))
    }

    pub fn eval(&self, row: &[Value], queries: &mut dyn Queries) -> Result<Value> {
        Ok(match self {
            Bound::Column(i) => row[*i].clone(),
            Bound::Literal(v) => v.clone(),
            Bound::Outer(..) | Bound::Aggregate(_) | Bound::Window(_) => {
                return Err(Error::Query("a value is used before it is known".into()));
            }
            Bound::Query(nested) => {
                let outer = nested.outer_values(row, queries)?;
                let found = queries.rows(&nested.query, &outer, 2)?;
                match &found.rows[..] {
                    [] => Value::Null,
                    [row] => row[0].clone(),
                    _ => {
                        return Err(Error::Query(
                            "a query used as a value gave more than one row".into(),
                        ));
                    }
                }
            }
            Bound::Exists(nested) => {
                let outer = nested.outer_values(row, queries)?;
                let found = queries.rows(&nested.query, &outer, 1)?;
                Value::Bool(!found.rows.is_empty())
            }
            Bound::InQuery {
                expr,
                query: nested,
                data_type,
                negated,
            } => {
                let value = expr.eval(row, queries)?;
                let outer = nested.outer_values(row, queries)?;
                let found = queries.rows(&nested.query, &outer, usize::MAX)?;
                match found.contains(&value, *data_type)? {
                    Some(is_in) => Value::Bool(is_in != *negated),
                    None => Value::Null,
                }
            }
            Bound::Math(first, rest) => {
                let mut result = first.eval(row, queries)?;
                for (op, part) in rest {
                    result = calculate(&result, *op, &part.eval(row, queries)?)?;
                }
                result
            }
            Bound::Call(Function::Coalesce, values, _) => {
                for value in values {
                    let value = value.eval(row, queries)?;
                    if value != Value::Null {
                        return Ok(value); // the rest is not worked out
                    }
                }
                Value::Null
            }
            Bound::Call(function, values, _) => {
                let values = values.iter().map(|value| value.eval(row, queries));
                function.call(&values.collect::<Result<Vec<_>>>()?)?
            }
            Bound::Suffixes(expr, suffixes) => {
                let mut value = expr.eval(row, queries)?;
                for suffix in suffixes {
                    value = match suffix {
                        BoundSuffix::Cast(data_type, size) => value.cast(*data_type, *size)?,
                        BoundSuffix::Part { key, as_text } => {
                            json_part(&value, &key.eval(row, queries)?, *as_text)
                        }
                    };
                }
                value
            }
            Bound::Compare(left, op, right) => {
                match left.eval(row, queries)?.compare(&right.eval(row, queries)?) {
                    None => Value::Null,
                    Some(ord) => Value::Bool(match op {
                        CompareOp::Eq => ord == Ordering::Equal,
                        CompareOp::NotEq => ord != Ordering::Equal,
                        CompareOp::Lt => ord == Ordering::Less,
                        CompareOp::LtEq => ord != Ordering::Greater,
                        CompareOp::Gt => ord == Ordering::Greater,
                        CompareOp::GtEq => ord != Ordering::Less,
                    }),
                }
            }
            Bound::IsNull { expr, negated } => {
                Value::Bool((expr.eval(row, queries)? == Value::Null) != *negated)
            }
            Bound::Like {
                expr,
                pattern,
                negated,
            } => match (expr.eval(row, queries)?, pattern.eval(row, queries)?) {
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
                let value = expr.eval(row, queries)?;
                let mut result = Value::Bool(*negated);
                for item in list {
                    match value.compare(&item.eval(row, queries)?) {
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
                let value = expr.eval(row, queries)?;
                let above = value.compare(&low.eval(row, queries)?).map(Ordering::is_ge);
                let below = value
                    .compare(&high.eval(row, queries)?)
                    .map(Ordering::is_le);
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
            } => {
                let operand = operand.as_ref().map(|o| o.eval(row, queries)).transpose()?;
                let mut result = &**otherwise;
                for (when, then) in branches {
                    let found = match &operand {
                        None => when.matches(row, queries)?,
                        Some(value) => {
                            value.compare(&when.eval(row, queries)?) == Some(Ordering::Equal)
                        }
                    };
                    if found {
                        result = then;
                        break;
                    }
                }
                result.eval(row, queries)?
            }
            Bound::Not(e) => match e.eval(row, queries)? {
                Value::Bool(b) => Value::Bool(!b),
                _ => Value::Null,
            },
            Bound::And(parts) => eval_until(parts, row, queries, false)?,
            Bound::Or(parts) => eval_until(parts, row, queries, true)?,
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
fn eval_until(
    parts: &[Bound],
    row: &[Value],
    queries: &mut dyn Queries,
    stop: bool,
) -> Result<Value> {
    let mut result = Value::Bool(!stop);
    for part in parts {
        match part.eval(row, queries)? {
            Value::Bool(b) if b == stop => return Ok(Value::Bool(stop)),
            Value::Bool(_) => {}
            _ => result = Value::Null,
        }
    }
    Ok(result)
}

/// `json -> key`. NULL if there is no such part.
fn json_part(json: &Value, key: &Value, as_text: bool) -> Value {
    let Value::Json(json) = json else {
        return Value::Null;
    };
    let json = Json::parse(json);
    let part = match key {
        Value::Text(name) => json.and_then(|json| json.field(name)),
        Value::Int(position) => json.and_then(|json| json.item(*position)),
        _ => None,
    };
    match part {
        None => Value::Null,
        Some(part) if as_text => part.into_text().map_or(Value::Null, Value::Text),
        Some(part) => Value::Json(part.to_text()),
    }
}

/// INT with INT gives INT (so 7 / 2 is 3), otherwise anything with FLOAT gives
/// FLOAT and the rest DECIMAL. Anything with NULL gives NULL.
fn calculate(left: &Value, op: MathOp, right: &Value) -> Result<Value> {
    let out_of_range = || Error::Query("the result of a calculation is out of range".into());
    if *left == Value::Null || *right == Value::Null {
        return Ok(Value::Null);
    }
    if let (Value::Date(_), _) | (_, Value::Date(_)) = (left, right) {
        let days = |value: &Value| match value {
            Value::Date(days) => Some(i64::from(*days)),
            Value::Int(n) => Some(*n),
            _ => None,
        };
        let (Some(a), Some(b)) = (days(left), days(right)) else {
            return Err(out_of_range());
        };
        if let (Value::Date(_), Value::Date(_)) = (left, right) {
            return Ok(Value::Int(a - b));
        }
        let moved = match op {
            MathOp::Subtract => a.checked_sub(b),
            _ => a.checked_add(b),
        };
        let moved = moved.and_then(datetime::valid_date);
        return moved.map(Value::Date).ok_or_else(out_of_range);
    }

    let divides = matches!(op, MathOp::Divide | MathOp::Modulo);
    if divides && right.as_float() == Some(0.0) {
        return Err(Error::Query("division by zero".into()));
    }
    let result = match (left, right) {
        (Value::Int(a), Value::Int(b)) => match op {
            MathOp::Add => a.checked_add(*b),
            MathOp::Subtract => a.checked_sub(*b),
            MathOp::Multiply => a.checked_mul(*b),
            MathOp::Divide => a.checked_div(*b),
            MathOp::Modulo => Some(a.wrapping_rem(*b)), // only MIN % -1 wraps, to 0
        }
        .map(Value::Int),
        _ => match (left.as_decimal(), right.as_decimal()) {
            (Some(a), Some(b)) => match op {
                MathOp::Add => a.plus(b),
                MathOp::Subtract => a.minus(b),
                MathOp::Multiply => a.multiply(b),
                MathOp::Divide => a.divide(b),
                MathOp::Modulo => a.remainder(b),
            }
            .map(Value::Decimal),
            _ => {
                let (Some(a), Some(b)) = (left.as_float(), right.as_float()) else {
                    return Err(out_of_range());
                };
                let n = match op {
                    MathOp::Add => a + b,
                    MathOp::Subtract => a - b,
                    MathOp::Multiply => a * b,
                    MathOp::Divide => a / b,
                    MathOp::Modulo => a % b,
                };
                n.is_finite().then_some(Value::Float(n))
            }
        },
    };
    result.ok_or_else(out_of_range)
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
