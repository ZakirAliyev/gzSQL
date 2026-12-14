//! Decides how to run a query: in which order to read the tables, where an
//! index helps, and how to find matching rows for a join.
//!
//! Costs are counted in "rows read during a full scan". They only need to be
//! good enough to tell a fast plan from a slow one.

use std::sync::Arc;

use crate::ast::{CompareOp, IndexKind};
use crate::btree;
use crate::catalog::{Index, Table};
use crate::codec::{
    MAX_KEY, MIN_KEY, NULL_KEY, first_key_len, prefix_keys, put_index_key, split_entry, text_limit,
};
use crate::error::Result;
use crate::expr::{Bound, Nested, like_prefix};
use crate::pager::Pager;
use crate::value::{DataType, Value};

/// Finding a row through an index costs about this many scanned rows. The rows
/// of one search are read in file order, so pages are rarely read twice.
const LOOKUP_COST: f64 = 3.0;
/// The same when a join searches again and again: the rows are all over the
/// file, and each may need its own read from the disk.
const JOIN_LOOKUP_COST: f64 = 30.0;
/// The same for rows read in the order of an index. The pages are those that
/// the reader has just seen a little more often.
const ORDERED_LOOKUP_COST: f64 = 10.0;
/// Sorting one row of the result.
const SORT_COST: f64 = 2.0;
/// Putting a row into a hash table. In time it is nearer to 1, but the table
/// is kept in memory, so prefer to build it from the smaller side.
const HASH_COST: f64 = 4.0;
/// Which part of the rows passes a condition we know nothing about.
const GUESS_EQUAL: f64 = 0.1;
const GUESS_OTHER: f64 = 0.33;

/// The values of longer lists are not looked up one by one.
const MAX_LIST: usize = 10_000;

/// Tables per query; each is one bit in a `TableSet`.
pub const MAX_TABLES: usize = 32;
type TableSet = u32;

/// A table in the query, and where its columns start in the long row.
#[derive(Clone)]
pub struct Source {
    pub name: String,
    pub offset: usize,
    pub kind: SourceKind,
}

#[derive(Clone)]
pub enum SourceKind {
    Table(Arc<Table>),
    /// A query in FROM, a view or a name given by WITH.
    Query {
        query: Nested,
        is_named: bool,
        /// Its rows are used again and again, so keep them in memory.
        keep: bool,
    },
}

impl Source {
    pub fn width(&self) -> usize {
        match &self.kind {
            SourceKind::Table(table) => table.columns.len(),
            SourceKind::Query { query, .. } => query.query.columns.len(),
        }
    }

    pub fn range(&self) -> std::ops::Range<usize> {
        self.offset..self.offset + self.width()
    }

    /// The name and the type of a column, counted from its own first one.
    pub fn column(&self, i: usize) -> (String, Option<DataType>) {
        match &self.kind {
            SourceKind::Table(table) => {
                let column = &table.columns[i];
                (column.name.clone(), Some(column.data_type))
            }
            SourceKind::Query { query, .. } => query.query.columns[i].clone(),
        }
    }

    fn types(&self) -> impl Iterator<Item = DataType> {
        (0..self.width()).map(|i| match &self.kind {
            SourceKind::Table(table) => table.columns[i].data_type,
            SourceKind::Query { query, .. } => query.query.columns[i].1.unwrap_or(DataType::Text),
        })
    }

    /// `None` if it is a query.
    pub fn table(&self) -> Option<&Arc<Table>> {
        match &self.kind {
            SourceKind::Table(table) => Some(table),
            SourceKind::Query { .. } => None,
        }
    }

    fn indexes(&self) -> &[Index] {
        self.table().map_or(&[], |table| &table.indexes)
    }
}

/// One part of WHERE or ON, with the tables it needs.
#[derive(Clone)]
pub struct Condition {
    bound: Bound,
    tables: TableSet,
}

impl Condition {
    pub fn list(conditions: &[Bound], sources: &[Source]) -> Vec<Condition> {
        let table_of = |column| sources.iter().position(|s| s.range().contains(&column));
        let conditions = conditions.iter().map(|bound| {
            let mut tables = 0;
            bound.visit_columns(&mut |c| tables |= table_of(c).map_or(0, |t| 1 << t));
            Condition {
                bound: bound.clone(),
                tables,
            }
        });
        conditions.collect()
    }
}

/// Index keys from `lower` to `upper`, both included, and those that begin with
/// `upper`: it may cover only the first columns of the index.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRange {
    pub lower: Vec<u8>,
    pub upper: Vec<u8>,
}

impl KeyRange {
    /// Everything that begins with `key`.
    pub fn only(key: Vec<u8>) -> KeyRange {
        KeyRange {
            lower: key.clone(),
            upper: key,
        }
    }

    pub fn ends_before(&self, key: &[u8]) -> bool {
        key[..key.len().min(self.upper.len())] > self.upper[..]
    }

    /// Lies behind every entry of the range, whatever its row number.
    pub fn end(&self) -> Vec<u8> {
        [&self.upper[..], &[255; 9]].concat()
    }
}

/// How to read one table. An index may return a few rows too many (`>` is
/// treated as `>=`, long text is cut), so conditions are always checked again.
#[derive(Clone)]
pub enum Access {
    Scan,
    /// Position of the index in the table's list, and the parts to read: in
    /// order, without overlap.
    Index(usize, Vec<KeyRange>),
    /// The same, but the rows come in the order of the index.
    Ordered {
        index: usize,
        ranges: Vec<KeyRange>,
        backward: bool,
    },
    /// Rows whose numbers are known already.
    Rows(Vec<u64>),
}

pub enum Method {
    /// Read the table; only for the first one.
    Read(Access),
    /// For each row so far, look up these values in an index of this table,
    /// whose first columns they belong to.
    Lookup { index: usize, keys: Vec<Bound> },
    /// Read the table once into a hash table, then find the partners of each
    /// row so far in it. Without keys, every row is tried with every row.
    Hash {
        access: Access,
        /// Conditions on this table alone.
        filter: Vec<Bound>,
        /// Pairs that must be equal: a column of this table (counted from its
        /// own first column), and a value from the row so far.
        keys: Vec<(usize, Bound)>,
    },
}

/// Adds one more table to the rows found so far.
pub struct Step {
    /// Which table, as a position in the list of sources.
    pub source: usize,
    pub method: Method,
    /// What makes two rows partners.
    pub on: Vec<Bound>,
    /// Keep a row that has no partner, with NULLs.
    pub left: bool,
    /// Checked after those NULLs are filled in.
    pub after: Vec<Bound>,
    /// Estimated number of rows after this step.
    pub rows: f64,
    cost: f64,
}

/// How to run a query.
#[derive(Default)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// The rows come sorted by this many of the first columns of ORDER BY, as
    /// far as the index knows: of long texts it has only the beginning.
    pub presorted: usize,
    /// How much of a text that is.
    pub text_limit: usize,
    pub cost: f64,
}

/// An order in which the rows are needed.
pub struct Wish {
    /// The columns, each with its direction: true is descending.
    pub columns: Vec<(usize, bool)>,
    /// Whether the query is sorted by more than these.
    pub has_more: bool,
    /// How many of the first rows are needed.
    pub rows: f64,
    /// The same query will run again and again, so do not risk a plan that may
    /// be slow when a guess is wrong.
    pub is_repeated: bool,
}

/// What the planner knows about one table.
struct Info {
    access: Access,
    access_cost: f64,
    /// All rows, and those that pass the conditions on this table alone.
    total: f64,
    rows: f64,
    /// For each index, what the conditions say about it.
    limits: Vec<Option<Limits>>,
    /// For each index, how many rows share the values of its first column, of
    /// its first two, and so on, on average. All 0 if the query has no use for
    /// them.
    rows_per_value: Vec<Vec<f64>>,
}

/// The part of an index that the conditions leave over.
struct Limits {
    ranges: Vec<KeyRange>,
    /// How many of the first columns have conditions that are used here.
    columns: usize,
    /// How many of the first columns can have only one value.
    fixed: usize,
    rows: f64,
}

struct Planner<'a> {
    sources: &'a [Source],
    /// For a LEFT JOIN, its ON conditions.
    left_on: &'a [Option<Vec<Condition>>],
    /// WHERE and the ON of all other joins; these mean the same thing.
    filter: &'a [Condition],
    infos: Vec<Info>,
    types: Vec<DataType>,
}

/// `left_on[i]` is set if table i was added by a LEFT JOIN.
pub fn plan(
    pager: &mut Pager,
    sources: &[Source],
    left_on: &[Option<Vec<Condition>>],
    filter: &[Condition],
    wish: Option<&Wish>,
) -> Result<Plan> {
    if sources.is_empty() {
        return Ok(Plan::default());
    }
    // The columns for which it matters how many rows share a value: those of
    // joins, and those that only sort a part of the order.
    let mut shared = Vec::new();
    let conditions = left_on.iter().flatten().flatten().chain(filter);
    for condition in conditions.filter(|c| c.tables.count_ones() > 1) {
        condition.bound.visit_columns(&mut |c| shared.push(c));
    }
    if let Some(wish) = wish.filter(|wish| wish.has_more || wish.columns.len() > 1) {
        shared.extend(wish.columns.iter().map(|(column, _)| *column));
    }
    let mut infos = Vec::new();
    for (i, source) in sources.iter().enumerate() {
        // WHERE runs after the NULLs of a LEFT JOIN are added, so it must not
        // remove rows of that table before the join.
        let conditions = left_on[i].as_deref().unwrap_or(filter);
        let own = conditions.iter().filter(|c| c.tables == 1 << i);
        let own: Vec<Bound> = own.map(|c| c.bound.clone()).collect();
        infos.push(match &source.kind {
            SourceKind::Table(table) => table_info(pager, table, source.offset, &own, &shared)?,
            SourceKind::Query { query, .. } => {
                let total = query.estimate(pager)?;
                Info {
                    access: Access::Scan,
                    access_cost: total,
                    total,
                    rows: total * own.iter().map(guess).product::<f64>(),
                    limits: Vec::new(),
                    rows_per_value: Vec::new(),
                }
            }
        });
    }
    let planner = Planner {
        sources,
        left_on,
        filter,
        infos,
        types: sources.iter().flat_map(Source::types).collect(),
    };

    // A LEFT JOIN depends on what comes before it, so keep the written order.
    let keeps_order = left_on.iter().any(Option::is_some);
    // Otherwise try each table as the first one.
    let first_ones = if keeps_order { 0..1 } else { 0..sources.len() };
    let mut best: Option<Plan> = None;
    for first in first_ones {
        let steps = planner.steps(first, None, keeps_order);
        let rows = steps.last().map_or(0.0, |step| step.rows);
        let mut consider = |steps: Vec<Step>, presorted, text_limit, unsorted: f64| {
            let cost = steps.iter().map(|s| s.cost + s.rows).sum::<f64>();
            let cost = cost + SORT_COST * unsorted;
            if best.as_ref().is_none_or(|best| cost < best.cost) {
                best = Some(Plan {
                    steps,
                    presorted,
                    text_limit,
                    cost,
                });
            }
        };
        if let Some(wish) = wish {
            for index in 0..sources[first].indexes().len() {
                let Some(ordered) = planner.ordered(first, index, wish, rows) else {
                    continue;
                };
                let steps = planner.steps(first, Some(ordered.step), keeps_order);
                let columns = sources[first].indexes()[index].columns.len();
                let limit = text_limit(columns);
                let is_complete = ordered.columns == wish.columns.len() && !wish.has_more;
                let rows = steps.last().map_or(0.0, |step| step.rows);
                let unsorted = if is_complete { 0.0 } else { rows };
                consider(steps, ordered.columns, limit, unsorted);
            }
        }
        consider(steps, 0, 0, if wish.is_some() { rows } else { 0.0 });
    }
    Ok(best.unwrap_or_default())
}

/// The best way to read a single table, for UPDATE and DELETE.
pub fn plan_access(pager: &mut Pager, table: &Table, filter: &[Bound]) -> Result<Access> {
    Ok(table_info(pager, table, 0, filter, &[])?.access)
}

/// `offset` is where the table's columns start in the long row. `shared` are the
/// columns for which `Info::rows_per_value` matters.
fn table_info(
    pager: &mut Pager,
    table: &Table,
    offset: usize,
    conditions: &[Bound],
    shared: &[usize],
) -> Result<Info> {
    let total = btree::estimate_count(pager, table.root)?;
    let mut info = Info {
        access: Access::Scan,
        access_cost: total,
        total,
        rows: total,
        limits: Vec::new(),
        rows_per_value: Vec::new(),
    };
    for (i, index) in table.indexes.iter().enumerate() {
        let is_shared = |column: &usize| shared.contains(&(offset + column));
        let averages = if index.columns.iter().any(is_shared) {
            rows_per_value(pager, table, index, total)?
        } else {
            vec![0.0; index.columns.len()]
        };
        info.rows_per_value.push(averages);
        let mut limits = index_limits(table, index, offset, conditions);
        if let Some(limits) = &mut limits {
            for range in &limits.ranges {
                limits.rows += estimate_range(pager, index, range, total)?;
            }
            let cost = LOOKUP_COST * (limits.ranges.len() as f64 + limits.rows);
            if cost < info.access_cost {
                info.access_cost = cost;
                info.access = Access::Index(i, limits.ranges.clone());
            }
        }
        info.limits.push(limits);
    }

    // Each condition counts once. The index that knows most about several
    // columns together goes first.
    let limits = table.indexes.iter().zip(&info.limits);
    let mut known: Vec<(&[usize], f64)> = limits
        .filter_map(|(index, limits)| {
            let limits = limits.as_ref()?;
            Some((&index.columns[..limits.columns], limits.rows))
        })
        .collect();
    known.sort_by_key(|(columns, _)| std::cmp::Reverse(columns.len()));
    let mut known_columns: Vec<usize> = Vec::new();
    for (columns, rows) in known {
        if !columns.iter().any(|column| known_columns.contains(column)) {
            known_columns.extend(columns);
            info.rows *= rows / total.max(1.0);
        }
    }
    for condition in conditions {
        let known = known_columns.iter().any(|column| {
            let data_type = table.columns[*column].data_type;
            part_ranges(condition, offset + column, data_type, usize::MAX).is_some()
        });
        if !known {
            info.rows *= guess(condition);
        }
    }
    Ok(info)
}

/// What the conditions say about an index. `None` if it is nothing useful.
fn index_limits(
    table: &Table,
    index: &Index,
    offset: usize,
    conditions: &[Bound],
) -> Option<Limits> {
    let mut limits = Limits {
        ranges: vec![KeyRange::only(Vec::new())],
        columns: 0,
        fixed: 0,
        rows: 0.0,
    };
    let text_limit = text_limit(index.columns.len());
    for column in &index.columns {
        let data_type = table.columns[*column].data_type;
        let ranges = key_ranges(conditions, offset + column, data_type, text_limit);
        let Some(ranges) = ranges else { break };
        let count = limits.ranges.len() * ranges.len();
        if limits.columns > 0 && count > MAX_LIST {
            break;
        }
        // Every value of the columns before it, with every range of this one.
        let before = std::mem::take(&mut limits.ranges);
        for before in &before {
            limits.ranges.extend(ranges.iter().map(|range| KeyRange {
                lower: [&before.lower[..], &range.lower].concat(),
                upper: [&before.upper[..], &range.upper].concat(),
            }));
        }
        limits.columns += 1;
        // The next column is only sorted among equal values of this one.
        if ranges.iter().any(|range| range.lower != range.upper) {
            break;
        }
        if limits.fixed + 1 == limits.columns && ranges.len() == 1 {
            limits.fixed += 1;
        }
    }
    (limits.columns > 0).then_some(limits)
}

fn guess(condition: &Bound) -> f64 {
    match condition {
        Bound::Compare(_, CompareOp::Eq, _)
        | Bound::In { negated: false, .. }
        | Bound::InQuery { negated: false, .. } => GUESS_EQUAL,
        _ => GUESS_OTHER,
    }
}

fn estimate_range(pager: &mut Pager, index: &Index, range: &KeyRange, total: f64) -> Result<f64> {
    let part = btree::estimate_part(pager, index.root, &range.lower, &range.end())?;
    Ok(part * total)
}

/// Looks at a few entries spread over the index. See `Info::rows_per_value`.
fn rows_per_value(pager: &mut Pager, table: &Table, index: &Index, total: f64) -> Result<Vec<f64>> {
    let (mut sums, mut samples) = (
        vec![0.0; index.columns.len()],
        vec![0.0; index.columns.len()],
    );
    // All columns of a UNIQUE index together need no look.
    let unknown = index.columns.len() - usize::from(index.kind != IndexKind::Plain);
    let positions = [0.1, 0.3, 0.5, 0.7, 0.9];
    for position in positions.into_iter().filter(|_| unknown > 0) {
        let Some(key) = btree::key_near(pager, index.root, position)? else {
            break;
        };
        let (values, _) = split_entry(&key)?;
        let mut len = 0;
        for (i, column) in index.columns[..unknown].iter().enumerate() {
            let rest = &values[len..];
            if rest.starts_with(NULL_KEY) {
                break; // it equals nothing
            }
            len += first_key_len(rest, table.columns[*column].data_type)?;
            let range = KeyRange::only(values[..len].to_vec());
            sums[i] += estimate_range(pager, index, &range, total)?;
            samples[i] += 1.0;
        }
    }
    let averages = sums.iter().zip(&samples);
    let averages = averages.map(|(sum, samples)| if *samples > 0.0 { sum / samples } else { 0.0 });
    let mut averages: Vec<f64> = averages.collect();
    averages[unknown..].fill(1.0);
    Ok(averages)
}

/// The first step of a plan that reads a table in the order of an index.
struct Ordered {
    step: Step,
    /// How many columns of the wish it fulfils.
    columns: usize,
}

impl Planner<'_> {
    fn steps(&self, first: usize, start: Option<Step>, keeps_order: bool) -> Vec<Step> {
        let mut steps = vec![start.unwrap_or_else(|| self.step(first, 0, 1.0))];
        let mut joined: TableSet = 1 << first;
        while steps.len() < self.sources.len() {
            let rows = steps.last().map_or(1.0, |s| s.rows);
            let next = if keeps_order {
                Some(self.step(steps.len(), joined, rows))
            } else {
                // Always add the cheapest one.
                let others = (0..self.sources.len()).filter(|i| joined & 1 << i == 0);
                others
                    .map(|i| self.step(i, joined, rows))
                    .min_by(|a, b| (a.cost + a.rows).total_cmp(&(b.cost + b.rows)))
            };
            let Some(next) = next else { break };
            joined |= 1 << next.source;
            steps.push(next);
        }
        steps
    }

    /// How to read table `i` in the order of an index, if that helps. Without it
    /// the whole query would give `result` rows.
    fn ordered(&self, i: usize, index: usize, wish: &Wish, result: f64) -> Option<Ordered> {
        let (source, info) = (&self.sources[i], &self.infos[i]);
        let limits = info.limits[index].as_ref();
        let columns = &source.indexes()[index].columns;
        let (mut found, mut used, mut backward) = (0, 0, None);
        for (n, column) in columns.iter().enumerate() {
            let Some((wanted, descending)) = wish.columns.get(found) else {
                break;
            };
            if *wanted == source.offset + column && backward.is_none_or(|b| b == *descending) {
                backward = Some(*descending);
                (found, used) = (found + 1, n + 1);
            } else if limits.is_none_or(|limits| n >= limits.fixed) {
                break; // a column with only one value changes nothing
            }
        }
        let backward = backward?;
        if wish.is_repeated {
            let conditions = self.filter.iter().filter(|c| c.tables == 1 << i);
            let columns = &columns[..limits.map_or(0, |limits| limits.columns)];
            let types = |column: &usize| self.types[source.offset + column];
            for condition in conditions {
                let is_used = columns.iter().any(|column| {
                    let place = source.offset + column;
                    part_ranges(&condition.bound, place, types(column), usize::MAX).is_some()
                });
                if !is_used {
                    return None;
                }
            }
        }
        let mut needed = wish.rows;
        if found < wish.columns.len() || wish.has_more {
            // Rows that are equal so far must all be there to be sorted.
            needed += info.rows_per_value[index][used - 1];
        }
        let part = (needed / result.max(1.0)).min(1.0);
        let (ranges, rows) = match limits {
            Some(limits) => (limits.ranges.clone(), limits.rows),
            None => (vec![KeyRange::only(Vec::new())], info.total),
        };
        let mut step = self.step(i, 0, 1.0);
        step.method = Method::Read(Access::Ordered {
            index,
            ranges,
            backward,
        });
        step.rows *= part;
        step.cost = ORDERED_LOOKUP_COST * (1.0 + rows * part);
        Some(Ordered {
            step,
            columns: found,
        })
    }

    /// The best way to add table `i` to `outer` rows made of the `joined` tables.
    fn step(&self, i: usize, joined: TableSet, outer: f64) -> Step {
        let (source, info) = (&self.sources[i], &self.infos[i]);
        let this: TableSet = 1 << i;
        let is_first = joined == 0;
        // WHERE conditions that can be checked now but could not before.
        // Those without any table are checked at the first step.
        let ready = self.filter.iter().filter(|c| {
            let is_new = c.tables & this != 0 || (is_first && c.tables == 0);
            is_new && c.tables & !(joined | this) == 0
        });
        let bounds = |list: &[&Condition]| list.iter().map(|c| c.bound.clone()).collect();

        let left = self.left_on[i].is_some();
        let (on, after): (Vec<&Condition>, Vec<&Condition>) = match &self.left_on[i] {
            Some(on) => (on.iter().collect(), ready.collect()),
            None => (ready.collect(), Vec::new()),
        };
        if is_first {
            return Step {
                source: i,
                method: Method::Read(info.access.clone()),
                on: bounds(&on),
                left,
                after: bounds(&after),
                rows: info.rows,
                cost: info.access_cost,
            };
        }

        let (own, between): (Vec<&Condition>, Vec<&Condition>) =
            on.iter().partition(|c| c.tables & !this == 0);
        let mut keys: Vec<(usize, Bound)> = Vec::new();
        let mut rows = outer * info.rows;
        for condition in &between {
            match self.equal_pair(condition, i) {
                Some((column, value)) => keys.push((column - source.offset, value)),
                None => rows *= guess(&condition.bound),
            }
        }
        rows /= self.different_keys(i, &keys);
        if left {
            rows = rows.max(outer);
        }

        let tries = if keys.is_empty() { info.rows } else { 1.0 };
        let mut cost = info.access_cost + HASH_COST * info.rows + outer * tries;
        let mut lookup = None;
        for (index, averages) in info.rows_per_value.iter().enumerate() {
            let columns = &source.indexes()[index].columns;
            let Some(values) = self.lookup_values(source, columns, &keys, &own) else {
                continue;
            };
            let lookup_cost = outer * JOIN_LOOKUP_COST * (1.0 + averages[values.len() - 1]);
            if lookup_cost < cost {
                cost = lookup_cost;
                let keys = values;
                lookup = Some(Method::Lookup { index, keys });
            }
        }
        let (method, on) = match lookup {
            Some(lookup) => (lookup, bounds(&on)),
            None => {
                let hash = Method::Hash {
                    access: info.access.clone(),
                    filter: bounds(&own),
                    keys,
                };
                (hash, bounds(&between))
            }
        };
        Step {
            source: i,
            method,
            on,
            left,
            after: bounds(&after),
            rows,
            cost,
        }
    }

    /// The values that a join can look up in an index with these columns: one
    /// for each of the first ones. `keys` are the values from other tables, and
    /// `own` the conditions on this table alone.
    fn lookup_values(
        &self,
        source: &Source,
        columns: &[usize],
        keys: &[(usize, Bound)],
        own: &[&Condition],
    ) -> Option<Vec<Bound>> {
        let mut values = Vec::new();
        let mut is_join = false;
        for column in columns {
            let expected = self.types[source.offset + column];
            let fits = |value: &Bound| {
                let actual = value.data_type(&self.types);
                actual.is_some_and(|actual| actual.widens_to(expected))
            };
            let key = keys.iter().find(|(c, value)| c == column && fits(value));
            let value = match key {
                Some((_, value)) => {
                    is_join = true;
                    Some(value)
                }
                None => own.iter().find_map(|condition| match &condition.bound {
                    Bound::Compare(left, CompareOp::Eq, right) => match (&**left, &**right) {
                        (Bound::Column(c), value @ Bound::Literal(_))
                        | (value @ Bound::Literal(_), Bound::Column(c))
                            if *c == source.offset + column && fits(value) =>
                        {
                            Some(value)
                        }
                        _ => None,
                    },
                    _ => None,
                }),
            };
            match value {
                Some(value) => values.push(value.clone()),
                None => break,
            }
        }
        is_join.then_some(values)
    }

    /// How many different combinations of values a join on `keys` compares.
    fn different_keys(&self, i: usize, keys: &[(usize, Bound)]) -> f64 {
        let info = &self.infos[i];
        // An index knows about several columns together.
        let (mut together, mut different) = (&[][..], 1.0);
        let indexes = self.sources[i].indexes().iter().zip(&info.rows_per_value);
        for (index, averages) in indexes {
            let is_key = |column: &&usize| keys.iter().any(|(c, _)| c == *column);
            let count = index.columns.iter().take_while(is_key).count();
            if count > 1 && count > together.len() {
                together = &index.columns[..count];
                different = (info.total / averages[count - 1].max(1.0)).max(1.0);
            }
        }
        let others = keys.iter().filter(|(column, _)| !together.contains(column));
        let offset = self.sources[i].offset;
        let others = others.map(|(column, value)| self.distinct_values(offset + column, value));
        different * others.product::<f64>()
    }

    /// For `this.column = value from other tables`, the column and the value.
    fn equal_pair(&self, condition: &Condition, i: usize) -> Option<(usize, Bound)> {
        let Bound::Compare(left, CompareOp::Eq, right) = &condition.bound else {
            return None;
        };
        let own = self.sources[i].range();
        for (column, value) in [(left, right), (right, left)] {
            if let Bound::Column(c) = **column
                && own.contains(&c)
            {
                let mut uses_own = false;
                value.visit_columns(&mut |c| uses_own |= own.contains(&c));
                if !uses_own {
                    return Some((c, (**value).clone()));
                }
            }
        }
        None
    }

    /// How many different values a join on `column = value` compares. An index
    /// on either side tells; without one, guess that the smaller table has no
    /// duplicates, as with users and their orders.
    fn distinct_values(&self, column: usize, value: &Bound) -> f64 {
        let mut columns = vec![column];
        if let Bound::Column(other) = value {
            columns.push(*other);
        }
        let (mut known, mut smallest) = (None, f64::MAX);
        for column in columns {
            let sources = self.sources.iter().zip(&self.infos);
            for (source, info) in sources.filter(|(s, _)| s.range().contains(&column)) {
                smallest = smallest.min(info.total);
                let indexes = source.indexes().iter().zip(&info.rows_per_value);
                for (index, averages) in indexes {
                    if source.offset + index.columns[0] == column {
                        let distinct = info.total / averages[0].max(1.0);
                        known = Some(distinct.max(known.unwrap_or(0.0)));
                    }
                }
            }
        }
        known.unwrap_or(smallest).max(1.0)
    }
}

/// Describes the plan for EXPLAIN, with one line for each step.
pub fn describe(steps: &[Step], sources: &[Source]) -> Vec<String> {
    let mut lines = Vec::new();
    for step in steps {
        let source = &sources[step.source];
        let index_name = |i: &usize| &source.indexes()[*i].name;
        let read = |access: &Access| match access {
            Access::Scan if source.table().is_none() => "the query below".to_string(),
            Access::Scan => "full scan".to_string(),
            Access::Index(i, _) => format!("index {}", index_name(i)),
            Access::Ordered {
                index, backward, ..
            } => {
                let order = if *backward { "reverse order" } else { "order" };
                format!("index {} in {order}", index_name(index))
            }
            Access::Rows(_) => "known rows".to_string(),
        };
        let how = match &step.method {
            Method::Read(access) => read(access),
            Method::Lookup { index, .. } => {
                format!("index {} for each row", index_name(index))
            }
            Method::Hash { access, keys, .. } if keys.is_empty() => {
                format!("{}, then every pair of rows", read(access))
            }
            Method::Hash { access, .. } => format!("{}, then hash table", read(access)),
        };
        let verb = match (&step.method, step.left) {
            (Method::Read(_), _) => "read",
            (_, false) => "join",
            (_, true) => "left join",
        };
        let rows = step.rows.round();
        lines.push(format!("{verb} {}: {how} (about {rows} rows)", source.name));
    }
    lines
}

// ---- index ranges ----

/// The parts of an index that the conditions allow, or `None` if they say
/// nothing useful about the column.
fn key_ranges(
    conditions: &[Bound],
    column: usize,
    data_type: DataType,
    limit: usize,
) -> Option<Vec<KeyRange>> {
    let parts = conditions.iter();
    parts
        .filter_map(|condition| part_ranges(condition, column, data_type, limit))
        .reduce(|a, b| in_both(&a, &b))
}

/// What two sorted lists of ranges have in common.
fn in_both(a: &[KeyRange], b: &[KeyRange]) -> Vec<KeyRange> {
    let mut common = Vec::new();
    let (mut i, mut j) = (0, 0);
    while let (Some(x), Some(y)) = (a.get(i), b.get(j)) {
        let lower = x.lower.clone().max(y.lower.clone());
        let upper = x.upper.clone().min(y.upper.clone());
        common.extend(range(lower, upper));
        if x.upper <= y.upper {
            i += 1;
        } else {
            j += 1;
        }
    }
    common
}

/// Empty if nothing lies between the two.
fn range(lower: Vec<u8>, upper: Vec<u8>) -> Vec<KeyRange> {
    if lower <= upper {
        vec![KeyRange { lower, upper }]
    } else {
        Vec::new()
    }
}

fn single_keys(mut keys: Vec<Vec<u8>>) -> Vec<KeyRange> {
    keys.sort_unstable();
    keys.dedup();
    let ranges = keys.into_iter().flat_map(|key| range(key.clone(), key));
    ranges.collect()
}

fn part_ranges(
    part: &Bound,
    column: usize,
    data_type: DataType,
    limit: usize,
) -> Option<Vec<KeyRange>> {
    let column_key = |value: &Value| column_key(value, data_type, limit);
    let is_column = |bound: &Bound| matches!(bound, Bound::Column(c) if *c == column);
    let (op, value) = match part {
        Bound::IsNull {
            expr,
            negated: false,
        } if is_column(expr) => return Some(range(NULL_KEY.to_vec(), NULL_KEY.to_vec())),
        Bound::IsNull {
            expr,
            negated: true,
        } if is_column(expr) => return Some(range(MIN_KEY.to_vec(), MAX_KEY.to_vec())),
        Bound::In {
            expr,
            list,
            negated: false,
        } if is_column(expr) => {
            let mut keys = Vec::new();
            for item in list {
                match item {
                    Bound::Literal(Value::Null) => {} // equals nothing
                    Bound::Literal(value) => keys.push(column_key(value)?),
                    _ => return None,
                }
            }
            return Some(single_keys(keys));
        }
        Bound::InQuery {
            expr,
            query,
            negated: false,
            ..
        } if is_column(expr) => {
            let found = query.known()?;
            if found.rows.len() > MAX_LIST {
                return None;
            }
            let mut keys = Vec::new();
            for row in &found.rows {
                if row[0] != Value::Null {
                    keys.push(column_key(&row[0])?);
                }
            }
            return Some(single_keys(keys));
        }
        Bound::Between {
            expr,
            low,
            high,
            negated: false,
        } if is_column(expr) => {
            let key = |bound: &Bound| match bound {
                Bound::Literal(value) => column_key(value),
                _ => None,
            };
            let (low, high) = (key(low), key(high));
            if low.is_none() && high.is_none() {
                return None;
            }
            return Some(range(
                low.unwrap_or(MIN_KEY.to_vec()),
                high.unwrap_or(MAX_KEY.to_vec()),
            ));
        }
        Bound::Like {
            expr,
            pattern,
            negated: false,
        } if is_column(expr) => {
            let Bound::Literal(Value::Text(pattern)) = &**pattern else {
                return None;
            };
            let prefix = like_prefix(pattern);
            let (lower, upper) = prefix_keys(&prefix, limit);
            return (!prefix.is_empty()).then(|| range(lower, upper));
        }
        Bound::Compare(left, op, right) => match (&**left, &**right) {
            (left, Bound::Literal(v)) if is_column(left) => (*op, v),
            (Bound::Literal(v), right) if is_column(right) => (flip(*op), v),
            _ => return None,
        },
        _ => return None,
    };
    let key = column_key(value)?;
    match op {
        CompareOp::Eq => Some(range(key.clone(), key)),
        CompareOp::Lt | CompareOp::LtEq => Some(range(MIN_KEY.to_vec(), key)),
        CompareOp::Gt | CompareOp::GtEq => Some(range(key, MAX_KEY.to_vec())),
        CompareOp::NotEq => None,
    }
}

/// The index key for a value compared with a column of the given type, or
/// `None` if the index cannot help. The key may be the nearest one that the
/// column can hold (3 for `id > 2.5`), since conditions are checked again.
pub fn column_key(value: &Value, data_type: DataType, limit: usize) -> Option<Vec<u8>> {
    let from = value.data_type()?;
    let mut key = Vec::new();
    if from == data_type {
        put_index_key(&mut key, value, limit);
        return Some(key);
    }
    let near = matches!(
        (from, data_type),
        (DataType::Decimal, DataType::Int) | (DataType::Timestamp, DataType::Date)
    );
    if !near && !from.widens_to(data_type) {
        return None;
    }
    let value = value.clone().cast(data_type, None).ok()?;
    put_index_key(&mut key, &value, limit);
    Some(key)
}

/// `5 < a` means `a > 5`.
fn flip(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::Lt => CompareOp::Gt,
        CompareOp::LtEq => CompareOp::GtEq,
        CompareOp::Gt => CompareOp::Lt,
        CompareOp::GtEq => CompareOp::LtEq,
        CompareOp::Eq | CompareOp::NotEq => op,
    }
}
