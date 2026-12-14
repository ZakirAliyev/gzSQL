//! Window functions: they look at the rows around each row, but unlike GROUP BY
//! leave all rows in the result.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;

use crate::ast::{AggregateFunction, Edge, Frame, WindowFunction};
use crate::error::{Error, Result};
use crate::expr::Bound;
use crate::group::{State, distinct_key};
use crate::pager::Pager;
use crate::query::Row;
use crate::sort::compare_keys;
use crate::value::Value;

#[derive(Clone, PartialEq)]
pub struct Window {
    pub function: WindowFunction,
    /// For LAG and LEAD: the value, how far to go, and what to give if there is
    /// no row. Without a distance it is 1.
    pub values: Vec<Bound>,
    /// Rows with different values here do not see each other.
    pub partition: Vec<Bound>,
    pub order: Vec<(Bound, bool)>,
    pub frame: Option<Frame>,
}

impl Window {
    /// The expressions in it.
    pub fn parts(&self) -> impl Iterator<Item = &Bound> {
        let order = self.order.iter().map(|(expr, _)| expr);
        self.values.iter().chain(&self.partition).chain(order)
    }

    /// The same, to change them.
    pub fn parts_mut(&mut self) -> impl Iterator<Item = &mut Bound> {
        let order = self.order.iter_mut().map(|(expr, _)| expr);
        let values = self.values.iter_mut();
        values.chain(&mut self.partition).chain(order)
    }
}

/// What a window function needs to know about one row.
struct Line {
    /// Position in the list of rows.
    row: usize,
    partition: usize,
    order: Vec<Value>,
    values: Vec<Value>,
}

/// Appends the results of all functions to every row.
pub fn add_results(pager: &mut Pager, windows: &[Window], rows: &mut [Row]) -> Result<()> {
    for window in windows {
        let descending: Vec<bool> = window.order.iter().map(|(_, d)| *d).collect();
        let mut partitions = HashMap::new();
        let mut lines = Vec::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            let mut eval = |exprs: &mut dyn Iterator<Item = &Bound>| {
                let values = exprs.map(|expr| expr.eval(row, pager));
                values.collect::<Result<Vec<_>>>()
            };
            let next = partitions.len();
            let key = distinct_key(&eval(&mut window.partition.iter())?);
            lines.push(Line {
                row: i,
                partition: *partitions.entry(key).or_insert(next),
                order: eval(&mut window.order.iter().map(|(expr, _)| expr))?,
                values: eval(&mut window.values.iter())?,
            });
        }
        // Equal rows stay in the order they were found.
        lines.sort_by(|a, b| {
            let partition = a.partition.cmp(&b.partition);
            partition.then_with(|| compare_keys(&a.order, &b.order, &descending))
        });
        for lines in lines.chunk_by(|a, b| a.partition == b.partition) {
            window.run(pager, lines, &descending, &mut |row, value| {
                rows[row].push(value)
            })?;
        }
    }
    Ok(())
}

impl Window {
    /// Works out the results for one partition, whose lines are in order.
    fn run(
        &self,
        pager: &mut Pager,
        lines: &[Line],
        descending: &[bool],
        emit: &mut dyn FnMut(usize, Value),
    ) -> Result<()> {
        let mut total = Running::default();
        let mut group = 0;
        // The lines that are equal to the current one for ORDER BY.
        let mut peers = 0..0;
        for (i, line) in lines.iter().enumerate() {
            if i == peers.end {
                group += 1;
                let is_peer = |other: &Line| {
                    compare_keys(&line.order, &other.order, descending) == Ordering::Equal
                };
                peers = i..i + lines[i..].iter().take_while(|l| is_peer(l)).count();
            }
            let value = match self.function {
                WindowFunction::RowNumber => Value::Int(i as i64 + 1),
                WindowFunction::Rank => Value::Int(peers.start as i64 + 1),
                WindowFunction::DenseRank => Value::Int(group),
                WindowFunction::Ntile => ntile(i, lines.len(), &line.values[0])?,
                WindowFunction::Lag | WindowFunction::Lead => {
                    neighbour(self.function, lines, i, &line.values)
                }
                WindowFunction::FirstValue | WindowFunction::LastValue => {
                    let seen = &lines[self.seen(i, &peers, lines.len())];
                    let line = if self.function == WindowFunction::FirstValue {
                        seen.first()
                    } else {
                        seen.last()
                    };
                    line.map_or(Value::Null, |line| line.values[0].clone())
                }
                WindowFunction::Aggregate(function) => {
                    total.move_to(pager, function, lines, self.seen(i, &peers, lines.len()))?;
                    total.state.result(function)?
                }
            };
            emit(line.row, value);
        }
        Ok(())
    }

    /// The lines that count for line `i`. Without ROWS these are all up to the
    /// last one that is equal, or simply all if there is no ORDER BY.
    fn seen(&self, i: usize, peers: &Range<usize>, count: usize) -> Range<usize> {
        let Some(frame) = self.frame else {
            // Without ORDER BY all lines are equal.
            return 0..peers.end;
        };
        let place = |edge, behind| match edge {
            Edge::First => 0,
            Edge::Last => count,
            Edge::Row(distance) => {
                let place = (i as i64).saturating_add(distance).saturating_add(behind);
                usize::try_from(place).unwrap_or(0).min(count)
            }
        };
        let (start, end) = (place(frame.start, 0), place(frame.end, 1));
        start.min(end)..end
    }
}

/// An aggregate over a range of lines that moves forward.
#[derive(Default)]
struct Running {
    state: State,
    range: Range<usize>,
}

impl Running {
    fn move_to(
        &mut self,
        pager: &mut Pager,
        function: AggregateFunction,
        lines: &[Line],
        range: Range<usize>,
    ) -> Result<()> {
        // A range that only grows goes on from its old result. One that also
        // loses lines is added up again.
        if range.start != self.range.start || range.end < self.range.end {
            self.state = State::default();
            self.range = range.start..range.start;
        }
        pager.check_cancelled()?;
        for line in &lines[self.range.end..range.end] {
            match line.values.first() {
                None => self.state.add_row(), // COUNT(*)
                Some(value) => self.state.add(function, value.clone())?,
            }
        }
        self.range = range;
        Ok(())
    }
}

/// The number of the part that line `i` is in, if `count` lines are cut into
/// parts of equal size. The first parts get what is left over.
fn ntile(i: usize, count: usize, parts: &Value) -> Result<Value> {
    let parts = match parts {
        Value::Null => return Ok(Value::Null),
        Value::Int(n) if *n > 0 => usize::try_from(*n).unwrap_or(usize::MAX),
        _ => return Err(Error::Query("ntile needs a number above 0".into())),
    };
    let (size, larger) = (count / parts, count % parts);
    let in_larger = larger * (size + 1);
    let part = if i < in_larger {
        i / (size + 1)
    } else {
        larger + (i - in_larger) / size.max(1)
    };
    Ok(Value::Int(part as i64 + 1))
}

/// LAG and LEAD.
fn neighbour(function: WindowFunction, lines: &[Line], i: usize, values: &[Value]) -> Value {
    let distance = match values.get(1) {
        None => 1,
        Some(Value::Int(n)) => *n,
        Some(_) => return Value::Null,
    };
    let place = match function {
        WindowFunction::Lag => (i as i64).checked_sub(distance),
        _ => (i as i64).checked_add(distance),
    };
    let place = place.and_then(|place| usize::try_from(place).ok());
    match place.and_then(|place| lines.get(place)) {
        Some(line) => line.values[0].clone(),
        None => values.get(2).cloned().unwrap_or(Value::Null),
    }
}
