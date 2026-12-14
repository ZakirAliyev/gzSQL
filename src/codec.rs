//! Turns rows, index keys and table descriptions into bytes and back.

use crate::ast::{Column, IndexKind};
use crate::engine::{Index, Table};
use crate::error::{Error, Result};
use crate::value::{DataType, Value};

/// Longer text is cut in index keys; the query re-checks the full row anyway.
const INDEXED_TEXT: usize = 256;

// ---- index keys ----

/// What every NULL becomes in an index.
pub const NULL_KEY: &[u8] = &[0];
/// Sorts after NULL_KEY and before every other value.
pub const MIN_KEY: &[u8] = &[1];
/// Sorts after every value.
pub const MAX_KEY: &[u8] = &[2];

/// Encodes a value so that comparing the bytes gives the same order as
/// comparing the values. Both values must have the same type.
pub fn index_key(value: &Value) -> Vec<u8> {
    let mut key = MIN_KEY.to_vec();
    match value {
        Value::Null => return NULL_KEY.to_vec(),
        // Flipping the sign bit puts negative numbers before positive ones.
        Value::Int(n) => key.extend((n ^ i64::MIN).to_be_bytes()),
        Value::Float(n) => {
            // `+ 0.0` turns -0.0 into 0.0, because the two are equal in SQL.
            let bits = (n + 0.0).to_bits();
            // Larger negative floats have larger bits, so flip all of them.
            let negative = bits >> 63 == 1;
            let ordered = if negative { !bits } else { bits ^ 1 << 63 };
            key.extend(ordered.to_be_bytes());
        }
        Value::Text(s) => {
            // Ends with 0 0, and a real 0 becomes 0 255, so a text always sorts
            // before a longer text that begins with it.
            put_key_text(&mut key, s);
            key.extend([0, 0]);
        }
        Value::Bool(b) => key.push(u8::from(*b)),
    }
    key
}

fn put_key_text(key: &mut Vec<u8>, s: &str) {
    for byte in s.bytes().take(INDEXED_TEXT) {
        key.push(byte);
        if byte == 0 {
            key.push(255);
        }
    }
}

/// The keys of all texts that begin with `prefix` lie between these two.
pub fn prefix_keys(prefix: &str) -> (Vec<u8>, Vec<u8>) {
    let mut lower = MIN_KEY.to_vec();
    put_key_text(&mut lower, prefix);
    let mut upper = lower.clone();
    upper.push(255); // no text contains this byte
    (lower, upper)
}

/// Whether equal keys mean equal values; not so if a long text was cut.
pub fn is_exact(key: &[u8]) -> bool {
    key.len() < INDEXED_TEXT
}

/// An index entry: the value, then the row number to tell equal values apart.
pub fn entry_key(value: &Value, row_id: u64) -> Vec<u8> {
    let mut key = index_key(value);
    key.extend(row_id.to_be_bytes());
    key
}

/// The value part of an index entry.
pub fn entry_value(key: &[u8]) -> &[u8] {
    &key[..key.len().saturating_sub(8)]
}

pub fn decode_id(key: &[u8]) -> Result<u64> {
    let bytes = key
        .try_into()
        .map_err(|_| Error::Corrupt("a key has the wrong length".into()))?;
    Ok(u64::from_be_bytes(bytes))
}

// ---- rows ----

pub fn encode_row(row: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    row.iter().for_each(|value| put_value(&mut out, value));
    out
}

pub fn put_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(0),
        Value::Int(n) => {
            out.push(1);
            out.extend(n.to_le_bytes());
        }
        Value::Float(n) => {
            out.push(2);
            out.extend(n.to_le_bytes());
        }
        Value::Text(s) => {
            out.push(3);
            put_text(out, s);
        }
        Value::Bool(b) => out.extend([4, u8::from(*b)]),
    }
}

pub fn decode_row(bytes: &[u8], columns: usize) -> Result<Vec<Value>> {
    let mut r = Reader { rest: bytes };
    let row = (0..columns).map(|_| r.value()).collect::<Result<_>>()?;
    r.finish()?;
    Ok(row)
}

// ---- table descriptions ----

pub fn encode_table(name: &str, table: &Table) -> Vec<u8> {
    let mut out = Vec::new();
    put_text(&mut out, name);
    out.extend(table.root.to_le_bytes());
    out.extend(table.next_row.to_le_bytes());
    put_len(&mut out, table.columns.len());
    for column in &table.columns {
        put_text(&mut out, &column.name);
        out.push(match column.data_type {
            DataType::Int => 1,
            DataType::Float => 2,
            DataType::Text => 3,
            DataType::Bool => 4,
        });
        out.push(u8::from(column.not_null));
    }
    put_len(&mut out, table.indexes.len());
    for index in &table.indexes {
        put_text(&mut out, &index.name);
        put_len(&mut out, index.column);
        out.extend(index.root.to_le_bytes());
    }
    // Everything below was added in version 0.7.
    for column in &table.columns {
        out.push(u8::from(column.serial));
        put_value(&mut out, &column.default);
    }
    for index in &table.indexes {
        out.push(match index.kind {
            IndexKind::Plain => 0,
            IndexKind::Unique => 1,
            IndexKind::Primary => 2,
        });
    }
    out.extend(table.last_serial.to_le_bytes());
    out
}

pub fn decode_table(id: u64, bytes: &[u8]) -> Result<(String, Table)> {
    let mut r = Reader { rest: bytes };
    let name = r.text()?;
    let root = r.u32()?;
    let next_row = u64::from_le_bytes(r.array()?);
    let mut columns = r.list(|r| {
        Ok(Column {
            name: r.text()?,
            data_type: match r.byte()? {
                1 => DataType::Int,
                2 => DataType::Float,
                3 => DataType::Text,
                4 => DataType::Bool,
                _ => return Err(bad_record()),
            },
            not_null: r.byte()? != 0,
            default: Value::Null,
            serial: false,
        })
    })?;
    let mut indexes = r.list(|r| {
        Ok(Index {
            name: r.text()?,
            column: r.u32()? as usize,
            root: r.u32()?,
            kind: IndexKind::Plain,
        })
    })?;
    let mut last_serial = 0;
    // Older files end here.
    if !r.rest.is_empty() {
        for column in &mut columns {
            column.serial = r.byte()? != 0;
            column.default = r.value()?;
        }
        for index in &mut indexes {
            index.kind = match r.byte()? {
                0 => IndexKind::Plain,
                1 => IndexKind::Unique,
                2 => IndexKind::Primary,
                _ => return Err(bad_record()),
            };
        }
        last_serial = i64::from_le_bytes(r.array()?);
    }
    r.finish()?;
    if indexes.iter().any(|i| i.column >= columns.len()) {
        return Err(bad_record());
    }
    let table = Table {
        id,
        columns,
        indexes,
        root,
        next_row,
        last_serial,
    };
    Ok((name, table))
}

// ---- helpers ----

fn put_text(out: &mut Vec<u8>, s: &str) {
    put_len(out, s.len());
    out.extend(s.as_bytes());
}

/// A length over 4 GB would not fit, but then the whole record is over 4 GB
/// too and the B+Tree refuses to store it.
fn put_len(out: &mut Vec<u8>, len: usize) {
    out.extend((len as u32).to_le_bytes());
}

fn bad_record() -> Error {
    Error::Corrupt("a record could not be read".into())
}

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(n).ok_or_else(bad_record)?;
        self.rest = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn text(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| bad_record())
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        (0..self.u32()?).map(|_| item(self)).collect()
    }

    fn value(&mut self) -> Result<Value> {
        Ok(match self.byte()? {
            0 => Value::Null,
            1 => Value::Int(i64::from_le_bytes(self.array()?)),
            2 => Value::Float(f64::from_le_bytes(self.array()?)),
            3 => Value::Text(self.text()?),
            4 => Value::Bool(self.byte()? != 0),
            _ => return Err(bad_record()),
        })
    }

    fn finish(&self) -> Result<()> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(bad_record())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_value_survives_encoding() {
        let row = vec![
            Value::Null,
            Value::Int(i64::MIN),
            Value::Float(-0.5),
            Value::Text("Gəncə\n".into()),
            Value::Bool(true),
        ];
        assert_eq!(decode_row(&encode_row(&row), row.len()).unwrap(), row);
    }

    #[test]
    fn index_keys_sort_like_values() {
        let float = Value::Float;
        let text = |s: &str| Value::Text(s.into());
        let sorted = [
            vec![i64::MIN, -2, -1, 0, 1, 256, i64::MAX]
                .into_iter()
                .map(Value::Int)
                .collect(),
            vec![
                float(-1e300),
                float(-1.5),
                float(-1e-9),
                float(0.0),
                float(2.5),
                float(1e300),
            ],
            vec![
                text(""),
                text("\0"),
                text("\0a"),
                text("a"),
                text("a\0"),
                text("a\0b"),
                text("ab"),
                text("ə"),
            ],
            vec![Value::Bool(false), Value::Bool(true)],
        ];
        for values in sorted {
            let keys: Vec<_> = values.iter().map(index_key).collect();
            assert!(keys.is_sorted_by(|a, b| a < b), "{values:?}");
            assert!(NULL_KEY < MIN_KEY && MIN_KEY < &keys[0][..]);
            assert!(&keys[keys.len() - 1][..] < MAX_KEY);
        }
        assert_eq!(index_key(&float(-0.0)), index_key(&float(0.0)));
    }

    #[test]
    fn prefix_keys_enclose_exactly_the_texts_with_the_prefix() {
        let long = "x".repeat(300);
        for prefix in ["a", "a\0", "ə", &long] {
            let (lower, upper) = prefix_keys(prefix);
            let inside = |s: &str| {
                let key = index_key(&Value::Text(s.into()));
                lower <= key && key <= upper
            };
            for end in ["", "\0", "\0z", "z", "\u{10FFFF}"] {
                assert!(inside(&format!("{prefix}{end}")), "{prefix:?} {end:?}");
            }
            for other in ["", "\u{1}", "b", "ɚ", "y"] {
                assert!(!inside(other), "{prefix:?} {other:?}");
            }
        }
    }

    #[test]
    fn the_longest_index_key_fits_in_the_tree() {
        let key = index_key(&Value::Text("\0".repeat(10_000)));
        assert!(key.len() + 8 <= crate::btree::MAX_KEY);
    }
}
