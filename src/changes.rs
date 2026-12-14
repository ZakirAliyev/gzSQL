//! Adds, changes and deletes rows, together with their index entries, and
//! keeps the rules: UNIQUE, NOT NULL and FOREIGN KEY.

use std::collections::{BTreeMap, HashMap};

use crate::ast::{IndexKind, OnDelete};
use crate::btree::{self, Cursor};
use crate::catalog::{Catalog, Index, Table, convert};
use crate::codec::{
    decode_id, decode_row, encode_row, entry_key, is_cut, split_entry, text_limit, values_key,
};
use crate::error::{Error, Result};
use crate::exec::read_row;
use crate::group::distinct_key;
use crate::pager::Pager;
use crate::query::Row;
use crate::value::Value;

/// Different values of a column, by their `distinct_key`.
type Values = HashMap<Vec<u8>, Value>;

/// The changes of one statement. Nothing is stored in the catalog until the
/// statement has worked.
pub struct Changes<'a> {
    /// As it was before the statement.
    catalog: &'a Catalog,
    /// The tables changed so far.
    pub tables: BTreeMap<String, Table>,
    /// The foreign keys that refer to a table; see `Catalog::references_to`.
    references: HashMap<String, Vec<(String, usize)>>,
    // What can only be checked once all rows are changed: `SET id = id + 1`
    // makes rows equal for a while, and rows may refer to later ones.
    /// Table, position of the index, and row.
    unique: Vec<(String, usize, u64)>,
    /// New values of a foreign key (a table, and the position there), which a
    /// row of the parent must have.
    needed: HashMap<(String, usize), Values>,
    /// Values that the parent lost, which no row may refer to.
    lost: HashMap<(String, usize), Values>,
}

impl<'a> Changes<'a> {
    pub fn new(catalog: &'a Catalog) -> Changes<'a> {
        Changes {
            catalog,
            tables: BTreeMap::new(),
            references: HashMap::new(),
            unique: Vec::new(),
            needed: HashMap::new(),
            lost: HashMap::new(),
        }
    }

    /// The newest version of a table.
    fn current(&self, name: &str) -> Result<&Table> {
        match self.tables.get(name) {
            Some(table) => Ok(table),
            None => Ok(self.catalog.table(name)?),
        }
    }

    pub fn row(&self, pager: &mut Pager, name: &str, id: u64) -> Result<Row> {
        read_row(pager, self.current(name)?, id)
    }

    /// The newest version of a table, to change it.
    fn table(&mut self, name: &str) -> Result<&mut Table> {
        if !self.tables.contains_key(name) {
            let table = self.catalog.table(name)?.as_ref().clone();
            self.tables.insert(name.to_string(), table);
        }
        let table = self.tables.get_mut(name);
        table.ok_or_else(|| Error::Query(format!("no table \"{name}\"")))
    }

    fn references_to(&mut self, name: &str) -> Result<Vec<(String, usize)>> {
        if let Some(known) = self.references.get(name) {
            return Ok(known.clone());
        }
        let found = self.catalog.references_to(self.current(name)?.id);
        self.references.insert(name.to_string(), found.clone());
        Ok(found)
    }

    /// Adds a row. `None` stands for a value that was not given.
    pub fn insert(
        &mut self,
        pager: &mut Pager,
        name: &str,
        given: Vec<Option<Value>>,
    ) -> Result<Row> {
        let table = self.table(name)?;
        let given = given.into_iter().enumerate();
        let row = given.map(|(i, value)| table.value_or_default(i, value));
        let row = row.collect::<Result<Row>>()?;
        table.check_not_null(&row)?;
        let id = table.next_row;
        table.next_row += 1;
        btree::insert(pager, &mut table.root, &id.to_be_bytes(), &encode_row(&row))?;
        for index in &mut table.indexes {
            let key = entry_key(index, &row, id);
            btree::insert(pager, &mut index.root, &key, &[])?;
        }
        for index in &table.indexes {
            check_unique(pager, name, table, index, &row, id)?;
        }
        self.note_needed(name, &row, None)?;
        Ok(row)
    }

    /// Gives columns of a row new values.
    pub fn update(
        &mut self,
        pager: &mut Pager,
        name: &str,
        id: u64,
        old: &Row,
        values: Vec<(usize, Value)>,
    ) -> Result<()> {
        let table = self.table(name)?;
        let mut new = old.clone();
        for (i, value) in values {
            new[i] = convert(value, &table.columns[i])?;
            let value = new[i].clone();
            table.note_serial(i, &value);
        }
        table.check_not_null(&new)?;
        btree::insert(pager, &mut table.root, &id.to_be_bytes(), &encode_row(&new))?;
        let mut unique = Vec::new();
        for (i, index) in table.indexes.iter_mut().enumerate() {
            let old_key = entry_key(index, old, id);
            let new_key = entry_key(index, &new, id);
            if old_key != new_key {
                delete_entry(pager, index, &old_key)?;
                btree::insert(pager, &mut index.root, &new_key, &[])?;
            }
            // Not only if the keys differ: the end of a long text is not in
            // its key.
            let is_new = index.columns.iter().any(|i| old[*i] != new[*i]);
            if index.kind != IndexKind::Plain && is_new {
                unique.push((name.to_string(), i, id));
            }
        }
        self.unique.extend(unique);
        self.note_needed(name, &new, Some(old))?;
        for (child, i) in self.references_to(name)? {
            let column = self.current(&child)?.foreign_keys[i].parent_column;
            if old[column] != new[column] {
                add_value(self.lost.entry((child, i)).or_default(), &old[column]);
            }
        }
        Ok(())
    }

    /// Deletes rows, and what depends on them.
    pub fn delete(&mut self, pager: &mut Pager, name: &str, ids: Vec<u64>) -> Result<()> {
        let mut waiting = vec![(name.to_string(), ids)];
        while let Some((name, ids)) = waiting.pop() {
            let children = self.references_to(&name)?;
            let mut lost = vec![Values::new(); children.len()];
            let mut columns = Vec::new();
            for (child, i) in &children {
                columns.push(self.current(child)?.foreign_keys[*i].parent_column);
            }
            let table = self.table(&name)?;
            for id in ids {
                // Two ways may lead to the same row.
                let Some(row) = btree::get(pager, table.root, &id.to_be_bytes())? else {
                    continue;
                };
                let row = decode_row(&row, table.columns.len())?;
                btree::delete(pager, &mut table.root, &id.to_be_bytes())?;
                for index in &mut table.indexes {
                    let key = entry_key(index, &row, id);
                    delete_entry(pager, index, &key)?;
                }
                for (lost, column) in lost.iter_mut().zip(&columns) {
                    add_value(lost, &row[*column]);
                }
            }
            for ((child, i), lost) in children.into_iter().zip(lost) {
                let table = self.current(&child)?;
                let key = table.foreign_keys[i];
                match key.on_delete {
                    OnDelete::Refuse => {
                        self.lost.entry((child, i)).or_default().extend(lost);
                    }
                    OnDelete::Cascade => {
                        let ids = find_rows(pager, table, key.column, &lost, usize::MAX)?;
                        if !ids.is_empty() {
                            waiting.push((child, ids));
                        }
                    }
                    OnDelete::SetNull => {
                        for id in find_rows(pager, table, key.column, &lost, usize::MAX)? {
                            let row = self.row(pager, &child, id)?;
                            let values = vec![(key.column, Value::Null)];
                            self.update(pager, &child, id, &row, values)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Notes the new values of foreign keys.
    fn note_needed(&mut self, name: &str, new: &Row, old: Option<&Row>) -> Result<()> {
        let keys = self.current(name)?.foreign_keys.iter();
        let columns: Vec<usize> = keys.map(|key| key.column).collect();
        for (i, column) in columns.into_iter().enumerate() {
            if old.is_none_or(|old| old[column] != new[column]) {
                let values = self.needed.entry((name.to_string(), i)).or_default();
                add_value(values, &new[column]);
            }
        }
        Ok(())
    }

    /// Checks the rules that had to wait.
    pub fn finish(&mut self, pager: &mut Pager) -> Result<()> {
        for (name, i, id) in &self.unique {
            let table = self.current(name)?;
            let index = &table.indexes[*i];
            // A later change of the same statement may have deleted it.
            let Some(row) = btree::get(pager, table.root, &id.to_be_bytes())? else {
                continue;
            };
            let row = decode_row(&row, table.columns.len())?;
            check_unique(pager, name, table, index, &row, *id)?;
        }
        for ((name, i), values) in &self.needed {
            let table = self.current(name)?;
            let key = table.foreign_keys[*i];
            let (parent_name, parent) = self.parent(key.parent)?;
            for value in values.values() {
                if !has_value(pager, parent, key.parent_column, value)? {
                    return Err(Error::ForeignKey(format!(
                        "\"{name}\" needs a row in \"{parent_name}\" with {} = {}",
                        parent.columns[key.parent_column].name,
                        shorten(value)
                    )));
                }
            }
        }
        for ((name, i), values) in &self.lost {
            let table = self.current(name)?;
            let key = table.foreign_keys[*i];
            let (parent_name, parent) = self.parent(key.parent)?;
            let mut gone = Values::new();
            for (id, value) in values {
                if !has_value(pager, parent, key.parent_column, value)? {
                    gone.insert(id.clone(), value.clone());
                }
            }
            if let Some(id) = find_rows(pager, table, key.column, &gone, 1)?.first() {
                let row = read_row(pager, table, *id)?;
                return Err(Error::ForeignKey(format!(
                    "\"{name}\" still refers to the row of \"{parent_name}\" with {} = {}",
                    parent.columns[key.parent_column].name,
                    shorten(&row[key.column])
                )));
            }
        }
        Ok(())
    }

    fn parent(&self, id: u64) -> Result<(&str, &Table)> {
        // It may be the table that is being created.
        if let Some((name, table)) = self.tables.iter().find(|(_, table)| table.id == id) {
            return Ok((name, table));
        }
        let found = self.catalog.table_by_id(id);
        let (name, table) =
            found.ok_or_else(|| Error::Corrupt("a foreign key refers to no table".into()))?;
        Ok((name, table))
    }
}

/// NULL refers to nothing, so it is left out.
fn add_value(values: &mut Values, value: &Value) {
    if *value != Value::Null {
        values
            .entry(distinct_key(&[value]))
            .or_insert_with(|| value.clone());
    }
}

/// The rows, at most `max`, that have one of the values in a column.
fn find_rows(
    pager: &mut Pager,
    table: &Table,
    column: usize,
    values: &Values,
    max: usize,
) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    if values.is_empty() {
        return Ok(ids);
    }
    if let Some(index) = table.indexes.iter().find(|i| i.columns[0] == column) {
        for value in values.values() {
            if ids.len() >= max {
                break;
            }
            ids.extend(find_values(pager, table, index, &[value], max - ids.len())?);
        }
        return Ok(ids);
    }
    let mut cursor = Cursor::seek(pager, table.root, &[])?;
    while ids.len() < max
        && let Some((id, row)) = cursor.next(pager)?
    {
        let row = decode_row(&row, table.columns.len())?;
        if values.contains_key(&distinct_key(&[&row[column]])) {
            ids.push(decode_id(&id)?);
        }
    }
    Ok(ids)
}

/// The rows, at most `max`, that have exactly these values in the first columns
/// of an index.
fn find_values(
    pager: &mut Pager,
    table: &Table,
    index: &Index,
    values: &[&Value],
    max: usize,
) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    let columns = index.columns.len();
    let wanted = values_key(values.iter().copied(), columns);
    // Long texts with the same beginning have the same key.
    let limit = text_limit(columns);
    let is_exact = !values.iter().any(|value| is_cut(value, limit - 1));
    let mut cursor = Cursor::seek(pager, index.root, &wanted)?;
    while ids.len() < max
        && let Some((key, _)) = cursor.next(pager)?
        && key.starts_with(&wanted)
    {
        let (_, id) = split_entry(&key)?;
        if !is_exact {
            let row = read_row(pager, table, id)?;
            let mut pairs = index.columns.iter().zip(values);
            if pairs.any(|(column, value)| row[*column] != **value) {
                continue;
            }
        }
        ids.push(id);
    }
    Ok(ids)
}

fn has_value(pager: &mut Pager, table: &Table, column: usize, value: &Value) -> Result<bool> {
    let Some(index) = table.unique_index(column) else {
        return Err(Error::Corrupt(
            "a foreign key refers to a column that is not unique".into(),
        ));
    };
    Ok(!find_values(pager, table, index, &[value], 1)?.is_empty())
}

/// Fails if the index must be unique and another row than `id` has the same
/// values as `row`.
pub fn check_unique(
    pager: &mut Pager,
    table_name: &str,
    table: &Table,
    index: &Index,
    row: &[Value],
    id: u64,
) -> Result<()> {
    let values: Vec<&Value> = index.columns.iter().map(|column| &row[*column]).collect();
    if index.kind == IndexKind::Plain || values.contains(&&Value::Null) {
        return Ok(());
    }
    let mut found = find_values(pager, table, index, &values, 2)?;
    found.retain(|other| *other != id);
    if found.is_empty() {
        return Ok(());
    }
    Err(not_unique(table_name, table, index, row))
}

pub fn not_unique(table_name: &str, table: &Table, index: &Index, row: &[Value]) -> Error {
    let names = index.columns.iter().map(|i| table.columns[*i].name.clone());
    let values = index.columns.iter().map(|i| shorten(&row[*i]));
    Error::NotUnique(format!(
        "\"{table_name}\" already has a row with {} = {}",
        names.collect::<Vec<_>>().join(", "),
        values.collect::<Vec<_>>().join(", ")
    ))
}

/// Checks that every foreign key of a table finds its row.
pub fn check_references(pager: &mut Pager, catalog: &Catalog, table: &Table) -> Result<()> {
    for key in &table.foreign_keys {
        let parent = catalog.table_by_id(key.parent);
        let (_, parent) =
            parent.ok_or_else(|| Error::Corrupt("a foreign key refers to no table".into()))?;
        let mut cursor = Cursor::seek(pager, table.root, &[])?;
        while let Some((_, row)) = cursor.next(pager)? {
            let value = &decode_row(&row, table.columns.len())?[key.column];
            if *value != Value::Null && !has_value(pager, parent, key.parent_column, value)? {
                return Err(Error::Corrupt(format!(
                    "a foreign key refers to no row: {} = {}",
                    table.columns[key.column].name,
                    shorten(value)
                )));
            }
        }
    }
    Ok(())
}

fn shorten(value: &Value) -> String {
    let text = value.to_string();
    let mut shown: String = text.chars().take(50).collect();
    if shown.len() < text.len() {
        shown.push_str("...");
    }
    shown
}

pub fn missing_entry(index: &Index) -> Error {
    Error::Corrupt(format!("index \"{}\" has a missing entry", index.name))
}

fn delete_entry(pager: &mut Pager, index: &mut Index, key: &[u8]) -> Result<()> {
    if btree::delete(pager, &mut index.root, key)? {
        Ok(())
    } else {
        Err(missing_entry(index))
    }
}
