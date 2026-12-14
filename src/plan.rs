//! Decides how to run a query: in which order to read the tables, where an
//! index helps, and how to find matching rows for a join.
//!
//! Costs are counted in "rows read during a full scan". They only need to be
//! good enough to tell a fast plan from a slow one.

use std::rc::Rc;

use crate::ast::CompareOp;
use crate::btree;
use crate::catalog::{Index, Table};
use crate::codec::{MAX_KEY, MIN_KEY, NULL_KEY, entry_value, index_key, prefix_keys};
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
    Table(Rc<Table>),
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
    pub fn table(&self) -> Option<&Rc<Table>> {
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

/// Index keys from `lower` to `upper`, both included.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyRange {
    pub lower: Vec<u8>,
    pub upper: Vec<u8>,
}

/// How to read one table. An index may return a few rows too many (`>` is
/// treated as `>=`, long text is cut), so conditions are always checked again.
#[derive(Clone)]
pub enum Access {
    Scan,
    /// Position of the index in the table's list, and the parts to read: in
    /// order, without overlap.
    Index(usize, Vec<KeyRange>),
    /// Rows whose numbers are known already.
    Rows(Vec<u64>),
}

pub enum Method {
    /// Read the table; only for the first one.
    Read(Access),
    /// For each row so far, look up `key` in an index of this table.
    Lookup { index: usize, key: Bound },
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

/// What the planner knows about one table.
struct Info {
    access: Access,
    access_cost: f64,
    /// All rows, and those that pass the conditions on this table alone.
    total: f64,
    rows: f64,
    /// For each index, how many rows share one value on average.
    rows_per_value: Vec<f64>,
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
) -> Result<Vec<Step>> {
    let mut infos = Vec::new();
    for (i, source) in sources.iter().enumerate() {
        // WHERE runs after the NULLs of a LEFT JOIN are added, so it must not
        // remove rows of that table before the join.
        let conditions = left_on[i].as_deref().unwrap_or(filter);
        let own = conditions.iter().filter(|c| c.tables == 1 << i);
        let own: Vec<Bound> = own.map(|c| c.bound.clone()).collect();
        infos.push(match &source.kind {
            SourceKind::Table(table) => {
                table_info(pager, table, source.offset, &own, sources.len() > 1)?
            }
            SourceKind::Query { query, .. } => {
                let total = query.estimate(pager)?;
                Info {
                    access: Access::Scan,
                    access_cost: total,
                    total,
                    rows: total * own.iter().map(guess).product::<f64>(),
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
    if left_on.iter().any(Option::is_some) {
        return Ok(planner.in_order());
    }
    // Otherwise try each table as the first one.
    let cost = |steps: &Vec<Step>| steps.iter().map(|s| s.cost + s.rows).sum::<f64>();
    let plans = (0..sources.len()).map(|first| planner.cheapest_from(first));
    Ok(plans
        .min_by(|a, b| cost(a).total_cmp(&cost(b)))
        .unwrap_or_default())
}

/// The best way to read a single table, for UPDATE and DELETE.
pub fn plan_access(pager: &mut Pager, table: &Table, filter: &[Bound]) -> Result<Access> {
    Ok(table_info(pager, table, 0, filter, false)?.access)
}

/// `offset` is where the table's columns start in the long row.
fn table_info(
    pager: &mut Pager,
    table: &Table,
    offset: usize,
    conditions: &[Bound],
    for_join: bool,
) -> Result<Info> {
    let total = btree::estimate_count(pager, table.root)?;
    let mut info = Info {
        access: Access::Scan,
        access_cost: total,
        total,
        rows: total,
        rows_per_value: Vec::new(),
    };
    let mut known_columns = Vec::new();
    for (i, index) in table.indexes.iter().enumerate() {
        if for_join {
            let average = rows_per_value(pager, index, total)?;
            info.rows_per_value.push(average);
        }
        let data_type = table.columns[index.column].data_type;
        let column = offset + index.column;
        if known_columns.contains(&column) {
            continue; // a second index on the same column
        }
        if let Some(ranges) = key_ranges(conditions, column, data_type) {
            known_columns.push(column);
            let mut found = 0.0;
            for range in &ranges {
                found += estimate_range(pager, index, range, total)?;
            }
            info.rows *= found / total.max(1.0);
            let cost = LOOKUP_COST * (ranges.len() as f64 + found);
            if cost < info.access_cost {
                info.access_cost = cost;
                info.access = Access::Index(i, ranges);
            }
        }
    }
    for condition in conditions {
        let known = known_columns.iter().any(|column| {
            let data_type = table.columns[column - offset].data_type;
            part_ranges(condition, *column, data_type).is_some()
        });
        if !known {
            info.rows *= guess(condition);
        }
    }
    Ok(info)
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
    let from = btree::estimate_position(pager, index.root, &range.lower)?;
    // Past every row number that can follow the last value.
    let end = [&range.upper[..], &[255; 9]].concat();
    let to = btree::estimate_position(pager, index.root, &end)?;
    Ok((to - from).max(0.0) * total)
}

/// Looks at a few values spread over the index.
fn rows_per_value(pager: &mut Pager, index: &Index, total: f64) -> Result<f64> {
    let (mut sum, mut samples) = (0.0, 0.0);
    for position in [0.1, 0.3, 0.5, 0.7, 0.9] {
        let Some(key) = btree::key_near(pager, index.root, position)? else {
            break;
        };
        let value = entry_value(&key);
        if value != NULL_KEY {
            let range = KeyRange {
                lower: value.to_vec(),
                upper: value.to_vec(),
            };
            sum += estimate_range(pager, index, &range, total)?;
            samples += 1.0;
        }
    }
    Ok(if samples > 0.0 { sum / samples } else { 0.0 })
}

impl Planner<'_> {
    fn in_order(&self) -> Vec<Step> {
        let mut steps = Vec::new();
        let (mut joined, mut rows) = (0, 1.0);
        for i in 0..self.sources.len() {
            let step = self.step(i, joined, rows);
            joined |= 1 << i;
            rows = step.rows;
            steps.push(step);
        }
        steps
    }

    /// Starts with table `first` and always adds the cheapest next one.
    fn cheapest_from(&self, first: usize) -> Vec<Step> {
        let mut steps = vec![self.step(first, 0, 1.0)];
        let mut joined: TableSet = 1 << first;
        while steps.len() < self.sources.len() {
            let rows = steps.last().map_or(1.0, |s| s.rows);
            let others = (0..self.sources.len()).filter(|i| joined & 1 << i == 0);
            let next = others
                .map(|i| self.step(i, joined, rows))
                .min_by(|a, b| (a.cost + a.rows).total_cmp(&(b.cost + b.rows)));
            let Some(next) = next else { break };
            joined |= 1 << next.source;
            steps.push(next);
        }
        steps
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
        let mut keys = Vec::new();
        let mut rows = outer * info.rows;
        for condition in &between {
            match self.equal_pair(condition, i) {
                Some((column, value)) => {
                    rows /= self.distinct_values(column, &value);
                    keys.push((column - source.offset, value));
                }
                None => rows *= guess(&condition.bound),
            }
        }
        if left {
            rows = rows.max(outer);
        }

        let tries = if keys.is_empty() { info.rows } else { 1.0 };
        let mut cost = info.access_cost + HASH_COST * info.rows + outer * tries;
        let mut lookup = None;
        for (index, per_value) in info.rows_per_value.iter().enumerate() {
            let column = source.indexes()[index].column;
            let expected = self.types[source.offset + column];
            let key = keys.iter().find(|(c, value)| {
                let actual = value.data_type(&self.types);
                *c == column && actual.is_some_and(|actual| actual.widens_to(expected))
            });
            let lookup_cost = outer * JOIN_LOOKUP_COST * (1.0 + per_value);
            if let Some((_, key)) = key
                && lookup_cost < cost
            {
                cost = lookup_cost;
                let key = key.clone();
                lookup = Some(Method::Lookup { index, key });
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
                for (index, per_value) in indexes {
                    if source.offset + index.column == column {
                        let distinct = info.total / per_value.max(1.0);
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
fn key_ranges(conditions: &[Bound], column: usize, data_type: DataType) -> Option<Vec<KeyRange>> {
    let parts = conditions.iter();
    parts
        .filter_map(|condition| part_ranges(condition, column, data_type))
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

fn part_ranges(part: &Bound, column: usize, data_type: DataType) -> Option<Vec<KeyRange>> {
    let is_column = |bound: &Bound| matches!(bound, Bound::Column(c) if *c == column);
    let (op, value) = match part {
        Bound::IsNull {
            expr,
            negated: false,
        } if is_column(expr) => return Some(range(NULL_KEY.to_vec(), NULL_KEY.to_vec())),
        Bound::In {
            expr,
            list,
            negated: false,
        } if is_column(expr) => {
            let mut keys = Vec::new();
            for item in list {
                match item {
                    Bound::Literal(Value::Null) => {} // equals nothing
                    Bound::Literal(value) => keys.push(column_key(value, data_type)?),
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
                    keys.push(column_key(&row[0], data_type)?);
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
                Bound::Literal(value) => column_key(value, data_type),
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
            let (lower, upper) = prefix_keys(&prefix);
            return (!prefix.is_empty()).then(|| range(lower, upper));
        }
        Bound::Compare(left, op, right) => match (&**left, &**right) {
            (left, Bound::Literal(v)) if is_column(left) => (*op, v),
            (Bound::Literal(v), right) if is_column(right) => (flip(*op), v),
            _ => return None,
        },
        _ => return None,
    };
    let key = column_key(value, data_type)?;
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
pub fn column_key(value: &Value, data_type: DataType) -> Option<Vec<u8>> {
    let from = value.data_type()?;
    if from == data_type {
        return Some(index_key(value));
    }
    let near = matches!(
        (from, data_type),
        (DataType::Decimal, DataType::Int) | (DataType::Timestamp, DataType::Date)
    );
    if !near && !from.widens_to(data_type) {
        return None;
    }
    let value = value.clone().cast(data_type, None).ok()?;
    Some(index_key(&value))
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
