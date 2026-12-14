//! Turns rows, index keys and table descriptions into bytes and back.

use crate::ast::{Column, Default, IndexKind, OnDelete};
use crate::catalog::{ForeignKey, Index, StoredView, Table};
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::login::Verifier;
use crate::users::{Rights, User};
use crate::value::{DataType, DecimalSize, Value};

/// Longer text is cut in index keys; the query re-checks the full row anyway.
const INDEXED_TEXT: usize = 256;
/// How many columns an index can have.
pub const MAX_INDEX_COLUMNS: usize = 8;

/// The columns of an index share the room in its keys. This is how much of a
/// text each gets.
pub fn text_limit(columns: usize) -> usize {
    INDEXED_TEXT / columns.max(1)
}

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
    let mut key = Vec::new();
    put_index_key(&mut key, value, INDEXED_TEXT);
    key
}

/// Adds the key of one column, with `limit` bytes of a text. No key is the
/// beginning of another one, so keys in a row sort by the first, then by the
/// second, and so on.
pub fn put_index_key(key: &mut Vec<u8>, value: &Value, limit: usize) {
    if *value == Value::Null {
        return key.extend(NULL_KEY);
    }
    key.extend(MIN_KEY);
    match value {
        Value::Null => {}
        // Flipping the sign bit puts negative numbers before positive ones.
        Value::Int(n) | Value::Timestamp(n) => key.extend((n ^ i64::MIN).to_be_bytes()),
        Value::Date(days) => key.extend((days ^ i32::MIN).to_be_bytes()),
        Value::Decimal(n) => put_key_decimal(key, *n),
        Value::Float(n) => {
            // `+ 0.0` turns -0.0 into 0.0, because the two are equal in SQL.
            let bits = (n + 0.0).to_bits();
            // Larger negative floats have larger bits, so flip all of them.
            let negative = bits >> 63 == 1;
            let ordered = if negative { !bits } else { bits ^ 1 << 63 };
            key.extend(ordered.to_be_bytes());
        }
        Value::Text(s) | Value::Json(s) => {
            // Ends with 0 0, and a real 0 becomes 0 255, so a text always sorts
            // before a longer text that begins with it.
            put_key_bytes(key, s.as_bytes(), limit);
            key.extend([0, 0]);
        }
        Value::Blob(bytes) => {
            put_key_bytes(key, bytes, limit);
            key.extend([0, 0]);
        }
        Value::Bool(b) => key.push(u8::from(*b)),
    }
}

/// Whether only the beginning of a value fits into an index key, so that others
/// can have the same key.
pub fn is_cut(value: &Value, limit: usize) -> bool {
    match value {
        Value::Text(s) | Value::Json(s) => s.len() > limit,
        Value::Blob(bytes) => bytes.len() > limit,
        _ => false,
    }
}

/// How long the key of the first column is, if it has this type.
pub fn first_key_len(key: &[u8], data_type: DataType) -> Result<usize> {
    let len = match (key.first(), data_type) {
        (Some(0), _) => Some(1), // NULL
        (_, DataType::Int | DataType::Timestamp | DataType::Float) => Some(9),
        (_, DataType::Date) => Some(5),
        (_, DataType::Bool) => Some(2),
        (_, DataType::Decimal) => match key.get(1) {
            Some(1) => Some(2), // zero
            Some(sign) => {
                let end = if *sign == 0 { 255 } else { 0 };
                let digits = key.iter().skip(3);
                digits.take(50).position(|b| *b == end).map(|n| n + 4)
            }
            None => None,
        },
        (_, DataType::Text | DataType::Json | DataType::Blob) => {
            let mut at = 1;
            loop {
                match key.get(at..at + 2) {
                    None => break None,
                    Some([0, 0]) => break Some(at + 2),
                    Some([0, _]) => at += 2,
                    Some(_) => at += 1,
                }
            }
        }
    };
    len.filter(|len| *len <= key.len()).ok_or_else(bad_record)
}

/// The sign, then where the point is, then the digits without the zeros at
/// either end. All of it is turned around for negative numbers.
fn put_key_decimal(key: &mut Vec<u8>, n: Decimal) {
    if n.is_zero() {
        key.push(1);
        return;
    }
    let digits = n.units().unsigned_abs().to_string();
    let point = digits.len() as i32 - i32::from(n.scale()); // from -37 to 38
    let negative = n.units() < 0;
    key.push(if negative { 0 } else { 2 });
    let digits = digits.trim_end_matches('0').bytes().map(|b| b - b'0' + 1);
    let bytes = std::iter::once((point + 100) as u8)
        .chain(digits)
        .chain([0]);
    key.extend(bytes.map(|b| if negative { !b } else { b }));
}

fn put_key_bytes(key: &mut Vec<u8>, bytes: &[u8], limit: usize) {
    for byte in bytes.iter().take(limit) {
        key.push(*byte);
        if *byte == 0 {
            key.push(255);
        }
    }
}

/// The keys of all texts that begin with `prefix` lie between these two.
pub fn prefix_keys(prefix: &str, limit: usize) -> (Vec<u8>, Vec<u8>) {
    let mut lower = MIN_KEY.to_vec();
    put_key_bytes(&mut lower, prefix.as_bytes(), limit);
    let mut upper = lower.clone();
    upper.push(255); // no text contains this byte
    (lower, upper)
}

/// The key of some values in an index of `columns` columns, of which these are
/// the first ones.
pub fn values_key<'a>(values: impl Iterator<Item = &'a Value>, columns: usize) -> Vec<u8> {
    let mut key = Vec::new();
    for value in values {
        put_index_key(&mut key, value, text_limit(columns));
    }
    key
}

/// An index entry: the values, then the row number to tell equal values apart.
pub fn entry_key(index: &Index, row: &[Value], row_id: u64) -> Vec<u8> {
    let values = index.columns.iter().map(|column| &row[*column]);
    let mut key = values_key(values, index.columns.len());
    key.extend(row_id.to_be_bytes());
    key
}

/// The values of an index entry, and its row number.
pub fn split_entry(key: &[u8]) -> Result<(&[u8], u64)> {
    let (values, id) = key.split_at(key.len().saturating_sub(8));
    Ok((values, decode_id(id)?))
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
        Value::Decimal(n) => {
            out.extend([5, n.scale()]);
            out.extend(n.units().to_le_bytes());
        }
        Value::Date(days) => {
            out.push(6);
            out.extend(days.to_le_bytes());
        }
        Value::Timestamp(micros) => {
            out.push(7);
            out.extend(micros.to_le_bytes());
        }
        Value::Blob(bytes) => {
            out.push(8);
            put_len(out, bytes.len());
            out.extend(bytes);
        }
        Value::Json(s) => {
            out.push(9);
            put_text(out, s);
        }
    }
}

/// Puts the values of a row into `slots`, but only those that are used. The
/// others keep what they had.
pub fn decode_used(bytes: &[u8], slots: &mut [Value], used: &[bool]) -> Result<()> {
    let mut r = Reader { rest: bytes };
    for (slot, used) in slots.iter_mut().zip(used) {
        if *used {
            *slot = r.value()?;
        } else {
            r.skip_value()?;
        }
    }
    r.finish()
}

pub fn decode_row(bytes: &[u8], columns: usize) -> Result<Vec<Value>> {
    let mut r = Reader { rest: bytes };
    let row = (0..columns).map(|_| r.value()).collect::<Result<_>>()?;
    r.finish()?;
    Ok(row)
}

// ---- table descriptions ----

/// The same numbers stand before the values in `put_value`.
const TYPES: [DataType; 9] = [
    DataType::Int,
    DataType::Float,
    DataType::Text,
    DataType::Bool,
    DataType::Decimal,
    DataType::Date,
    DataType::Timestamp,
    DataType::Blob,
    DataType::Json,
];

pub fn type_number(data_type: DataType) -> u8 {
    let position = TYPES.iter().position(|t| *t == data_type);
    position.map_or(0, |i| i as u8 + 1) // all are there
}

pub fn type_of_number(number: u8) -> Result<DataType> {
    let data_type = TYPES.get(usize::from(number).wrapping_sub(1));
    data_type.copied().ok_or_else(bad_record)
}

pub fn encode_table(name: &str, table: &Table) -> Vec<u8> {
    let mut out = Vec::new();
    put_text(&mut out, name);
    out.extend(table.root.to_le_bytes());
    out.extend(table.next_row.to_le_bytes());
    put_len(&mut out, table.columns.len());
    for column in &table.columns {
        put_text(&mut out, &column.name);
        out.push(type_number(column.data_type));
        out.push(u8::from(column.not_null));
    }
    put_len(&mut out, table.indexes.len());
    for index in &table.indexes {
        put_text(&mut out, &index.name);
        put_len(&mut out, index.columns[0]);
        out.extend(index.root.to_le_bytes());
    }
    // Everything below was added in version 0.7.
    for column in &table.columns {
        out.push(u8::from(column.serial));
        put_value(
            &mut out,
            match &column.default {
                Default::Value(value) => value,
                Default::Now => &Value::Null,
            },
        );
    }
    for index in &table.indexes {
        out.push(match index.kind {
            IndexKind::Plain => 0,
            IndexKind::Unique => 1,
            IndexKind::Primary => 2,
        });
    }
    out.extend(table.last_serial.to_le_bytes());
    // And this in version 0.8.
    for column in &table.columns {
        out.push(u8::from(column.default == Default::Now));
        let size = column.size.map_or([0, 0], |s| [s.precision, s.scale]);
        out.extend(size);
    }
    // And this in version 0.9.
    put_len(&mut out, table.foreign_keys.len());
    for key in &table.foreign_keys {
        put_len(&mut out, key.column);
        out.extend(key.parent.to_le_bytes());
        put_len(&mut out, key.parent_column);
        out.push(match key.on_delete {
            OnDelete::Refuse => 0,
            OnDelete::Cascade => 1,
            OnDelete::SetNull => 2,
        });
    }
    // And this in version 0.10.
    for index in &table.indexes {
        let others = &index.columns[1..];
        put_len(&mut out, others.len());
        others.iter().for_each(|column| put_len(&mut out, *column));
    }
    out
}

/// Stands where a table has the length of its name.
const VIEW_MARK: u32 = u32::MAX;

pub fn encode_view(name: &str, view: &StoredView) -> Vec<u8> {
    let mut out = VIEW_MARK.to_le_bytes().to_vec();
    put_text(&mut out, name);
    put_text(&mut out, &view.sql);
    let columns = view.columns.as_deref().unwrap_or(&[]); // a list is never empty
    put_len(&mut out, columns.len());
    columns.iter().for_each(|name| put_text(&mut out, name));
    out
}

/// What the catalog holds, with its name.
pub enum Stored {
    Table(String, Table),
    View(String, StoredView),
    User(String, User),
}

/// Like `VIEW_MARK`. Users came with version 0.11.
const USER_MARK: u32 = u32::MAX - 1;

pub fn encode_user(name: &str, user: &User) -> Vec<u8> {
    let mut out = USER_MARK.to_le_bytes().to_vec();
    put_text(&mut out, name);
    out.extend(user.stamp.to_le_bytes());
    out.push(u8::from(user.superuser));
    out.extend(user.password.salt);
    out.extend(user.password.iterations.to_le_bytes());
    out.extend(user.password.stored_key);
    out.extend(user.password.server_key);
    put_len(&mut out, user.rights.len());
    for (id, rights) in &user.rights {
        out.extend(id.to_le_bytes());
        out.push(rights.0);
    }
    out
}

fn decode_user(id: u64, bytes: &[u8]) -> Result<(String, User)> {
    let mut r = Reader { rest: bytes };
    let name = r.text()?;
    let user = User {
        id,
        stamp: u64::from_le_bytes(r.array()?),
        superuser: r.byte()? != 0,
        password: Verifier {
            salt: r.array()?,
            iterations: r.u32()?,
            stored_key: r.array()?,
            server_key: r.array()?,
        },
        rights: r
            .list(|r| Ok((u64::from_le_bytes(r.array()?), Rights(r.byte()?))))?
            .into_iter()
            .collect(),
    };
    r.finish()?;
    Ok((name, user))
}

pub fn decode_stored(id: u64, bytes: &[u8]) -> Result<Stored> {
    if let Some(rest) = bytes.strip_prefix(&USER_MARK.to_le_bytes()) {
        let (name, user) = decode_user(id, rest)?;
        return Ok(Stored::User(name, user));
    }
    let Some(rest) = bytes.strip_prefix(&VIEW_MARK.to_le_bytes()) else {
        let (name, table) = decode_table(id, bytes)?;
        return Ok(Stored::Table(name, table));
    };
    let mut r = Reader { rest };
    let name = r.text()?;
    let sql = r.text()?;
    let columns = r.list(Reader::text)?;
    r.finish()?;
    let columns = (!columns.is_empty()).then_some(columns);
    Ok(Stored::View(name, StoredView { id, columns, sql }))
}

fn decode_table(id: u64, bytes: &[u8]) -> Result<(String, Table)> {
    let mut r = Reader { rest: bytes };
    let name = r.text()?;
    let root = r.u32()?;
    let next_row = u64::from_le_bytes(r.array()?);
    let mut columns = r.list(|r| {
        Ok(Column {
            name: r.text()?,
            data_type: type_of_number(r.byte()?)?,
            size: None,
            not_null: r.byte()? != 0,
            default: Default::Value(Value::Null),
            serial: false,
        })
    })?;
    let mut indexes = r.list(|r| {
        Ok(Index {
            name: r.text()?,
            columns: vec![r.u32()? as usize],
            root: r.u32()?,
            kind: IndexKind::Plain,
        })
    })?;
    let mut last_serial = 0;
    // Older files end here.
    if !r.rest.is_empty() {
        for column in &mut columns {
            column.serial = r.byte()? != 0;
            column.default = Default::Value(r.value()?);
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
    if !r.rest.is_empty() {
        for column in &mut columns {
            if r.byte()? != 0 {
                column.default = Default::Now;
            }
            let [precision, scale] = r.array()?;
            column.size = DecimalSize::new(precision.into(), scale.into()); // 0 is none
        }
    }
    let mut foreign_keys = Vec::new();
    if !r.rest.is_empty() {
        foreign_keys = r.list(|r| {
            Ok(ForeignKey {
                column: r.u32()? as usize,
                parent: u64::from_le_bytes(r.array()?),
                parent_column: r.u32()? as usize,
                on_delete: match r.byte()? {
                    0 => OnDelete::Refuse,
                    1 => OnDelete::Cascade,
                    2 => OnDelete::SetNull,
                    _ => return Err(bad_record()),
                },
            })
        })?;
    }
    if !r.rest.is_empty() {
        for index in &mut indexes {
            index.columns.extend(r.list(|r| Ok(r.u32()? as usize))?);
        }
    }
    r.finish()?;
    let keys = foreign_keys.iter().map(|key| key.column);
    let mut used = indexes.iter().flat_map(|i| i.columns.clone()).chain(keys);
    if used.any(|column| column >= columns.len()) {
        return Err(bad_record());
    }
    let table = Table {
        id,
        columns,
        indexes,
        foreign_keys,
        root,
        next_row,
        last_serial,
    };
    Ok((name, table))
}

// ---- helpers ----

pub(crate) fn put_text(out: &mut Vec<u8>, s: &str) {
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

pub(crate) struct Reader<'a> {
    pub(crate) rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(n).ok_or_else(bad_record)?;
        self.rest = tail;
        Ok(head)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    pub(crate) fn byte(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    pub(crate) fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(crate) fn text(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| bad_record())
    }

    pub(crate) fn list<T>(
        &mut self,
        mut item: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        (0..self.u32()?).map(|_| item(self)).collect()
    }

    pub(crate) fn value(&mut self) -> Result<Value> {
        Ok(match self.byte()? {
            0 => Value::Null,
            1 => Value::Int(i64::from_le_bytes(self.array()?)),
            2 => Value::Float(f64::from_le_bytes(self.array()?)),
            3 => Value::Text(self.text()?),
            4 => Value::Bool(self.byte()? != 0),
            5 => {
                let scale = self.byte()?;
                let units = i128::from_le_bytes(self.array()?);
                Value::Decimal(Decimal::new(units, scale).ok_or_else(bad_record)?)
            }
            6 => Value::Date(i32::from_le_bytes(self.array()?)),
            7 => Value::Timestamp(i64::from_le_bytes(self.array()?)),
            8 => {
                let len = self.u32()? as usize;
                Value::Blob(self.take(len)?.to_vec())
            }
            9 => Value::Json(self.text()?),
            _ => return Err(bad_record()),
        })
    }

    pub(crate) fn skip_value(&mut self) -> Result<()> {
        let len = match self.byte()? {
            0 => 0,
            4 => 1,
            6 => 4,
            1 | 2 | 7 => 8,
            5 => 17,
            3 | 8 | 9 => self.u32()? as usize,
            _ => return Err(bad_record()),
        };
        self.take(len).map(drop)
    }

    pub(crate) fn finish(&self) -> Result<()> {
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
            Value::Decimal(Decimal::parse("-12.50").unwrap()),
            Value::Date(-5),
            Value::Timestamp(i64::MIN),
            Value::Blob(vec![0, 255]),
            Value::Json("{}".into()),
        ];
        let bytes = encode_row(&row);
        assert_eq!(decode_row(&bytes, row.len()).unwrap(), row);
        for wanted in 0..row.len() {
            let used: Vec<bool> = (0..row.len()).map(|i| i == wanted).collect();
            let mut slots = vec![Value::Bool(true); row.len()];
            let mut expected = slots.clone();
            expected[wanted] = row[wanted].clone();
            decode_used(&bytes, &mut slots, &used).unwrap();
            assert_eq!(slots, expected);
        }
    }

    #[test]
    fn a_table_survives_encoding() {
        let column = |default, serial, size| Column {
            name: "a".into(),
            data_type: DataType::Decimal,
            size,
            not_null: serial,
            default,
            serial,
        };
        let table = Table {
            id: 7,
            columns: vec![
                column(Default::Now, false, DecimalSize::new(10, 2)),
                column(Default::Value(Value::Int(5)), true, None),
            ],
            indexes: vec![Index {
                name: "i".into(),
                columns: vec![1, 0],
                kind: IndexKind::Primary,
                root: 3,
            }],
            foreign_keys: vec![ForeignKey {
                column: 1,
                parent: 5,
                parent_column: 2,
                on_delete: OnDelete::Cascade,
            }],
            root: 9,
            next_row: 10,
            last_serial: 11,
        };
        let (name, decoded) = decode_table(7, &encode_table("t", &table)).unwrap();
        assert_eq!(name, "t");
        assert_eq!(format!("{decoded:?}"), format!("{table:?}"));
    }

    #[test]
    fn a_view_survives_encoding() {
        for columns in [None, Some(vec!["a".to_string(), "ə".into()])] {
            let sql = "SELECT 1, 2".into();
            let view = StoredView {
                id: 3,
                columns,
                sql,
            };
            let Ok(Stored::View(name, decoded)) = decode_stored(3, &encode_view("v", &view)) else {
                panic!("not a view")
            };
            assert_eq!((name.as_str(), decoded), ("v", view));
        }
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
            [
                "-1e37", "-101", "-100.5", "-100", "-99", "-1.01", "-1", "-0.5", "-0.05", "0",
                "1e-38", "0.05", "0.5", "0.51", "1", "1.01", "9", "10", "99.5", "100", "1e37",
            ]
            .map(|n| Value::Decimal(Decimal::parse(n).unwrap()))
            .to_vec(),
            vec![
                Value::Date(-400),
                Value::Date(-1),
                Value::Date(0),
                Value::Date(70_000),
            ],
            vec![Value::Timestamp(-1), Value::Timestamp(0)],
            vec![
                Value::Blob(vec![]),
                Value::Blob(vec![0]),
                Value::Blob(vec![0, 255]),
                Value::Blob(vec![1]),
                Value::Blob(vec![255]),
                Value::Blob(vec![255, 255]),
            ],
        ];
        for values in sorted {
            let keys: Vec<_> = values.iter().map(index_key).collect();
            assert!(keys.is_sorted_by(|a, b| a < b), "{values:?}");
            assert!(NULL_KEY < MIN_KEY && MIN_KEY < &keys[0][..]);
            assert!(&keys[keys.len() - 1][..] < MAX_KEY);
        }
        assert_eq!(index_key(&float(-0.0)), index_key(&float(0.0)));
        let decimal = |n| index_key(&Value::Decimal(Decimal::parse(n).unwrap()));
        assert_eq!(decimal("-1.50"), decimal("-1.5"));
    }

    #[test]
    fn prefix_keys_enclose_exactly_the_texts_with_the_prefix() {
        let long = "x".repeat(300);
        for prefix in ["a", "a\0", "ə", &long] {
            let (lower, upper) = prefix_keys(prefix, text_limit(1));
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
        let long = [
            Value::Text("\0".repeat(10_000)),
            Value::Decimal(Decimal::parse(&format!("-{}", "9".repeat(38))).unwrap()),
        ];
        for columns in 1..=MAX_INDEX_COLUMNS {
            for value in &long {
                let key = values_key((0..columns).map(|_| value), columns);
                assert!(key.len() + 8 <= crate::btree::MAX_KEY, "{columns}");
            }
        }
    }

    #[test]
    fn keys_of_several_columns_can_be_taken_apart() {
        let long = "\0x".repeat(200);
        for text in [
            "0", "7", "-7", "100", "-0.05", "0.5", "a", "a\0", "\0\0", "", &long,
        ] {
            let decimal = Decimal::parse(text).map(Value::Decimal);
            let values = [
                decimal.unwrap_or(Value::Null),
                Value::Text(text.into()),
                Value::Blob(text.into()),
                Value::Int(-1),
                Value::Bool(true),
                Value::Date(5),
                Value::Float(0.5),
            ];
            for value in &values {
                let mut key = Vec::new();
                put_index_key(&mut key, value, 100);
                let len = key.len();
                let data_type = value.data_type().unwrap_or(DataType::Decimal);
                key.extend(values_key(values.iter(), 2));
                assert_eq!(first_key_len(&key, data_type).unwrap(), len, "{value:?}");
                assert!(first_key_len(&key[..len - 1], data_type).is_err());
            }
        }
    }
}
