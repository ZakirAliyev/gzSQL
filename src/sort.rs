//! Sorts rows, also more than fit in memory. When there are too many, they are
//! sorted in parts, each part is written to a temporary file, and in the end all
//! parts are read side by side.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::rc::Rc;
use std::sync::atomic::{self, AtomicU64};

use crate::codec::{decode_row, encode_row};
use crate::disk::check_has_files;
use crate::error::{Error, Result};
use crate::pager::Pager;
use crate::value::Value;

type Row = Vec<Value>;

/// How many files are read side by side. Each takes a file handle, of which a
/// program has only a few hundred.
const MAX_FILES: usize = 16;
const BUFFER: usize = 1 << 16;

/// Compares the values that two rows are sorted by. `descending` tells the
/// direction of each.
pub fn compare_keys(a: &[Value], b: &[Value], descending: &[bool]) -> Ordering {
    for ((a, b), descending) in a.iter().zip(b).zip(descending) {
        let ordering = sort_order(a, b);
        if ordering.is_ne() {
            return if *descending {
                ordering.reverse()
            } else {
                ordering
            };
        }
    }
    Ordering::Equal
}

/// NULL sorts as the smallest value.
fn sort_order(a: &Value, b: &Value) -> Ordering {
    let is_value = |v: &Value| *v != Value::Null;
    a.compare(b)
        .unwrap_or_else(|| is_value(a).cmp(&is_value(b)))
}

/// Collects rows with the values to sort them by.
pub struct Sorter {
    descending: Rc<[bool]>,
    /// How many of the first rows are wanted.
    wanted: usize,
    max_memory: usize,
    /// About how many bytes `rows` take.
    memory: usize,
    rows: Vec<(Row, Row)>,
    /// Sorted parts in files. Those in `files[i + 1]` are made of `MAX_FILES`
    /// parts from `files[i]` each, and their rows came earlier.
    files: Vec<Vec<File>>,
    /// How many values each row has, with those to sort by.
    width: usize,
}

impl Sorter {
    pub fn new(descending: &[bool], wanted: usize, max_memory: usize) -> Sorter {
        Sorter {
            descending: descending.into(),
            wanted,
            max_memory,
            memory: 0,
            rows: Vec::new(),
            files: Vec::new(),
            width: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.files.is_empty()
    }

    pub fn add(&mut self, pager: &Pager, keys: Row, row: Row) -> Result<()> {
        self.memory += size(&keys) + size(&row);
        self.rows.push((keys, row));
        if self.rows.len() >= self.wanted.saturating_mul(2).saturating_add(1000) {
            // Drop what cannot win any more, so LIMIT 10 never holds a whole table.
            self.sort_rows();
            self.rows.truncate(self.wanted);
            self.memory = self.rows.iter().map(|(a, b)| size(a) + size(b)).sum();
        }
        if self.memory > self.max_memory {
            self.write_rows(pager)?;
        }
        Ok(())
    }

    /// Rows that are equal stay in the order they came.
    fn sort_rows(&mut self) {
        let descending = &self.descending;
        self.rows
            .sort_by(|(a, _), (b, _)| compare_keys(a, b, descending));
    }

    fn write_rows(&mut self, pager: &Pager) -> Result<()> {
        self.sort_rows();
        self.rows.truncate(self.wanted);
        self.memory = 0;
        let rows = std::mem::take(&mut self.rows);
        self.width = rows.first().map_or(0, |(a, b)| a.len() + b.len());
        let mut file = PartWriter::new()?;
        for (mut keys, row) in rows {
            pager.check_cancelled()?;
            keys.extend(row);
            file.add(&keys)?;
        }
        let mut file = file.finish()?;
        for level in 0.. {
            if level == self.files.len() {
                self.files.push(Vec::new());
            }
            self.files[level].push(file);
            if self.files[level].len() < MAX_FILES {
                break;
            }
            let parts = std::mem::take(&mut self.files[level]);
            let mut merged = PartWriter::new()?;
            let mut rows = Merged::new(parts, self.width, &self.descending)?;
            for _ in 0..self.wanted {
                pager.check_cancelled()?;
                let Some(row) = rows.next()? else { break };
                merged.add(&row)?;
            }
            file = merged.finish()?;
        }
        Ok(())
    }

    /// Gives the wanted rows in order.
    pub fn finish(mut self, pager: &Pager) -> Result<Sorted> {
        if self.files.is_empty() {
            self.sort_rows();
            self.rows.truncate(self.wanted);
            return Ok(Sorted::Memory(self.rows.into_iter()));
        }
        if !self.rows.is_empty() {
            self.write_rows(pager)?;
        }
        // The oldest first, because that decides between equal rows.
        let files = self.files.into_iter().rev().flatten().collect();
        Ok(Sorted::Files {
            rows: Merged::new(files, self.width, &self.descending)?,
            keys: self.descending.len(),
            left: self.wanted,
        })
    }
}

pub enum Sorted {
    Memory(std::vec::IntoIter<(Row, Row)>),
    Files {
        rows: Merged,
        keys: usize,
        left: usize,
    },
}

impl Sorted {
    /// The next row, behind the values it was sorted by.
    pub fn next(&mut self, pager: &Pager) -> Result<Option<(Row, Row)>> {
        match self {
            Sorted::Memory(rows) => Ok(rows.next()),
            Sorted::Files { left: 0, .. } => Ok(None),
            Sorted::Files { rows, keys, left } => {
                pager.check_cancelled()?;
                *left -= 1;
                Ok(rows.next()?.map(|mut keys_and_row| {
                    let row = keys_and_row.split_off(*keys);
                    (keys_and_row, row)
                }))
            }
        }
    }
}

/// About how many bytes a row takes in memory.
fn size(row: &[Value]) -> usize {
    let inside = row.iter().map(|value| match value {
        Value::Text(s) | Value::Json(s) => s.len(),
        Value::Blob(bytes) => bytes.len(),
        _ => 0,
    });
    size_of::<Row>() + size_of_val(row) + inside.sum::<usize>()
}

// ---- files ----
//
// A part is a list of: length (u32) | row

struct PartWriter(BufWriter<File>);

impl PartWriter {
    fn new() -> Result<PartWriter> {
        Ok(PartWriter(BufWriter::with_capacity(
            BUFFER,
            temporary_file()?,
        )))
    }

    fn add(&mut self, row: &[Value]) -> Result<()> {
        let bytes = encode_row(row);
        let len = u32::try_from(bytes.len())
            .map_err(|_| Error::Query("one row cannot be over 4 GB".into()))?;
        self.0.write_all(&len.to_le_bytes())?;
        self.0.write_all(&bytes)?;
        Ok(())
    }

    fn finish(self) -> Result<File> {
        let mut file = self.0.into_inner().map_err(|e| e.into_error())?;
        file.rewind()?;
        Ok(file)
    }
}

/// A file that only this program can open and that is gone when it is closed,
/// also if the program is killed.
fn temporary_file() -> io::Result<File> {
    check_has_files()?;
    static COUNT: AtomicU64 = AtomicU64::new(0);
    loop {
        let n = COUNT.fetch_add(1, atomic::Ordering::Relaxed);
        let name = format!("gzsql-{}-{n}.tmp", std::process::id());
        let path = std::env::temp_dir().join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        #[cfg(windows)]
        {
            const DELETE_ON_CLOSE: u32 = 0x0400_0000;
            std::os::windows::fs::OpenOptionsExt::custom_flags(&mut options, DELETE_ON_CLOSE);
        }
        match options.open(&path) {
            Ok(file) => {
                // The content stays until the file is closed.
                #[cfg(unix)]
                std::fs::remove_file(&path)?;
                return Ok(file);
            }
            // Left over from a program with the same number.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Reads sorted parts side by side.
pub struct Merged {
    parts: Vec<BufReader<File>>,
    width: usize,
    /// The next row of each part that has one.
    heads: BinaryHeap<Head>,
}

impl Merged {
    fn new(files: Vec<File>, width: usize, descending: &Rc<[bool]>) -> Result<Merged> {
        let parts = files.into_iter();
        let mut merged = Merged {
            parts: parts
                .map(|file| BufReader::with_capacity(BUFFER, file))
                .collect(),
            width,
            heads: BinaryHeap::new(),
        };
        for part in 0..merged.parts.len() {
            if let Some(row) = merged.read(part)? {
                let descending = descending.clone();
                merged.heads.push(Head {
                    row,
                    part,
                    descending,
                });
            }
        }
        Ok(merged)
    }

    fn next(&mut self) -> Result<Option<Row>> {
        let Some(first) = self.heads.pop() else {
            return Ok(None);
        };
        if let Some(row) = self.read(first.part)? {
            let Head {
                part, descending, ..
            } = first;
            self.heads.push(Head {
                row,
                part,
                descending,
            });
        }
        Ok(Some(first.row))
    }

    fn read(&mut self, part: usize) -> Result<Option<Row>> {
        let file = &mut self.parts[part];
        if io::BufRead::fill_buf(file)?.is_empty() {
            return Ok(None);
        }
        let mut len = [0; 4];
        file.read_exact(&mut len)?;
        let mut bytes = vec![0; u32::from_le_bytes(len) as usize];
        file.read_exact(&mut bytes)?;
        decode_row(&bytes, self.width).map(Some)
    }
}

/// The heap gives the largest one first, so the row that comes first in the
/// result counts as the largest.
struct Head {
    row: Row,
    part: usize,
    descending: Rc<[bool]>,
}

impl Ord for Head {
    fn cmp(&self, other: &Head) -> Ordering {
        let order = compare_keys(&self.row, &other.row, &self.descending);
        order.then(self.part.cmp(&other.part)).reverse()
    }
}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Head) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head {
    fn eq(&self, other: &Head) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Head {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::Disk;

    struct NoDisk;

    impl Disk for NoDisk {
        fn len(&self) -> io::Result<u64> {
            Ok(0)
        }
        fn read_at(&self, _: u64, _: &mut [u8]) -> io::Result<()> {
            Ok(())
        }
        fn write_at(&self, _: u64, _: &[u8]) -> io::Result<()> {
            Ok(())
        }
        fn sync(&self) -> io::Result<()> {
            Ok(())
        }
        fn set_len(&self, _: u64) -> io::Result<()> {
            Ok(())
        }
    }

    /// With little memory there are files, files made of files, and so on, but
    /// the result must be the same as with much.
    #[test]
    fn memory_does_not_change_the_result() {
        let pager = Pager::open(Box::new(NoDisk), 1).unwrap();
        let mut seed = 3_u64;
        let mut random = move |limit: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % limit
        };
        let rows: Vec<(Row, Row)> = (0..20_000)
            .map(|i| {
                let a = match random(50) {
                    0 => Value::Null,
                    n => Value::Int(n as i64),
                };
                let b = Value::Text("x".repeat(random(5) as usize));
                (vec![a, b], vec![Value::Int(i)])
            })
            .collect();
        let descending = [true, false];
        let mut wanted = rows.clone();
        wanted.sort_by(|(a, _), (b, _)| compare_keys(a, b, &descending));
        for (count, max_memory) in [
            (usize::MAX, usize::MAX),
            (usize::MAX, 10_000),
            (usize::MAX, 400_000),
            (5000, 20_000),
            (10, 20_000),
        ] {
            let mut sorter = Sorter::new(&descending, count, max_memory);
            for (keys, row) in rows.clone() {
                sorter.add(&pager, keys, row).unwrap();
            }
            assert!(count == 10 || sorter.files.is_empty() == (max_memory == usize::MAX));
            let mut sorted = sorter.finish(&pager).unwrap();
            for row in wanted.iter().take(count) {
                assert_eq!(sorted.next(&pager).unwrap().as_ref(), Some(row));
            }
            assert_eq!(sorted.next(&pager).unwrap(), None);
        }
        let nothing = Sorter::new(&descending, 5, 5).finish(&pager).unwrap();
        assert!(matches!(nothing, Sorted::Memory(rows) if rows.len() == 0));
    }
}
