//! GROUP BY and the aggregate functions.
//!
//! Grouping turns the rows of a query into new rows, one per group: first the
//! values of the GROUP BY expressions, then the results of the aggregates. What
//! comes after (HAVING, ORDER BY, the result columns) works on these rows.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};

use crate::ast::AggregateFunction;
use crate::codec::put_value;
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::expr::Bound;
use crate::pager::Pager;
use crate::value::Value;

#[derive(Clone, PartialEq)]
pub struct Aggregate {
    pub function: AggregateFunction,
    /// Equal values count once.
    pub distinct: bool,
    /// `None` for COUNT(*).
    pub argument: Option<Bound>,
}

#[derive(Clone)]
pub struct Grouping {
    pub keys: Vec<Bound>,
    pub aggregates: Vec<Aggregate>,
}

impl Grouping {
    /// The expressions in it.
    pub fn parts(&self) -> impl Iterator<Item = &Bound> {
        let arguments = self.aggregates.iter().flat_map(|a| &a.argument);
        self.keys.iter().chain(arguments)
    }

    /// The same, to change them.
    pub fn parts_mut(&mut self) -> impl Iterator<Item = &mut Bound> {
        let aggregates = self.aggregates.iter_mut();
        let arguments = aggregates.flat_map(|aggregate| &mut aggregate.argument);
        self.keys.iter_mut().chain(arguments)
    }

    /// Changes an expression to read the grouped row instead of the old one,
    /// whose columns have the given names.
    pub fn rewrite(&self, expr: &mut Bound, names: &[&String]) -> Result<()> {
        if let Some(i) = self.keys.iter().position(|key| key == expr) {
            *expr = Bound::Column(i);
            return Ok(());
        }
        match expr {
            Bound::Column(i) => Err(Error::Query(format!(
                "column \"{}\" must be in GROUP BY or inside a function such as COUNT",
                names[*i]
            ))),
            Bound::Aggregate(i) => {
                *expr = Bound::Column(self.keys.len() + *i);
                Ok(())
            }
            _ => {
                let mut parts = expr.parts_mut().into_iter();
                parts.try_for_each(|part| self.rewrite(part, names))
            }
        }
    }
}

/// Collects the rows into groups. Only the running totals stay in memory.
pub struct Groups<'a> {
    grouping: &'a Grouping,
    /// The position in `groups` for each combination of key values.
    positions: HashMap<Vec<u8>, usize>,
    /// In the order in which they were first seen.
    groups: Vec<(Vec<Value>, Vec<State>)>,
}

impl<'a> Groups<'a> {
    pub fn new(grouping: &'a Grouping) -> Groups<'a> {
        let mut groups = Groups {
            grouping,
            positions: HashMap::new(),
            groups: Vec::new(),
        };
        // Without GROUP BY there is one group, even when there are no rows:
        // COUNT(*) of an empty table is 0, not nothing.
        if grouping.keys.is_empty() {
            groups.find(Vec::new());
        }
        groups
    }

    pub fn add(&mut self, pager: &mut Pager, row: &[Value]) -> Result<()> {
        let grouping = self.grouping;
        let keys = grouping.keys.iter().map(|key| key.eval(row, pager));
        let position = self.find(keys.collect::<Result<_>>()?);
        let states = &mut self.groups[position].1;
        for (state, aggregate) in states.iter_mut().zip(&grouping.aggregates) {
            match &aggregate.argument {
                None => state.add_row(),
                Some(argument) => {
                    let value = argument.eval(row, pager)?;
                    if !aggregate.distinct || state.seen.insert(distinct_key(&[&value])) {
                        state.add(aggregate.function, value)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The position of the group with these keys; adds it if it is new.
    fn find(&mut self, keys: Vec<Value>) -> usize {
        let next = self.groups.len();
        let position = *self.positions.entry(distinct_key(&keys)).or_insert(next);
        if position == next {
            let states = vec![State::default(); self.grouping.aggregates.len()];
            self.groups.push((keys, states));
        }
        position
    }

    /// The grouped rows.
    pub fn finish(self) -> impl Iterator<Item = Result<Vec<Value>>> {
        let aggregates = &self.grouping.aggregates;
        self.groups.into_iter().map(move |(mut row, states)| {
            for (state, aggregate) in states.into_iter().zip(aggregates) {
                row.push(state.result(aggregate.function)?);
            }
            Ok(row)
        })
    }
}

/// Equal rows, and only those, have equal keys. NULL counts as equal to NULL.
pub fn distinct_key(row: &[impl Borrow<Value>]) -> Vec<u8> {
    let mut key = Vec::new();
    for value in row {
        match value.borrow() {
            // 0.0 and -0.0 are equal.
            Value::Float(n) => put_value(&mut key, &Value::Float(n + 0.0)),
            // So are 1.5 and 1.50.
            Value::Decimal(n) => put_value(&mut key, &Value::Decimal(n.normal())),
            value => put_value(&mut key, value),
        }
    }
    key
}

/// The running total of one aggregate in one group. NULLs are left out.
#[derive(Clone, Default)]
pub struct State {
    count: i64,
    /// Wide enough that only the final result can be out of range.
    int_sum: i128,
    /// Set once a FLOAT was added; then `int_sum` stays 0.
    float_sum: Option<f64>,
    /// The same for DECIMAL.
    decimal_sum: Option<Decimal>,
    /// For MIN and MAX.
    best: Option<Value>,
    /// For DISTINCT: what was added already.
    seen: HashSet<Vec<u8>>,
}

impl State {
    /// For COUNT(*).
    pub fn add_row(&mut self) {
        self.count += 1;
    }

    pub fn add(&mut self, function: AggregateFunction, value: Value) -> Result<()> {
        if value == Value::Null {
            return Ok(());
        }
        self.count += 1;
        match function {
            AggregateFunction::Count => {}
            AggregateFunction::Sum | AggregateFunction::Avg => match value {
                Value::Int(n) => self.int_sum += i128::from(n),
                Value::Float(n) => self.float_sum = Some(self.float_sum.unwrap_or(0.0) + n),
                Value::Decimal(n) => {
                    let sum = self.decimal_sum.unwrap_or(Decimal::from(0)).plus(n);
                    self.decimal_sum = Some(sum.ok_or_else(|| out_of_range(function))?);
                }
                _ => {}
            },
            AggregateFunction::Min | AggregateFunction::Max => {
                let order = self.best.as_ref().and_then(|best| value.compare(best));
                let better = match order {
                    None => true, // the first value
                    Some(order) if function == AggregateFunction::Min => order.is_lt(),
                    Some(order) => order.is_gt(),
                };
                if better {
                    self.best = Some(value);
                }
            }
        }
        Ok(())
    }

    pub fn result(&self, function: AggregateFunction) -> Result<Value> {
        let float = |n: f64| {
            let value = n.is_finite().then_some(Value::Float(n));
            value.ok_or_else(|| out_of_range(function))
        };
        let count = self.count;
        match function {
            AggregateFunction::Count => Ok(Value::Int(self.count)),
            AggregateFunction::Min | AggregateFunction::Max => {
                Ok(self.best.clone().unwrap_or(Value::Null))
            }
            _ if self.count == 0 => Ok(Value::Null),
            AggregateFunction::Sum => match (self.float_sum, self.decimal_sum) {
                (Some(sum), _) => float(sum),
                (None, Some(sum)) => Ok(Value::Decimal(sum)),
                (None, None) => i64::try_from(self.int_sum)
                    .map(Value::Int)
                    .map_err(|_| out_of_range(function)),
            },
            AggregateFunction::Avg => {
                if let Some(sum) = self.decimal_sum {
                    let average = sum.divide(Decimal::from(count));
                    let average = average.ok_or_else(|| out_of_range(function))?;
                    return Ok(Value::Decimal(average));
                }
                let sum = self.float_sum.unwrap_or(self.int_sum as f64);
                float(sum / self.count as f64)
            }
        }
    }
}

fn out_of_range(function: AggregateFunction) -> Error {
    Error::Query(format!("the result of {function} is out of range"))
}
