//! Carries out a plan: reads tables and joins their rows one step at a time.

use std::collections::HashMap;
use std::ops::ControlFlow;
use std::rc::Rc;

use crate::btree::{self, Cursor};
use crate::codec::{decode_id, decode_row, entry_value, index_key};
use crate::engine::{Index, Table};
use crate::error::{Error, Result};
use crate::expr::Bound;
use crate::pager::Pager;
use crate::plan::{Access, KeyRange, Method, Source, Step, column_key, plan_access};
use crate::value::Value;

type Row = Vec<Value>;
type HashTable = HashMap<Vec<u8>, Vec<Row>>;
/// Receives each finished row; `Break` means that no more are needed.
type Emit<'a> = dyn FnMut(&[Value]) -> Result<ControlFlow<()>> + 'a;

/// Finds all rows of the query. Rows of the first table come oldest first.
pub fn run(pager: &mut Pager, sources: &[Source], steps: &[Step], emit: &mut Emit) -> Result<()> {
    let width = sources.iter().map(|s| s.table.columns.len()).sum();
    let mut runner = Runner {
        pager,
        sources,
        steps,
        hashes: vec![None; steps.len()],
    };
    let _ = runner.step(0, &mut vec![Value::Null; width], emit)?;
    Ok(())
}

/// The numbers of all rows that pass the filter. Only the numbers, so that
/// changing a huge table does not need it all in memory.
pub fn matching_ids(pager: &mut Pager, table: &Table, filter: &[Bound]) -> Result<Vec<u64>> {
    let source = Source {
        name: "",
        table,
        offset: 0,
    };
    let access = plan_access(pager, &source, filter)?;
    let mut rows = Rows::open(pager, table, &access)?;
    let mut ids = Vec::new();
    while let Some((id, row)) = rows.next(pager, table)? {
        if all_match(filter, &row)? {
            ids.push(id);
        }
    }
    Ok(ids)
}

pub fn read_row(pager: &mut Pager, table: &Table, id: u64) -> Result<Row> {
    let bytes = btree::get(pager, table.root, &id.to_be_bytes())?
        .ok_or_else(|| Error::Corrupt(format!("row {id} is missing")))?;
    decode_row(&bytes, table.columns.len())
}

fn all_match(conditions: &[Bound], row: &[Value]) -> Result<bool> {
    for condition in conditions {
        if !condition.matches(row)? {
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
}

impl Rows {
    fn open(pager: &mut Pager, table: &Table, access: &Access) -> Result<Rows> {
        match access {
            Access::Scan => Ok(Rows::Scan(Cursor::seek(pager, table.root, &[])?)),
            Access::Index(i, ranges) => Rows::in_ranges(pager, &table.indexes[*i], ranges),
        }
    }

    fn in_ranges(pager: &mut Pager, index: &Index, ranges: &[KeyRange]) -> Result<Rows> {
        let mut ids = Vec::new();
        for range in ranges {
            let mut cursor = Cursor::seek(pager, index.root, &range.lower)?;
            while let Some((key, _)) = cursor.next(pager)? {
                let value = entry_value(&key);
                if value > &range.upper[..] {
                    break;
                }
                ids.push(decode_id(&key[value.len()..])?);
            }
        }
        // Same order as a full scan, and neighbours share a page.
        ids.sort_unstable();
        Ok(Rows::Ids(ids.into_iter()))
    }

    fn next(&mut self, pager: &mut Pager, table: &Table) -> Result<Option<(u64, Row)>> {
        match self {
            Rows::Scan(cursor) => match cursor.next(pager)? {
                None => Ok(None),
                Some((id, row)) => {
                    let row = decode_row(&row, table.columns.len())?;
                    Ok(Some((decode_id(&id)?, row)))
                }
            },
            Rows::Ids(ids) => match ids.next() {
                None => Ok(None),
                Some(id) => Ok(Some((id, read_row(pager, table, id)?))),
            },
        }
    }
}

// ---- joining ----

struct Runner<'a> {
    pager: &'a mut Pager,
    sources: &'a [Source<'a>],
    steps: &'a [Step],
    /// For each step that uses one, the hash table once it is built.
    hashes: Vec<Option<Rc<HashTable>>>,
}

/// Rows of a table that may belong to the row so far.
enum Candidates {
    Read(Rows),
    Hashed {
        table: Rc<HashTable>,
        key: Vec<u8>,
        next: usize,
    },
    None,
}

impl Candidates {
    /// Puts the next candidate into `slot`. Returns false at the end.
    fn load_next(&mut self, pager: &mut Pager, table: &Table, slot: &mut [Value]) -> Result<bool> {
        match self {
            Candidates::None => Ok(false),
            Candidates::Read(rows) => {
                let Some((_, row)) = rows.next(pager, table)? else {
                    return Ok(false);
                };
                for (slot, value) in slot.iter_mut().zip(row) {
                    *slot = value;
                }
                Ok(true)
            }
            Candidates::Hashed { table, key, next } => {
                let Some(row) = table.get(key).and_then(|rows| rows.get(*next)) else {
                    return Ok(false);
                };
                slot.clone_from_slice(row);
                *next += 1;
                Ok(true)
            }
        }
    }
}

impl Runner<'_> {
    /// `row` holds the tables of all earlier steps. Adds this step's table in
    /// every possible way, and runs the remaining steps for each.
    fn step(&mut self, depth: usize, row: &mut Row, emit: &mut Emit) -> Result<ControlFlow<()>> {
        let Some(step) = self.steps.get(depth) else {
            return emit(row);
        };
        let source = &self.sources[step.source];
        let mut candidates = self.candidates(depth, row)?;
        let mut found = false;
        while candidates.load_next(self.pager, source.table, &mut row[source.range()])? {
            self.pager.check_cancelled()?;
            if !all_match(&step.on, row)? {
                continue;
            }
            found = true;
            if all_match(&step.after, row)? && self.step(depth + 1, row, emit)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        if step.left && !found {
            row[source.range()].fill(Value::Null);
            if all_match(&step.after, row)? {
                return self.step(depth + 1, row, emit);
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn candidates(&mut self, depth: usize, row: &Row) -> Result<Candidates> {
        let step = &self.steps[depth];
        let table = self.sources[step.source].table;
        match &step.method {
            Method::Read(access) => Rows::open(self.pager, table, access).map(Candidates::Read),
            Method::Lookup { index, key } => {
                let index = &table.indexes[*index];
                let data_type = table.columns[index.column].data_type;
                let Some(key) = column_key(&key.eval(row)?, data_type) else {
                    return Ok(Candidates::None);
                };
                let range = KeyRange {
                    lower: key.clone(),
                    upper: key,
                };
                Rows::in_ranges(self.pager, index, &[range]).map(Candidates::Read)
            }
            Method::Hash { keys, .. } => {
                let mut key = Some(Vec::new());
                for (_, value) in keys {
                    add_to_hash_key(&mut key, &value.eval(row)?);
                }
                let Some(key) = key else {
                    return Ok(Candidates::None);
                };
                let table = match &self.hashes[depth] {
                    Some(table) => table.clone(),
                    None => {
                        let table = Rc::new(self.build_hash(step, row.len())?);
                        self.hashes[depth] = Some(table.clone());
                        table
                    }
                };
                let next = 0;
                Ok(Candidates::Hashed { table, key, next })
            }
        }
    }

    fn build_hash(&mut self, step: &Step, width: usize) -> Result<HashTable> {
        let mut hash = HashTable::new();
        let Method::Hash {
            access,
            filter,
            keys,
        } = &step.method
        else {
            return Ok(hash);
        };
        let source = &self.sources[step.source];
        // Conditions expect the long row; only this table's part is filled in.
        let mut long_row = vec![Value::Null; width];
        let mut rows = Rows::open(self.pager, source.table, access)?;
        while let Some((_, row)) = rows.next(self.pager, source.table)? {
            let mut key = Some(Vec::new());
            for (column, _) in keys {
                add_to_hash_key(&mut key, &row[*column]);
            }
            let Some(key) = key else { continue };
            long_row[source.range()].clone_from_slice(&row);
            if all_match(filter, &long_row)? {
                hash.entry(key).or_default().push(row);
            }
        }
        Ok(hash)
    }
}

/// Equal values get equal keys. Different ones may too (long text is cut, large
/// INTs lose digits), so partners are always compared again. NULL equals
/// nothing, which makes the whole key `None`.
fn add_to_hash_key(key: &mut Option<Vec<u8>>, value: &Value) {
    let part = match value {
        Value::Null => None,
        Value::Int(_) | Value::Decimal(_) => value.as_float().map(|n| index_key(&Value::Float(n))),
        Value::Date(_) => value
            .as_timestamp()
            .map(|t| index_key(&Value::Timestamp(t))),
        other => Some(index_key(other)),
    };
    match (key.as_mut(), part) {
        (Some(key), Some(part)) => key.extend(part),
        _ => *key = None,
    }
}
