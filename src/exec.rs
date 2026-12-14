//! Carries out a plan: reads tables and joins their rows one step at a time.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::rc::Rc;

use crate::btree::{self, Cursor};
use crate::catalog::{Index, Table};
use crate::codec::{decode_id, decode_row, decode_used, index_key, split_entry, text_limit};
use crate::error::{Error, Result};
use crate::expr::{Bound, NoQueries, Queries};
use crate::pager::{PageId, Pager};
use crate::plan::{Access, KeyRange, Method, Source, SourceKind, Step, column_key, plan_access};
use crate::query::{self, Found, Row};
use crate::value::Value;

type HashTable = HashMap<Vec<u8>, Vec<Row>>;
/// Receives each finished row; `Break` means that no more are needed.
type Emit<'a> = dyn FnMut(&mut Pager, &[Value]) -> Result<ControlFlow<()>> + 'a;

/// Finds all rows of the query. `used` tells which columns of the long row
/// anyone reads; the others may stay NULL.
pub fn run(
    pager: &mut Pager,
    sources: &[Source],
    steps: &[Step],
    used: &[bool],
    emit: &mut Emit,
) -> Result<()> {
    let width = sources.iter().map(Source::width).sum();
    let mut runner = Runner {
        sources,
        steps,
        used,
        hashes: vec![None; steps.len()],
    };
    let _ = runner.step(pager, 0, &mut vec![Value::Null; width], emit)?;
    Ok(())
}

/// The numbers of all rows that pass the filter. Only the numbers, so that
/// changing a huge table does not need it all in memory.
pub fn matching_ids(pager: &mut Pager, table: &Table, filter: &[Bound]) -> Result<Vec<u64>> {
    let access = plan_access(pager, table, filter)?;
    let mut rows = Rows::open(pager, table, &access)?;
    let mut ids = Vec::new();
    let mut used = vec![false; table.columns.len()];
    for condition in filter {
        condition.visit_columns(&mut |i| used[i] = true);
    }
    let mut row = vec![Value::Null; used.len()];
    while let Some(id) = rows.next(pager, table, &mut row, &used)? {
        if all_match(pager, filter, &row)? {
            ids.push(id);
        }
    }
    Ok(ids)
}

pub fn read_row(pager: &mut Pager, table: &Table, id: u64) -> Result<Row> {
    find_row(pager, table, id, |bytes| {
        decode_row(bytes, table.columns.len())
    })
}

fn find_row<T>(
    pager: &mut Pager,
    table: &Table,
    id: u64,
    read: impl FnOnce(&[u8]) -> Result<T>,
) -> Result<T> {
    btree::get_with(pager, table.root, &id.to_be_bytes(), read)?
        .ok_or_else(|| Error::Corrupt(format!("row {id} is missing")))
}

/// For each value of a column, by its hash key, the numbers of its rows.
pub type ValueRows = HashMap<Vec<u8>, Vec<u64>>;

pub fn rows_by_value(pager: &mut Pager, table: &Table, column: usize) -> Result<ValueRows> {
    let mut found = ValueRows::new();
    let mut rows = Rows::open(pager, table, &Access::Scan)?;
    let used: Vec<bool> = (0..table.columns.len()).map(|i| i == column).collect();
    let mut row = vec![Value::Null; used.len()];
    while let Some(id) = rows.next(pager, table, &mut row, &used)? {
        if let Some(key) = hash_key(&row[column]) {
            found.entry(key).or_default().push(id);
        }
    }
    Ok(found)
}

fn all_match(pager: &mut Pager, conditions: &[Bound], row: &[Value]) -> Result<bool> {
    for condition in conditions {
        if !condition.matches(row, pager)? {
            return Ok(false);
        }
    }
    Ok(true)
}

// ---- reading one table ----

enum Rows {
    Scan(Cursor),
    /// Row numbers found in an index.
    Ids(std::vec::IntoIter<u64>),
    /// Reads an index step by step.
    Ordered {
        root: PageId,
        /// What is still to be read, the next one last.
        ranges: Vec<KeyRange>,
        backward: bool,
        current: Option<(Cursor, KeyRange)>,
    },
}

impl Rows {
    fn open(pager: &mut Pager, table: &Table, access: &Access) -> Result<Rows> {
        match access {
            Access::Scan => Ok(Rows::Scan(Cursor::seek(pager, table.root, &[])?)),
            Access::Index(i, ranges) => Rows::in_ranges(pager, &table.indexes[*i], ranges),
            Access::Ordered {
                index,
                ranges,
                backward,
            } => {
                let mut ranges = ranges.clone();
                if !backward {
                    ranges.reverse();
                }
                Ok(Rows::Ordered {
                    root: table.indexes[*index].root,
                    ranges,
                    backward: *backward,
                    current: None,
                })
            }
            Access::Rows(ids) => Ok(Rows::Ids(ids.clone().into_iter())),
        }
    }

    fn in_ranges(pager: &mut Pager, index: &Index, ranges: &[KeyRange]) -> Result<Rows> {
        let mut ids = Vec::new();
        for range in ranges {
            let mut cursor = Cursor::seek(pager, index.root, &range.lower)?;
            let entry = |key: &[u8], _: &[u8]| {
                let (values, id) = split_entry(key)?;
                Ok((!range.ends_before(values)).then_some(id))
            };
            while let Some(Some(id)) = cursor.next_with(pager, entry)? {
                ids.push(id);
            }
        }
        // Same order as a full scan, and neighbours share a page.
        ids.sort_unstable();
        Ok(Rows::Ids(ids.into_iter()))
    }

    /// Puts the used columns of the next row into `slot` and returns its number.
    fn next(
        &mut self,
        pager: &mut Pager,
        table: &Table,
        slot: &mut [Value],
        used: &[bool],
    ) -> Result<Option<u64>> {
        let id = match self {
            Rows::Scan(cursor) => {
                return cursor.next_with(pager, |id, row| {
                    decode_used(row, slot, used)?;
                    decode_id(id)
                });
            }
            Rows::Ids(ids) => ids.next(),
            Rows::Ordered {
                root,
                ranges,
                backward,
                current,
            } => loop {
                let Some((cursor, range)) = current else {
                    let Some(range) = ranges.pop() else {
                        break None;
                    };
                    let start = if *backward {
                        range.end()
                    } else {
                        range.lower.clone()
                    };
                    let cursor = Cursor::seek(pager, *root, &start)?;
                    *current = Some((cursor, range));
                    continue;
                };
                let entry = if *backward {
                    cursor.previous(pager)?
                } else {
                    cursor.next(pager)?.map(|(key, _)| key)
                };
                if let Some(key) = entry {
                    let (values, id) = split_entry(&key)?;
                    let is_inside = if *backward {
                        values >= &range.lower[..]
                    } else {
                        !range.ends_before(values)
                    };
                    if is_inside {
                        break Some(id);
                    }
                }
                *current = None;
            },
        };
        if let Some(id) = id {
            find_row(pager, table, id, |row| decode_used(row, slot, used))?;
        }
        Ok(id)
    }
}

// ---- joining ----

struct Runner<'a> {
    sources: &'a [Source],
    steps: &'a [Step],
    used: &'a [bool],
    /// For each step that uses one, the hash table once it is built.
    hashes: Vec<Option<Rc<HashTable>>>,
}

/// Rows of a table that may belong to the row so far.
enum Candidates<'a> {
    Read(Rows, &'a Table),
    /// The kept rows of a query.
    Kept(Rc<Found>, usize),
    Hashed {
        table: Rc<HashTable>,
        key: Vec<u8>,
        next: usize,
    },
    None,
}

impl Candidates<'_> {
    /// Puts the next candidate into `slot`. Returns false at the end.
    fn load_next(&mut self, pager: &mut Pager, slot: &mut [Value], used: &[bool]) -> Result<bool> {
        let (rows, next) = match self {
            Candidates::None => return Ok(false),
            Candidates::Read(rows, table) => {
                return Ok(rows.next(pager, table, slot, used)?.is_some());
            }
            Candidates::Kept(found, next) => (Some(&found.rows), next),
            Candidates::Hashed { table, key, next } => (table.get(key), next),
        };
        let Some(row) = rows.and_then(|rows| rows.get(*next)) else {
            return Ok(false);
        };
        slot.clone_from_slice(row);
        *next += 1;
        Ok(true)
    }
}

fn put_row(slot: &mut [Value], row: Row) {
    for (slot, value) in slot.iter_mut().zip(row) {
        *slot = value;
    }
}

impl<'a> Runner<'a> {
    /// `row` holds the tables of all earlier steps. Adds this step's table in
    /// every possible way, and runs the remaining steps for each.
    fn step(
        &mut self,
        pager: &mut Pager,
        depth: usize,
        row: &mut Row,
        emit: &mut Emit,
    ) -> Result<ControlFlow<()>> {
        let Some(step) = self.steps.get(depth) else {
            return emit(pager, row);
        };
        let source = &self.sources[step.source];
        if let (Method::Read(_), SourceKind::Query { query, keep, .. }) =
            (&step.method, &source.kind)
            && !keep
        {
            // Its rows can be used one by one, as they are found.
            let mut flow = ControlFlow::Continue(());
            let outer = query.outer_values(&[], &mut NoQueries)?;
            query::run(
                pager,
                &query.query,
                &outer,
                usize::MAX,
                &mut |pager, values| {
                    put_row(&mut row[source.range()], values);
                    flow = self.try_row(pager, depth, row, emit)?.1;
                    Ok(flow)
                },
            )?;
            return Ok(flow);
        }
        let mut candidates = self.candidates(pager, depth, row)?;
        let mut found = false;
        let used = &self.used[source.range()];
        while candidates.load_next(pager, &mut row[source.range()], used)? {
            let (is_partner, flow) = self.try_row(pager, depth, row, emit)?;
            found |= is_partner;
            if flow.is_break() {
                return Ok(flow);
            }
        }
        if step.left && !found {
            row[source.range()].fill(Value::Null);
            if all_match(pager, &step.after, row)? {
                return self.step(pager, depth + 1, row, emit);
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Goes on with a candidate if it fits. Also tells if it was a partner.
    fn try_row(
        &mut self,
        pager: &mut Pager,
        depth: usize,
        row: &mut Row,
        emit: &mut Emit,
    ) -> Result<(bool, ControlFlow<()>)> {
        pager.check_cancelled()?;
        let step = &self.steps[depth];
        if !all_match(pager, &step.on, row)? {
            return Ok((false, ControlFlow::Continue(())));
        }
        if !all_match(pager, &step.after, row)? {
            return Ok((true, ControlFlow::Continue(())));
        }
        Ok((true, self.step(pager, depth + 1, row, emit)?))
    }

    fn candidates(&mut self, pager: &mut Pager, depth: usize, row: &Row) -> Result<Candidates<'a>> {
        let step = &self.steps[depth];
        let source = &self.sources[step.source];
        match &step.method {
            Method::Read(access) => match &source.kind {
                SourceKind::Table(table) => {
                    let rows = Rows::open(pager, table, access)?;
                    Ok(Candidates::Read(rows, table))
                }
                SourceKind::Query { query, .. } => {
                    let outer = query.outer_values(&[], &mut NoQueries)?;
                    let found = pager.rows(&query.query, &outer, usize::MAX)?;
                    Ok(Candidates::Kept(found, 0))
                }
            },
            Method::Lookup { index, keys } => {
                let Some(table) = source.table() else {
                    return Ok(Candidates::None); // a query has no indexes
                };
                let index = &table.indexes[*index];
                let mut wanted = Vec::new();
                for (value, column) in keys.iter().zip(&index.columns) {
                    let value = value.eval(row, pager)?;
                    let data_type = table.columns[*column].data_type;
                    let limit = text_limit(index.columns.len());
                    match column_key(&value, data_type, limit) {
                        Some(key) => wanted.extend(key),
                        None => return Ok(Candidates::None),
                    }
                }
                let rows = Rows::in_ranges(pager, index, &[KeyRange::only(wanted)])?;
                Ok(Candidates::Read(rows, table))
            }
            Method::Hash { keys, .. } => {
                let mut key = Some(Vec::new());
                for (_, value) in keys {
                    add_to_hash_key(&mut key, &value.eval(row, pager)?);
                }
                let Some(key) = key else {
                    return Ok(Candidates::None);
                };
                let table = match &self.hashes[depth] {
                    Some(table) => table.clone(),
                    None => {
                        let table = Rc::new(build_hash(pager, step, source, self.used)?);
                        self.hashes[depth] = Some(table.clone());
                        table
                    }
                };
                let next = 0;
                Ok(Candidates::Hashed { table, key, next })
            }
        }
    }
}

fn build_hash(pager: &mut Pager, step: &Step, source: &Source, used: &[bool]) -> Result<HashTable> {
    let mut hash = HashTable::new();
    let Method::Hash {
        access,
        filter,
        keys,
    } = &step.method
    else {
        return Ok(hash);
    };
    // Conditions expect the long row; only this table's part is filled in.
    let mut long_row = vec![Value::Null; used.len()];
    let mut add = |pager: &mut Pager, long_row: &mut Row| -> Result<()> {
        let mut key = Some(Vec::new());
        for (column, _) in keys {
            add_to_hash_key(&mut key, &long_row[source.offset + column]);
        }
        if let Some(key) = key
            && all_match(pager, filter, long_row)?
        {
            let row = long_row[source.range()].iter_mut();
            let row = row.map(|value| std::mem::replace(value, Value::Null));
            hash.entry(key).or_default().push(row.collect());
        }
        Ok(())
    };
    match &source.kind {
        SourceKind::Table(table) => {
            let mut rows = Rows::open(pager, table, access)?;
            let (range, used) = (source.range(), &used[source.range()]);
            while rows
                .next(pager, table, &mut long_row[range.clone()], used)?
                .is_some()
            {
                add(pager, &mut long_row)?;
            }
        }
        SourceKind::Query { query, keep, .. } => {
            let outer = query.outer_values(&[], &mut NoQueries)?;
            if *keep {
                for row in &pager.rows(&query.query, &outer, usize::MAX)?.rows {
                    long_row[source.range()].clone_from_slice(row);
                    add(pager, &mut long_row)?;
                }
            } else {
                let mut emit = |pager: &mut Pager, row: Row| {
                    put_row(&mut long_row[source.range()], row);
                    add(pager, &mut long_row)?;
                    Ok(ControlFlow::Continue(()))
                };
                query::run(pager, &query.query, &outer, usize::MAX, &mut emit)?;
            }
        }
    }
    Ok(hash)
}

/// Equal values get equal keys. Different ones may too (long text is cut, large
/// INTs lose digits), so they are always compared again. NULL equals nothing
/// and has no key.
pub fn hash_key(value: &Value) -> Option<Vec<u8>> {
    match value {
        Value::Null => None,
        Value::Int(_) | Value::Decimal(_) => value.as_float().map(|n| index_key(&Value::Float(n))),
        Value::Date(_) => value
            .as_timestamp()
            .map(|t| index_key(&Value::Timestamp(t))),
        other => Some(index_key(other)),
    }
}

/// For a join on several values. One without a key makes the whole key `None`.
fn add_to_hash_key(key: &mut Option<Vec<u8>>, value: &Value) {
    match (key.as_mut(), hash_key(value)) {
        (Some(key), Some(part)) => key.extend(part),
        _ => *key = None,
    }
}
