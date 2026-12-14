//! Conditions, made ready to run: names become column positions and types are
//! checked once, before any row is read.

use std::cmp::Ordering;

use crate::ast::{AggregateFunction, Column, ColumnName, CompareOp, Expr, MathOp, Suffix};
use crate::datetime;
use crate::error::{Error, Result};
use crate::functions::{Function, Kind};
use crate::json::Json;
use crate::value::{DataType, DecimalSize, Value, common_type};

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
    Binder::new(scope).bind(expr)
}

/// The same for a condition.
pub fn bind_bool(expr: &Expr, scope: &[ScopeTable]) -> Result<Bound> {
    Binder::new(scope).bind_bool(expr)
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
    /// While a statement is described but not run: what is known about the
    /// types of `$1`, `$2` and so on. A parameter gets its type from what it is
    /// used with: in `id = $1` it has the type of `id`.
    pub parameters: Option<Vec<Option<DataType>>>,
}

impl<'a> Binder<'a> {
    pub fn new(scope: &'a [ScopeTable<'a>]) -> Binder<'a> {
        Binder {
            scope,
            aggregates: None,
            parameters: None,
        }
    }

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
                let Some(parameters) = &mut self.parameters else {
                    return Err(Error::Query(format!("no value for ${n}")));
                };
                if parameters.len() < *n {
                    parameters.resize(*n, None);
                }
                (Bound::Literal(Value::Null), parameters[n - 1])
            }
            Expr::Aggregate {
                function,
                distinct,
                argument,
            } => self.bind_aggregate(*function, *distinct, argument.as_deref())?,
            Expr::Math(first, rest) => self.bind_math(first, rest)?,
            Expr::Call(function, values) => self.bind_call(*function, values)?,
            Expr::Suffixes(expr, suffixes) => self.bind_suffixes(expr, suffixes)?,
            Expr::Compare(left, op, right) => {
                let (left, right) = self.bind_compared(left, [&**right])?;
                let right = right
                    .into_iter()
                    .next()
                    .unwrap_or(Bound::Literal(Value::Null));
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
                let (expr, list) = self.bind_compared(expr, list)?;
                let bound = Bound::In {
                    expr: Box::new(expr),
                    list,
                    negated: *negated,
                };
                (bound, bool_type)
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let (expr, bounds) = self.bind_compared(expr, [&**low, &**high])?;
                let mut bounds = bounds.into_iter().map(Box::new);
                let null = || Box::new(Bound::Literal(Value::Null));
                let bound = Bound::Between {
                    expr: Box::new(expr),
                    low: bounds.next().unwrap_or_else(null),
                    high: bounds.next().unwrap_or_else(null),
                    negated: *negated,
                };
                (bound, bool_type)
            }
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => {
                let when = branches.iter().map(|(when, _)| when);
                let (operand, when) = match operand {
                    None => (
                        None,
                        when.map(|w| self.bind_bool(w)).collect::<Result<_>>()?,
                    ),
                    Some(operand) => {
                        let (operand, when) = self.bind_compared(operand, when)?;
                        (Some(Box::new(operand)), when)
                    }
                };
                let null = Expr::Literal(Value::Null);
                let results = branches.iter().map(|(_, then)| then);
                let results = results.chain([otherwise.as_deref().unwrap_or(&null)]);
                let (mut then, data_type) = self.bind_same("CASE", results)?;
                let otherwise = then.pop().unwrap_or(Bound::Literal(Value::Null));
                let case = Bound::Case {
                    operand,
                    branches: when.into_iter().zip(then).collect(),
                    otherwise: Box::new(otherwise),
                };
                (case, data_type)
            }
            Expr::Not(e) => (Bound::Not(Box::new(self.bind_bool(e)?)), bool_type),
            Expr::And(parts) => (Bound::And(self.bind_all(parts)?), bool_type),
            Expr::Or(parts) => (Bound::Or(self.bind_all(parts)?), bool_type),
        })
    }

    /// Learns the type of a parameter, unless it is known already.
    pub fn note(&mut self, expr: &Expr, data_type: Option<DataType>) {
        if let (Expr::Parameter(n), Some(parameters)) = (expr, &mut self.parameters)
            && let Some(known) = parameters.get_mut(n - 1)
        {
            *known = known.or(data_type);
        }
    }

    /// Binds a value and what it is compared with.
    fn bind_compared<'e>(
        &mut self,
        expr: &Expr,
        others: impl IntoIterator<Item = &'e Expr>,
    ) -> Result<(Bound, Vec<Bound>)> {
        let (mut bound, mut data_type) = self.bind(expr)?;
        let mut other_type = None;
        let mut list = Vec::new();
        for other in others {
            let (mut value, mut value_type) = self.bind(other)?;
            self.note(other, data_type);
            read_quoted(&mut bound, &mut data_type, value_type)?;
            read_quoted(&mut value, &mut value_type, data_type)?;
            if let (Some(a), Some(b)) = (data_type, value_type)
                && !a.comparable(b)
            {
                return Err(Error::Query(format!("cannot compare {a} with {b}")));
            }
            other_type = common_type(other_type, value_type);
            list.push(value);
        }
        self.note(expr, other_type);
        Ok((bound, list))
    }

    /// Binds values of which one will be the result, so that they get one type.
    fn bind_same<'e>(
        &mut self,
        place: &str,
        values: impl IntoIterator<Item = &'e Expr>,
    ) -> Result<(Vec<Bound>, Option<DataType>)> {
        let mut list = Vec::new();
        for expr in values {
            let (bound, data_type) = self.bind(expr)?;
            list.push((expr, bound, data_type));
        }
        let types = || list.iter().filter_map(|(_, _, data_type)| *data_type);
        // A text in quotes becomes a date if the others are dates.
        let quoted = types().find(|t| t.is_quoted());
        for (_, bound, data_type) in &mut list {
            read_quoted(bound, data_type, quoted)?;
        }
        let types = list.iter().map(|(_, _, data_type)| *data_type);
        let common = types.fold(None, common_type);
        let mut result = Vec::new();
        for (expr, bound, data_type) in list {
            self.note(expr, common);
            match (data_type, common) {
                (Some(from), Some(to)) if from != to => {
                    if !from.widens_to(to) {
                        return Err(Error::Query(format!(
                            "{place} cannot give both {to} and {from}"
                        )));
                    }
                    let cast = vec![BoundSuffix::Cast(to, None)];
                    result.push(Bound::Suffixes(Box::new(bound), cast));
                }
                _ => result.push(bound),
            }
        }
        Ok((result, common))
    }

    fn bind_math(
        &mut self,
        first: &Expr,
        rest: &[(MathOp, Expr)],
    ) -> Result<(Bound, Option<DataType>)> {
        let (first_bound, mut data_type) = self.bind(first)?;
        check_math(data_type)?;
        let mut bound = Vec::new();
        let mut has_date = data_type == Some(DataType::Date);
        for (op, part) in rest {
            let (value, part_type) = self.bind(part)?;
            check_math(part_type)?;
            has_date |= part_type == Some(DataType::Date);
            data_type = math_type(data_type, *op, part_type)?;
            bound.push((*op, value));
        }
        let wanted = if has_date {
            DataType::Int // a number of days
        } else {
            data_type.unwrap_or(DataType::Float)
        };
        for part in std::iter::once(first).chain(rest.iter().map(|(_, part)| part)) {
            self.note(part, Some(wanted));
        }
        // Two NULLs give a NULL, which still needs a type for the client.
        let data_type = data_type.or(Some(DataType::Float));
        Ok((Bound::Math(Box::new(first_bound), bound), data_type))
    }

    fn bind_call(
        &mut self,
        function: Function,
        values: &[Expr],
    ) -> Result<(Bound, Option<DataType>)> {
        let kinds = function.kinds(values.len())?;
        if kinds[0] == Kind::Same {
            let (bound, data_type) = self.bind_same(function.name(), values)?;
            return Ok((Bound::Call(function, bound, data_type), data_type));
        }
        let mut list = Vec::new();
        let mut types = Vec::new();
        for (expr, kind) in values.iter().zip(kinds) {
            let (mut bound, mut data_type) = self.bind(expr)?;
            match kind {
                Kind::Time => {
                    read_quoted(&mut bound, &mut data_type, Some(DataType::Date))?;
                }
                Kind::Json => {
                    read_quoted(&mut bound, &mut data_type, Some(DataType::Json))?;
                }
                _ => {}
            }
            if let Some(found) = data_type
                && !kind.accepts(found)
            {
                return Err(Error::Query(format!(
                    "{} needs {}, got {found}",
                    function.name(),
                    kind.name()
                )));
            }
            self.note(expr, kind.usual_type());
            list.push(bound);
            types.push(data_type);
        }
        let is_text = |t: &Option<DataType>| t.is_none_or(|t| t == DataType::Text);
        if function == Function::Join && !types.iter().any(is_text) {
            return Err(Error::Query("|| needs TEXT on one side".into()));
        }
        let data_type = function.result_type(&types);
        Ok((Bound::Call(function, list, data_type), data_type))
    }

    fn bind_suffixes(
        &mut self,
        expr: &Expr,
        suffixes: &[Suffix],
    ) -> Result<(Bound, Option<DataType>)> {
        let (mut bound, mut data_type) = self.bind(expr)?;
        let mut list = Vec::new();
        for (i, suffix) in suffixes.iter().enumerate() {
            match suffix {
                Suffix::Cast(to, size) => {
                    if i == 0 {
                        self.note(expr, Some(*to));
                    }
                    if let Some(from) = data_type
                        && !from.casts_to(*to)
                    {
                        return Err(Error::Query(format!("{from} cannot become {to}")));
                    }
                    data_type = Some(*to);
                    list.push(BoundSuffix::Cast(*to, *size));
                }
                Suffix::Part { key, as_text } => {
                    if i == 0 {
                        self.note(expr, Some(DataType::Json));
                        read_quoted(&mut bound, &mut data_type, Some(DataType::Json))?;
                    }
                    if let Some(other) = data_type
                        && other != DataType::Json
                    {
                        return Err(Error::Query(format!("-> needs JSON, got {other}")));
                    }
                    let (key_bound, key_type) = self.bind(key)?;
                    if !matches!(key_type, None | Some(DataType::Text | DataType::Int)) {
                        return Err(Error::Query(
                            "-> needs a name or a position in a list".into(),
                        ));
                    }
                    self.note(key, Some(DataType::Text));
                    let (key, as_text) = (key_bound, *as_text);
                    data_type = Some(if as_text {
                        DataType::Text
                    } else {
                        DataType::Json
                    });
                    list.push(BoundSuffix::Part { key, as_text });
                }
            }
        }
        let mut bound = Bound::Suffixes(Box::new(bound), list);
        // `DATE '2026-12-14'` is a fixed value, which an index can look for.
        if self.parameters.is_none() && bound.is_fixed() {
            bound = Bound::Literal(bound.eval(&[])?);
        }
        Ok((bound, data_type))
    }

    fn bind_text(&mut self, expr: &Expr) -> Result<Bound> {
        self.bind_typed(expr, DataType::Text, |data_type| {
            format!("LIKE needs TEXT, got {data_type}")
        })
    }

    /// Binds a condition.
    pub fn bind_bool(&mut self, expr: &Expr) -> Result<Bound> {
        self.bind_typed(expr, DataType::Bool, |data_type| {
            format!("a condition must be BOOL, this one is {data_type}")
        })
    }

    /// Binds a value that must have the type `wanted`.
    fn bind_typed(
        &mut self,
        expr: &Expr,
        wanted: DataType,
        complaint: impl Fn(DataType) -> String,
    ) -> Result<Bound> {
        let (bound, data_type) = self.bind(expr)?;
        match data_type {
            Some(other) if other != wanted => Err(Error::Query(complaint(other))),
            _ => {
                self.note(expr, Some(wanted));
                Ok(bound)
            }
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
        let (argument, argument_type) = match argument {
            None => (None, None),
            Some(expr) => {
                let (bound, data_type) = self.bind(expr)?;
                (Some(bound), data_type)
            }
        };
        let adds = matches!(function, AggregateFunction::Sum | AggregateFunction::Avg);
        if let Some(other) = argument_type
            && adds
            && !other.is_number()
        {
            return Err(Error::Query(format!(
                "{function} needs a number, got {other}"
            )));
        }
        let data_type = match function {
            AggregateFunction::Count => Some(DataType::Int),
            AggregateFunction::Avg if argument_type == Some(DataType::Decimal) => argument_type,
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

/// Dates and the like can only be written as text in quotes. Where one is
/// expected, such a text becomes it: in `day > '2026-12-14'`.
fn read_quoted(
    bound: &mut Bound,
    data_type: &mut Option<DataType>,
    wanted: Option<DataType>,
) -> Result<()> {
    let (Bound::Literal(Value::Text(text)), Some(mut wanted)) = (&*bound, wanted) else {
        return Ok(());
    };
    if !wanted.is_quoted() {
        return Ok(());
    }
    if wanted == DataType::Date && !datetime::is_plain_date(text) {
        wanted = DataType::Timestamp; // do not lose the time
    }
    let value = Value::Text(text.clone()).cast(wanted, None)?;
    *bound = Bound::Literal(value);
    *data_type = Some(wanted);
    Ok(())
}

fn check_math(data_type: Option<DataType>) -> Result<()> {
    match data_type {
        Some(DataType::Timestamp) => Err(Error::Query(
            "cannot calculate with TIMESTAMP; use DATE_ADD or DATE_DIFF".into(),
        )),
        Some(other) if !other.is_number() && other != DataType::Date => {
            Err(Error::Query(format!("cannot calculate with {other}")))
        }
        _ => Ok(()),
    }
}

/// The type of `a op b`. A date plus or minus a number of days is a date, and
/// the difference of two dates is a number of days.
fn math_type(a: Option<DataType>, op: MathOp, b: Option<DataType>) -> Result<Option<DataType>> {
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
            Bound::Column(_) | Bound::Literal(_) => Vec::new(),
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
            Bound::Column(_) | Bound::Literal(_) => Vec::new(),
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
            Bound::Literal(v) => v.data_type(),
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

    /// Whether the value is the same for every row.
    fn is_fixed(&self) -> bool {
        !matches!(self, Bound::Column(_)) && self.parts().iter().all(|part| part.is_fixed())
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
            Bound::Call(Function::Coalesce, values, _) => {
                for value in values {
                    let value = value.eval(row)?;
                    if value != Value::Null {
                        return Ok(value); // the rest is not worked out
                    }
                }
                Value::Null
            }
            Bound::Call(function, values, _) => {
                let values = values.iter().map(|value| value.eval(row));
                function.call(&values.collect::<Result<Vec<_>>>()?)?
            }
            Bound::Suffixes(expr, suffixes) => {
                let mut value = expr.eval(row)?;
                for suffix in suffixes {
                    value = match suffix {
                        BoundSuffix::Cast(data_type, size) => value.cast(*data_type, *size)?,
                        BoundSuffix::Part { key, as_text } => {
                            json_part(&value, &key.eval(row)?, *as_text)
                        }
                    };
                }
                value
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
                result.eval(row)?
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
