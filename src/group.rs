//! GROUP BY and the aggregate functions.
//!
//! Grouping turns the rows of a query into new rows, one per group: first the
//! values of the GROUP BY expressions, then the results of the aggregates. What
//! comes after (HAVING, ORDER BY, the result columns) works on these rows.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};

use crate::ast::{AggregateFunction, Column};
use crate::codec::put_value;
use crate::error::{Error, Result};
use crate::expr::{Aggregate, Bound};
use crate::value::Value;

pub struct Grouping<'a> {
    pub keys: Vec<Bound>,
    pub aggregates: Vec<Aggregate>,
    /// The columns of the rows before grouping.
    pub columns: &'a [&'a Column],
}

impl Grouping<'_> {
    /// Changes an expression to read the grouped row instead of the old one.
    pub fn rewrite(&self, expr: &mut Bound) -> Result<()> {
        if let Some(i) = self.keys.iter().position(|key| key == expr) {
            *expr = Bound::Column(i);
            return Ok(());
        }
        if let Bound::Column(i) = expr {
            // Aggregates were numbered as if they followed the old columns.
            let Some(aggregate) = i.checked_sub(self.columns.len()) else {
                return Err(Error::Query(format!(
                    "column \"{}\" must be in GROUP BY or inside a function such as COUNT",
                    self.columns[*i].name
                )));
            };
            *i = self.keys.len() + aggregate;
            return Ok(());
        }
        expr.parts_mut()
            .into_iter()
            .try_for_each(|part| self.rewrite(part))
    }
}

/// Collects the rows into groups. Only the running totals stay in memory.
pub struct Groups<'a> {
    grouping: &'a Grouping<'a>,
    /// The position in `groups` for each combination of key values.
    positions: HashMap<Vec<u8>, usize>,
    /// In the order in which they were first seen.
    groups: Vec<(Vec<Value>, Vec<State>)>,
}

impl<'a> Groups<'a> {
    pub fn new(grouping: &'a Grouping<'a>) -> Groups<'a> {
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

    pub fn add(&mut self, row: &[Value]) -> Result<()> {
        let grouping = self.grouping;
        let keys = grouping.keys.iter().map(|key| key.eval(row));
        let position = self.find(keys.collect::<Result<_>>()?);
        let states = &mut self.groups[position].1;
        for (state, aggregate) in states.iter_mut().zip(&grouping.aggregates) {
            match &aggregate.argument {
                None => state.count += 1,
                Some(argument) => {
                    let value = argument.eval(row)?;
                    if !aggregate.distinct || state.seen.insert(distinct_key(&[&value])) {
                        state.add(aggregate.function, value);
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
                row.push(state.finish(aggregate.function)?);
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
            value => put_value(&mut key, value),
        }
    }
    key
}

/// The running total of one aggregate in one group. NULLs are left out.
#[derive(Clone, Default)]
struct State {
    count: i64,
    /// Wide enough that only the final result can be out of range.
    int_sum: i128,
    /// Set once a FLOAT was added; then `int_sum` stays 0.
    float_sum: Option<f64>,
    /// For MIN and MAX.
    best: Option<Value>,
    /// For DISTINCT: what was added already.
    seen: HashSet<Vec<u8>>,
}

impl State {
    fn add(&mut self, function: AggregateFunction, value: Value) {
        if value == Value::Null {
            return;
        }
        self.count += 1;
        match function {
            AggregateFunction::Count => {}
            AggregateFunction::Sum | AggregateFunction::Avg => match value {
                Value::Int(n) => self.int_sum += i128::from(n),
                Value::Float(n) => self.float_sum = Some(self.float_sum.unwrap_or(0.0) + n),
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
    }

    fn finish(self, function: AggregateFunction) -> Result<Value> {
        let out_of_range = || Error::Query(format!("the result of {function} is out of range"));
        let float = |n: f64| {
            let value = n.is_finite().then_some(Value::Float(n));
            value.ok_or_else(out_of_range)
        };
        match function {
            AggregateFunction::Count => Ok(Value::Int(self.count)),
            AggregateFunction::Min | AggregateFunction::Max => Ok(self.best.unwrap_or(Value::Null)),
            _ if self.count == 0 => Ok(Value::Null),
            AggregateFunction::Sum => match self.float_sum {
                Some(sum) => float(sum),
                None => i64::try_from(self.int_sum)
                    .map(Value::Int)
                    .map_err(|_| out_of_range()),
            },
            AggregateFunction::Avg => {
                let sum = self.float_sum.unwrap_or(self.int_sum as f64);
                float(sum / self.count as f64)
            }
        }
    }
}
