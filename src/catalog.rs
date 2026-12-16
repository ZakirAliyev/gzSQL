//! The tables, views and users of a database. (How they are stored is in `codec`.)

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::ast::{Column, Default, IndexKind, OnDelete};
use crate::btree::Cursor;
use crate::codec::{Stored, decode_id, decode_stored};
use crate::datetime;
use crate::error::{Error, Result};
use crate::pager::{PageId, Pager};
use crate::users::User;
use crate::value::{DataType, Value};

#[derive(Debug, Clone)]
pub struct Table {
    pub(crate) id: u64,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    pub(crate) root: PageId,
    pub(crate) next_row: u64,
    /// The largest number that the SERIAL column has had.
    pub(crate) last_serial: i64,
}

#[derive(Debug, Clone)]
pub struct Index {
    pub name: String,
    /// Positions of the indexed columns in the table. Entries are sorted by the
    /// first one, then by the second, and so on.
    pub columns: Vec<usize>,
    pub kind: IndexKind,
    pub(crate) root: PageId,
}

/// The values of a column must also be in a column of another table, the
/// parent, or be NULL. That column is UNIQUE or the primary key.
#[derive(Debug, Clone, Copy)]
pub struct ForeignKey {
    pub column: usize,
    /// The number of the table, since its name may change.
    pub parent: u64,
    pub parent_column: usize,
    pub on_delete: OnDelete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredView {
    pub(crate) id: u64,
    pub columns: Option<Vec<String>>,
    /// The text of its query. It is read anew for each use, so it sees the
    /// tables as they are then.
    pub sql: String,
}

/// Tables and views share their names, and the numbers are shared by all.
#[derive(Debug, Clone, std::default::Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Arc<Table>>,
    pub views: BTreeMap<String, Arc<StoredView>>,
    pub users: BTreeMap<String, Arc<User>>,
    /// The largest number that something dropped has had, or more.
    pub(crate) last_id: u64,
}

impl Catalog {
    pub fn table(&self, name: &str) -> Result<&Arc<Table>> {
        self.tables.get(name).ok_or_else(|| {
            Error::Query(if self.views.contains_key(name) {
                format!("\"{name}\" is a view, not a table")
            } else {
                format!("no table \"{name}\"")
            })
        })
    }

    pub fn table_by_id(&self, id: u64) -> Option<(&String, &Arc<Table>)> {
        self.tables.iter().find(|(_, table)| table.id == id)
    }

    /// Reads what is stored in a tree.
    pub fn load(pager: &mut Pager, root: PageId) -> Result<Catalog> {
        let mut catalog = Catalog::default();
        let mut cursor = Cursor::seek(pager, root, &[])?;
        while let Some((key, value)) = cursor.next(pager)? {
            match decode_stored(decode_id(&key)?, &value)? {
                Stored::Table(name, table) => drop(catalog.tables.insert(name, Arc::new(table))),
                Stored::View(name, view) => drop(catalog.views.insert(name, Arc::new(view))),
                Stored::User(name, user) => drop(catalog.users.insert(name, Arc::new(user))),
            }
        }
        Ok(catalog)
    }

    /// The roots of all tables and indexes.
    pub(crate) fn roots(&self) -> Vec<PageId> {
        let tables = self.tables.values();
        let roots = tables.flat_map(|table| {
            let indexes = table.indexes.iter().map(|index| index.root);
            indexes.chain([table.root])
        });
        roots.collect()
    }

    /// The largest number in use, or used before. No number is used twice, or a
    /// right on a new table could open an old one in the history.
    pub fn last_id(&self) -> u64 {
        let tables = self.tables.values().map(|t| t.id);
        let views = self.views.values().map(|v| v.id);
        let users = self.users.values().map(|u| u.id);
        let used = tables.chain(views).chain(users).max();
        used.unwrap_or(0).max(self.last_id)
    }

    pub fn next_id(&self) -> u64 {
        self.last_id() + 1
    }

    pub fn check_is_new(&self, name: &str) -> Result<()> {
        let kind = if self.tables.contains_key(name) {
            "table"
        } else if self.views.contains_key(name) {
            "view"
        } else {
            return Ok(());
        };
        Err(Error::Query(format!("{kind} \"{name}\" already exists")))
    }

    pub fn user(&self, name: &str) -> Result<&Arc<User>> {
        let user = self.users.get(name);
        user.ok_or_else(|| Error::Query(format!("no user \"{name}\"")))
    }

    /// The number of a table or view.
    pub fn id_of(&self, name: &str) -> Result<u64> {
        match self.views.get(name) {
            Some(view) => Ok(view.id),
            None => Ok(self.table(name)?.id),
        }
    }

    /// The name of a table or view.
    pub fn name_of(&self, id: u64) -> Option<&String> {
        let mut views = self.views.iter();
        let view = views.find(|(_, view)| view.id == id);
        let table = || self.table_by_id(id).map(|(name, _)| name);
        view.map(|(name, _)| name).or_else(table)
    }

    /// The table of an index, and its position there.
    pub fn find_index(&self, name: &str) -> Option<(String, usize)> {
        self.tables.iter().find_map(|(table_name, table)| {
            let i = table.indexes.iter().position(|i| i.name == name)?;
            Some((table_name.clone(), i))
        })
    }

    /// The foreign keys that refer to table `id`: whose, and the position there.
    pub fn references_to(&self, id: u64) -> Vec<(String, usize)> {
        let mut found = Vec::new();
        for (name, table) in &self.tables {
            for (i, key) in table.foreign_keys.iter().enumerate() {
                if key.parent == id {
                    found.push((name.clone(), i));
                }
            }
        }
        found
    }
}

impl Table {
    /// The index that keeps the values of a column unique.
    pub fn unique_index(&self, column: usize) -> Option<&Index> {
        let mut indexes = self.indexes.iter();
        indexes.find(|i| i.columns == [column] && i.kind != IndexKind::Plain)
    }

    /// What column `i` of a new row gets when `value` was given, or none.
    pub(crate) fn value_or_default(&mut self, i: usize, value: Option<Value>) -> Result<Value> {
        let column = &self.columns[i];
        match value {
            None if column.serial => {
                let next = self.last_serial.checked_add(1);
                self.last_serial = next.ok_or_else(|| {
                    Error::Query(format!("column \"{}\" has no number left", column.name))
                })?;
                Ok(Value::Int(self.last_serial))
            }
            None => match &column.default {
                Default::Value(value) => Ok(value.clone()),
                Default::Now => convert(Value::Timestamp(datetime::now()), column),
            },
            Some(value) => {
                self.note_serial(i, &value);
                Ok(value)
            }
        }
    }

    /// Keeps later automatic numbers above one that was given by hand.
    pub(crate) fn note_serial(&mut self, i: usize, value: &Value) {
        if let Value::Int(n) = value
            && self.columns[i].serial
        {
            self.last_serial = self.last_serial.max(*n);
        }
    }

    pub(crate) fn check_not_null(&self, row: &[Value]) -> Result<()> {
        for (value, column) in row.iter().zip(&self.columns) {
            if column.not_null && *value == Value::Null {
                return Err(Error::IsNull(format!(
                    "column \"{}\" cannot be NULL",
                    column.name
                )));
            }
        }
        Ok(())
    }
}

pub fn column_index(name: &str, columns: &[Column]) -> Result<usize> {
    columns
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| Error::Query(format!("no column \"{name}\"")))
}

/// Makes a value ready to be stored in a column.
pub fn convert(value: Value, column: &Column) -> Result<Value> {
    check_type(value.data_type(), column)?;
    let about = |e| match e {
        Error::Query(m) => Error::Query(format!("column \"{}\": {m}", column.name)),
        other => other,
    };
    value.cast(column.data_type, column.size).map_err(about)
}

/// Whether a column accepts the type without CAST.
pub fn check_type(actual: Option<DataType>, column: &Column) -> Result<()> {
    let expected = column.data_type;
    match actual {
        Some(actual) if !actual.fits_into(expected) => Err(Error::Query(format!(
            "column \"{}\" is {expected}, got {actual}",
            column.name
        ))),
        _ => Ok(()),
    }
}
