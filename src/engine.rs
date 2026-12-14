//! Runs statements against the B+Trees.
//!
//! Each table is a tree from row number to row. Each index is a tree whose keys
//! are the column's value followed by the row number; UNIQUE and PRIMARY KEY
//! are indexes that refuse a second row with the same value. The catalog is a tree
//! from the number of a table or view to its description, and the file header
//! points to it.
//!
//! Every statement is all or nothing. Outside BEGIN ... COMMIT each one is
//! saved at once; inside, a failed statement is undone and the transaction
//! goes on.

use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::ast::{
    Column, ColumnDef, Default, DefaultDef, Expr, IndexKind, NewRows, OnDelete, Query, Reference,
    SelectItem, Statement, TableChange,
};
use crate::bind::Binder;
use crate::btree::{self, Cursor};
use crate::catalog::{
    Catalog, ForeignKey, Index, StoredView, Table, check_type, column_index, convert,
};
use crate::changes::{Changes, check_references, check_unique, missing_entry};
use crate::codec::{
    NULL_KEY, Stored, decode_id, decode_row, decode_stored, encode_row, encode_table, encode_view,
    entry_key, entry_value, is_exact,
};
use crate::describe::{self, Description};
use crate::disk::{Disk, FileDisk};
use crate::error::{Error, Result};
use crate::exec::matching_ids;
use crate::expr::{Bound, NoQueries};
use crate::pager::{NONE, PageId, Pager};
use crate::parser::parse;
use crate::query;
use crate::value::{DataType, Value};

/// 16 MB of pages.
const CACHE_PAGES: usize = 4096;

/// Changes a row and, for a SERIAL column, the table's last number.
type ChangeRow<'a> = dyn FnMut(&mut Table, &mut Vec<Value>) -> Result<()> + 'a;

#[derive(Debug, PartialEq)]
pub enum Output {
    /// The input was only spaces or comments.
    Nothing,
    TableCreated,
    IndexCreated,
    ViewCreated,
    TableDropped,
    IndexDropped,
    ViewDropped,
    TableAltered,
    /// IF EXISTS or IF NOT EXISTS left nothing to do. Holds what would have
    /// been done, such as "DROP TABLE".
    Skipped(&'static str),
    Inserted(usize),
    Updated(usize),
    Deleted(usize),
    Begun,
    Committed,
    RolledBack,
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
}

/// What a statement sees while a transaction is open.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum View {
    /// Everything, including the changes of the transaction.
    Latest,
    /// Only what was there before it.
    Committed,
}

pub struct Database {
    pager: Pager,
    /// With the changes of the open transaction.
    catalog: Catalog,
    catalog_root: PageId,
    /// The catalog as it was at BEGIN, while a transaction is open.
    before_begin: Option<Catalog>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Database::with_disk(Box::new(FileDisk::open(path.as_ref())?), CACHE_PAGES)
    }

    pub fn with_disk(disk: Box<dyn Disk>, cache_pages: usize) -> Result<Database> {
        let mut pager = Pager::open(disk, cache_pages)?;
        let mut catalog = Catalog::default();
        let root = pager.catalog_root();
        let mut cursor = Cursor::seek(&mut pager, root, &[])?;
        while let Some((key, value)) = cursor.next(&mut pager)? {
            match decode_stored(decode_id(&key)?, &value)? {
                Stored::Table(name, table) => drop(catalog.tables.insert(name, Rc::new(table))),
                Stored::View(name, view) => drop(catalog.views.insert(name, Rc::new(view))),
            }
        }
        Ok(Database {
            pager,
            catalog,
            catalog_root: root,
            before_begin: None,
        })
    }

    pub fn tables(&self) -> &BTreeMap<String, Rc<Table>> {
        &self.catalog.tables
    }

    /// The table that a foreign key refers to.
    pub fn table_by_id(&self, id: u64) -> Option<(&String, &Rc<Table>)> {
        self.catalog.table_by_id(id)
    }

    pub fn views(&self) -> &BTreeMap<String, Rc<StoredView>> {
        &self.catalog.views
    }

    pub fn in_transaction(&self) -> bool {
        self.before_begin.is_some()
    }

    /// How many pages all statements so far have looked at.
    pub fn pages_read(&self) -> u64 {
        self.pager.pages_read()
    }

    /// Runs one statement.
    pub fn execute(&mut self, sql: &str) -> Result<Output> {
        match parse(sql)? {
            None => Ok(Output::Nothing),
            Some(statement) => self.run(statement),
        }
    }

    pub fn run(&mut self, statement: Statement) -> Result<Output> {
        match statement {
            Statement::CreateTable {
                name,
                if_not_exists,
                ..
            } if if_not_exists && self.catalog.tables.contains_key(&name) => {
                Ok(Output::Skipped("CREATE TABLE"))
            }
            Statement::CreateTable { name, columns, .. } => self.create_table(&name, columns),
            Statement::CreateIndex {
                name,
                if_not_exists,
                ..
            } if if_not_exists && self.catalog.find_index(&name).is_some() => {
                Ok(Output::Skipped("CREATE INDEX"))
            }
            Statement::CreateIndex {
                name,
                table,
                column,
                unique,
                ..
            } => {
                let kind = if unique {
                    IndexKind::Unique
                } else {
                    IndexKind::Plain
                };
                self.create_index(name, &table, &column, kind)
            }
            Statement::CreateView {
                name,
                if_not_exists,
                ..
            } if if_not_exists && self.catalog.views.contains_key(&name) => {
                Ok(Output::Skipped("CREATE VIEW"))
            }
            Statement::CreateView {
                name, columns, sql, ..
            } => self.create_view(name, columns, sql),
            Statement::DropView { name, if_exists } => {
                if if_exists && !self.catalog.views.contains_key(&name) {
                    return Ok(Output::Skipped("DROP VIEW"));
                }
                self.drop_view(&name)
            }
            Statement::DropTable { name, if_exists } => {
                if if_exists && !self.catalog.tables.contains_key(&name) {
                    return Ok(Output::Skipped("DROP TABLE"));
                }
                self.drop_table(&name)
            }
            Statement::DropIndex { name, if_exists } => match self.catalog.find_index(&name) {
                Some((table, i)) => self.drop_index(&table, i),
                None if if_exists => Ok(Output::Skipped("DROP INDEX")),
                None => Err(Error::Query(format!("no index \"{name}\""))),
            },
            Statement::AlterTable { table, change } => self.alter_table(&table, change),
            Statement::Insert {
                table,
                columns,
                rows,
                returning,
            } => self.insert(&table, columns, rows, returning),
            Statement::Update {
                table,
                changes,
                filter,
            } => self.update(&table, changes, filter),
            Statement::Delete { table, filter } => self.delete(&table, filter),
            Statement::Begin => self.begin(),
            Statement::Commit => self.commit(),
            Statement::Rollback => self.rollback(),
            Statement::Select(query) => self.select(&query, false, View::Latest),
            Statement::Explain(query) => self.select(&query, true, View::Latest),
        }
    }

    /// Runs a query for someone outside the open transaction: they see the
    /// data as of the last commit. The old pages stay until the next commit,
    /// so this needs no waiting and no copying.
    pub fn run_outside(&mut self, statement: Statement) -> Result<Output> {
        match statement {
            Statement::Select(query) => self.select(&query, false, View::Committed),
            Statement::Explain(query) => self.select(&query, true, View::Committed),
            _ => Err(Error::Busy),
        }
    }

    /// Tells which parameters a statement needs and which columns it returns.
    /// `declared` holds the parameter types that are known already.
    pub fn describe(
        &self,
        statement: &Statement,
        declared: &[Option<DataType>],
        view: View,
    ) -> Result<Description> {
        describe::describe(self.visible(view), statement, declared)
    }

    fn visible(&self, view: View) -> &Catalog {
        match (&self.before_begin, view) {
            (Some(catalog), View::Committed) => catalog,
            _ => &self.catalog,
        }
    }

    /// Set this to true from any thread to stop the running statement. It must
    /// be set back to false before the next one.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.pager.cancel_flag()
    }

    fn create_table(&mut self, name: &str, definitions: Vec<ColumnDef>) -> Result<Output> {
        self.catalog.check_is_new(name)?;
        reject_duplicates(definitions.iter().map(|c| c.name.as_str()))?;
        let mut table = Table {
            id: self.catalog.next_id(),
            columns: Vec::new(),
            indexes: Vec::new(),
            foreign_keys: Vec::new(),
            root: NONE,
            next_row: 1,
            last_serial: 0,
        };
        let mut references = Vec::new();
        for (i, mut definition) in definitions.into_iter().enumerate() {
            references.extend(definition.references.take().map(|r| (i, r)));
            self.add_column(name, &mut table, definition)?;
        }
        // Only now, because a table may refer to its own later columns.
        for (column, reference) in references {
            self.add_foreign_key(name, &mut table, column, &reference)?;
        }
        self.change(name, table, |_, _| Ok(()))?;
        Ok(Output::TableCreated)
    }

    fn add_foreign_key(
        &self,
        name: &str,
        table: &mut Table,
        column: usize,
        reference: &Reference,
    ) -> Result<()> {
        let parent = if reference.table == name {
            &*table
        } else {
            self.catalog.table(&reference.table)?
        };
        let parent_column = match &reference.column {
            Some(column) => column_index(column, &parent.columns)?,
            None => {
                let mut indexes = parent.indexes.iter();
                let primary = indexes.find(|i| i.kind == IndexKind::Primary);
                let primary = primary.ok_or_else(|| {
                    Error::Query(format!(
                        "\"{}\" has no PRIMARY KEY; name the column to refer to",
                        reference.table
                    ))
                })?;
                primary.column
            }
        };
        let (own, other) = (&table.columns[column], &parent.columns[parent_column]);
        if parent.unique_index(parent_column).is_none() {
            return Err(Error::Query(format!(
                "column \"{}\" of \"{}\" must be PRIMARY KEY or UNIQUE to be referred to",
                other.name, reference.table
            )));
        }
        if own.data_type != other.data_type {
            return Err(Error::Query(format!(
                "column \"{}\" is {}, but it refers to {}",
                own.name, own.data_type, other.data_type
            )));
        }
        if reference.on_delete == OnDelete::SetNull && own.not_null {
            return Err(Error::Query(format!(
                "ON DELETE SET NULL: column \"{}\" cannot be NULL",
                own.name
            )));
        }
        let parent = parent.id;
        table.foreign_keys.push(ForeignKey {
            column,
            parent,
            parent_column,
            on_delete: reference.on_delete,
        });
        Ok(())
    }

    fn create_view(
        &mut self,
        name: String,
        columns: Option<Vec<String>>,
        sql: String,
    ) -> Result<Output> {
        self.catalog.check_is_new(&name)?;
        let id = self.catalog.next_id();
        let view = StoredView { id, columns, sql };
        // Binding finds mistakes now and not at the first use.
        let mut catalog = self.catalog.clone();
        catalog.views.insert(name.clone(), Rc::new(view.clone()));
        Binder::new(&catalog).view(&name)?;
        self.save(|pager, root| {
            let description = encode_view(&name, &view);
            btree::insert(pager, root, &id.to_be_bytes(), &description)
        })?;
        self.catalog = catalog;
        Ok(Output::ViewCreated)
    }

    fn drop_view(&mut self, name: &str) -> Result<Output> {
        let Some(view) = self.catalog.views.get(name) else {
            self.catalog.table(name)?;
            return Err(Error::Query(format!("\"{name}\" is a table, not a view")));
        };
        let id = view.id;
        self.save(|pager, root| btree::delete(pager, root, &id.to_be_bytes()))?;
        self.catalog.views.remove(name);
        Ok(Output::ViewDropped)
    }

    /// Adds a column to the description of a table, and an empty index if its
    /// values must be unique.
    fn add_column(&self, name: &str, table: &mut Table, definition: ColumnDef) -> Result<()> {
        let mut column = Column {
            name: definition.name,
            data_type: definition.data_type,
            size: definition.size,
            not_null: definition.not_null,
            default: Default::Value(Value::Null),
            serial: definition.serial,
        };
        match definition.default {
            None => {}
            Some(DefaultDef::Now) => {
                check_type(Some(DataType::Timestamp), &column)?;
                column.default = Default::Now;
            }
            Some(DefaultDef::Expr(default)) => {
                let (value, _) = Binder::new(&Catalog::default()).bind(&default)?;
                let value = value.eval(&[], &mut NoQueries)?;
                column.default = Default::Value(convert(value, &column)?);
            }
        }
        if column.serial && table.columns.iter().any(|c| c.serial) {
            return Err(Error::Query("a table can have one SERIAL column".into()));
        }
        let base = match definition.key {
            IndexKind::Plain => None,
            IndexKind::Unique => Some(format!("{name}_{}_key", column.name)),
            IndexKind::Primary => Some(format!("{name}_pkey")),
        };
        if let Some(base) = base {
            let is_primary = |i: &Index| i.kind == IndexKind::Primary;
            if definition.key == IndexKind::Primary && table.indexes.iter().any(is_primary) {
                return Err(Error::Query("a table can have one PRIMARY KEY".into()));
            }
            // Add a number if the name is taken.
            let mut names = std::iter::once(base.clone())
                .chain((1..).map(|n| format!("{base}{n}")))
                .filter(|name| self.catalog.find_index(name).is_none());
            table.indexes.push(Index {
                name: names.next().unwrap_or(base), // the names never end
                column: table.columns.len(),
                kind: definition.key,
                root: NONE,
            });
        }
        table.columns.push(column);
        Ok(())
    }

    fn create_index(
        &mut self,
        name: String,
        table_name: &str,
        column: &str,
        kind: IndexKind,
    ) -> Result<Output> {
        if self.catalog.find_index(&name).is_some() {
            return Err(Error::Query(format!("index \"{name}\" already exists")));
        }
        let table = self.copy_of(table_name)?;
        let column = column_index(column, &table.columns)?;
        self.change(table_name, table, |pager, table| {
            table.indexes.push(Index {
                name,
                column,
                kind,
                root: NONE,
            });
            fill_index(pager, table_name, table, table.indexes.len() - 1)
        })?;
        Ok(Output::IndexCreated)
    }

    fn drop_table(&mut self, name: &str) -> Result<Output> {
        let table = self.copy_of(name)?;
        let references = self.catalog.references_to(table.id);
        if let Some((child, _)) = references.iter().find(|(child, _)| child != name) {
            return Err(Error::ForeignKey(format!(
                "\"{child}\" has a foreign key that refers to \"{name}\""
            )));
        }
        self.save(|pager, catalog| {
            for index in &table.indexes {
                btree::clear(pager, index.root)?;
            }
            btree::clear(pager, table.root)?;
            btree::delete(pager, catalog, &table.id.to_be_bytes())
        })?;
        self.catalog.tables.remove(name);
        Ok(Output::TableDropped)
    }

    fn drop_index(&mut self, table_name: &str, i: usize) -> Result<Output> {
        let table = self.copy_of(table_name)?;
        let index = &table.indexes[i];
        if index.kind == IndexKind::Primary {
            return Err(Error::Query(format!(
                "index \"{}\" belongs to the PRIMARY KEY of \"{table_name}\"",
                index.name
            )));
        }
        if index.kind == IndexKind::Unique {
            let mut others = table.indexes.iter().enumerate();
            let has_other = others.any(|(other, x)| {
                other != i && x.column == index.column && x.kind != IndexKind::Plain
            });
            if !has_other {
                self.check_not_referred(table_name, &table, index.column)?;
            }
        }
        self.change(table_name, table, |pager, table| {
            btree::clear(pager, table.indexes.remove(i).root)
        })?;
        Ok(Output::IndexDropped)
    }

    /// Fails if a foreign key refers to the column.
    fn check_not_referred(&self, name: &str, table: &Table, column: usize) -> Result<()> {
        for (child, i) in self.catalog.references_to(table.id) {
            let key = self.catalog.table(&child)?.foreign_keys[i];
            if key.parent_column == column && (child != name || key.column != column) {
                return Err(Error::ForeignKey(format!(
                    "\"{child}\" has a foreign key that refers to \"{name}\".\"{}\"",
                    table.columns[column].name
                )));
            }
        }
        Ok(())
    }

    fn alter_table(&mut self, name: &str, change: TableChange) -> Result<Output> {
        let mut table = self.copy_of(name)?;
        let check_is_new = |table: &Table, column: &str| {
            if table.columns.iter().any(|c| c.name == *column) {
                return Err(Error::Query(format!("column \"{column}\" already exists")));
            }
            Ok(())
        };
        match change {
            TableChange::AddColumn(mut definition) => {
                check_is_new(&table, &definition.name)?;
                let indexes = table.indexes.len();
                let reference = definition.references.take();
                self.add_column(name, &mut table, definition)?;
                if let Some(reference) = &reference {
                    let column = table.columns.len() - 1;
                    self.add_foreign_key(name, &mut table, column, reference)?;
                    if table.columns[column].default != Default::Value(Value::Null)
                        || table.columns[column].serial
                    {
                        return Err(Error::Query(
                            "a new column with REFERENCES must start as NULL".into(),
                        ));
                    }
                }
                self.change(name, table, |pager, table| {
                    let i = table.columns.len() - 1;
                    rewrite_rows(pager, table, i, &mut |table, row| {
                        row.push(table.value_or_default(i, None)?);
                        table.check_not_null(row)
                    })?;
                    (indexes..table.indexes.len())
                        .try_for_each(|new| fill_index(pager, name, table, new))
                })?;
            }
            TableChange::DropColumn(column) => {
                let i = column_index(&column, &table.columns)?;
                if table.columns.len() == 1 {
                    return Err(Error::Query(
                        "this is the only column; drop the table instead".into(),
                    ));
                }
                self.check_not_referred(name, &table, i)?;
                // The columns behind it move, also for those who refer to them.
                let mut others = Vec::new();
                let references = self.catalog.references_to(table.id);
                for (child, _) in references.iter().filter(|(child, _)| child != name) {
                    if !others.iter().any(|(known, _)| known == child) {
                        others.push((child.clone(), self.copy_of(child)?));
                    }
                }
                table.foreign_keys.retain(|key| key.column != i);
                for key in &mut table.foreign_keys {
                    key.column -= usize::from(key.column > i);
                }
                let id = table.id;
                let all = others
                    .iter_mut()
                    .map(|(_, other)| other)
                    .chain([&mut table]);
                for key in all.flat_map(|table| &mut table.foreign_keys) {
                    key.parent_column -= usize::from(key.parent == id && key.parent_column > i);
                }
                self.change_all(name, table, others, |pager, table| {
                    for index in table.indexes.extract_if(.., |index| index.column == i) {
                        btree::clear(pager, index.root)?;
                    }
                    for index in &mut table.indexes {
                        index.column -= usize::from(index.column > i);
                    }
                    let width = table.columns.len();
                    if table.columns.remove(i).serial {
                        table.last_serial = 0;
                    }
                    rewrite_rows(pager, table, width, &mut |_, row| {
                        row.remove(i);
                        Ok(())
                    })
                })?;
            }
            TableChange::RenameColumn { from, to } => {
                let i = column_index(&from, &table.columns)?;
                check_is_new(&table, &to)?;
                table.columns[i].name = to;
                self.change(name, table, |_, _| Ok(()))?;
            }
            TableChange::RenameTable(new_name) => {
                self.catalog.check_is_new(&new_name)?;
                self.change(&new_name, table, |_, _| Ok(()))?;
                self.catalog.tables.remove(name);
            }
        }
        Ok(Output::TableAltered)
    }

    fn insert(
        &mut self,
        table_name: &str,
        names: Option<Vec<String>>,
        rows: NewRows,
        returning: Option<Vec<SelectItem>>,
    ) -> Result<Output> {
        let table = self.catalog.table(table_name)?.clone();
        let columns = &table.columns;

        // targets[i] is the table column that receives the i-th value.
        let targets: Vec<usize> = match &names {
            None => (0..columns.len()).collect(),
            Some(names) => {
                reject_duplicates(names.iter().map(String::as_str))?;
                let targets = names.iter().map(|n| column_index(n, columns));
                targets.collect::<Result<_>>()?
            }
        };
        let check_count = |count| {
            if count == targets.len() {
                return Ok(());
            }
            let expected = targets.len();
            Err(Error::Query(format!(
                "expected {expected} values, got {count}"
            )))
        };
        let mut binder = Binder::new(&self.catalog);
        let source = match rows {
            NewRows::Values(rows) => {
                let mut bound = Vec::new();
                for row in rows {
                    check_count(row.len())?;
                    let row = row.into_iter().map(|value| match value {
                        None => Ok(None), // DEFAULT
                        Some(Expr::Literal(value)) => Ok(Some(Bound::Literal(value))),
                        Some(expr) => binder.bind(&expr).map(|(expr, _)| Some(expr)),
                    });
                    bound.push(row.collect::<Result<Vec<_>>>()?);
                }
                RowSource::Values(bound)
            }
            NewRows::Query(query) => {
                let query = binder.bind_query(&query)?;
                check_count(query.columns.len())?;
                for ((_, data_type), i) in query.columns.iter().zip(&targets) {
                    check_type(*data_type, &columns[*i])?;
                }
                RowSource::Query(query)
            }
        };
        binder.use_table(table_name, &table);
        let returning = match &returning {
            None => None,
            Some(items) => Some(binder.output(items)?),
        };

        let mut count = 0;
        let mut returned = Vec::new();
        self.write(|pager, changes| {
            let mut add = |pager: &mut Pager, values: &mut dyn Iterator<Item = Option<Value>>| {
                let mut given = vec![None; columns.len()];
                for (value, i) in values.zip(&targets) {
                    given[*i] = value.map(|v| convert(v, &columns[*i])).transpose()?;
                }
                let row = changes.insert(pager, table_name, given)?;
                count += 1;
                if let Some((_, output)) = &returning {
                    let values = output.iter().map(|expr| expr.eval(&row, pager));
                    returned.push(values.collect::<Result<Vec<_>>>()?);
                }
                Ok::<_, Error>(())
            };
            match source {
                RowSource::Values(rows) => {
                    for row in rows {
                        let mut values = Vec::new();
                        for expr in row {
                            values.push(match expr {
                                None => None,
                                Some(Bound::Literal(value)) => Some(value),
                                Some(expr) => Some(expr.eval(&[], pager)?),
                            });
                        }
                        add(pager, &mut values.into_iter())?;
                    }
                    Ok(())
                }
                // The query sees the table as it was before the statement.
                RowSource::Query(query) => {
                    query::run(pager, &query, &[], usize::MAX, &mut |pager, row| {
                        add(pager, &mut row.into_iter().map(Some))?;
                        Ok(ControlFlow::Continue(()))
                    })
                }
            }
        })?;
        Ok(match returning {
            None => Output::Inserted(count),
            Some((columns, _)) => Output::Rows {
                columns: columns.into_iter().map(|(name, _)| name).collect(),
                rows: returned,
            },
        })
    }

    fn update(
        &mut self,
        table_name: &str,
        changes: Vec<(String, Expr)>,
        filter: Option<Expr>,
    ) -> Result<Output> {
        let table = self.catalog.table(table_name)?.clone();
        let filter = self.bind_filter(filter, table_name, &table)?;
        reject_duplicates(changes.iter().map(|(name, _)| name.as_str()))?;
        let mut binder = Binder::new(&self.catalog);
        binder.use_table(table_name, &table);
        let mut new_values = Vec::new();
        for (name, expr) in &changes {
            let i = column_index(name, &table.columns)?;
            let (expr, data_type) = binder.bind(expr)?;
            check_type(data_type, &table.columns[i])?;
            new_values.push((i, expr));
        }

        let mut count = 0;
        self.write(|pager, changes| {
            // Find all rows first. Changing them during the search could move a
            // row ahead of the search and change it twice.
            let ids = matching_ids(pager, &table, &filter)?;
            count = ids.len();
            for id in ids {
                let old = changes.row(pager, table_name, id)?;
                let values = new_values.iter();
                let values = values.map(|(i, expr)| Ok((*i, expr.eval(&old, pager)?)));
                let values = values.collect::<Result<_>>()?;
                changes.update(pager, table_name, id, &old, values)?;
            }
            Ok(())
        })?;
        Ok(Output::Updated(count))
    }

    fn delete(&mut self, table_name: &str, filter: Option<Expr>) -> Result<Output> {
        let table = self.catalog.table(table_name)?.clone();
        let filter = self.bind_filter(filter, table_name, &table)?;
        let mut count = 0;
        self.write(|pager, changes| {
            let ids = matching_ids(pager, &table, &filter)?;
            count = ids.len();
            changes.delete(pager, table_name, ids)
        })?;
        Ok(Output::Deleted(count))
    }

    /// For UPDATE and DELETE, which work on one table. An empty list accepts all.
    fn bind_filter(&self, filter: Option<Expr>, name: &str, table: &Table) -> Result<Vec<Bound>> {
        let Some(filter) = filter else {
            return Ok(Vec::new());
        };
        let mut binder = Binder::new(&self.catalog);
        binder.use_table(name, table);
        Ok(binder.bind_bool(&filter)?.into_parts())
    }

    fn select(&mut self, query: &Query, explain: bool, view: View) -> Result<Output> {
        let query = Binder::new(self.visible(view)).bind_query(query)?;
        if explain {
            let lines = query::explain(&mut self.pager, &query)?;
            return Ok(Output::Rows {
                columns: vec!["plan".into()],
                rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
            });
        }
        let mut rows = Vec::new();
        query::run(&mut self.pager, &query, &[], usize::MAX, &mut |_, row| {
            rows.push(row);
            Ok(ControlFlow::Continue(()))
        })?;
        let columns = query.columns.iter().map(|(name, _)| name.clone());
        Ok(Output::Rows {
            columns: columns.collect(),
            rows,
        })
    }

    /// Checks that every page can be read and that the indexes agree with
    /// their tables.
    pub fn check(&mut self) -> Result<()> {
        let pager = &mut self.pager;
        for table in self.catalog.tables.values() {
            check_references(pager, &self.catalog, table)?;
            let mut rows = 0_u64;
            let mut cursor = Cursor::seek(pager, table.root, &[])?;
            while let Some((id, row)) = cursor.next(pager)? {
                rows += 1;
                let row = decode_row(&row, table.columns.len())?;
                for index in &table.indexes {
                    let key = entry_key(&row[index.column], decode_id(&id)?);
                    if btree::get(pager, index.root, &key)?.is_none() {
                        return Err(missing_entry(index));
                    }
                }
            }
            for index in &table.indexes {
                let mut entries = 0;
                let mut last = Vec::new();
                let mut cursor = Cursor::seek(pager, index.root, &[])?;
                while let Some((key, _)) = cursor.next(pager)? {
                    entries += 1;
                    let value = entry_value(&key);
                    if index.kind != IndexKind::Plain
                        && value == last
                        && value != NULL_KEY
                        && is_exact(value)
                    {
                        return Err(Error::Corrupt(format!(
                            "index \"{}\" has a value twice",
                            index.name
                        )));
                    }
                    last = value.to_vec();
                }
                if entries != rows {
                    return Err(Error::Corrupt(format!(
                        "index \"{}\" has {entries} entries for {rows} rows",
                        index.name
                    )));
                }
            }
        }
        Ok(())
    }

    // ---- transactions ----

    fn begin(&mut self) -> Result<Output> {
        if self.in_transaction() {
            return Err(Error::Query("a transaction is already open".into()));
        }
        self.before_begin = Some(self.catalog.clone());
        Ok(Output::Begun)
    }

    fn commit(&mut self) -> Result<Output> {
        let before = self.end_transaction()?;
        // Any change moves the catalog's root, so the same root means no change.
        if self.catalog_root != self.pager.catalog_root()
            && let Err(e) = self.pager.commit(self.catalog_root)
        {
            self.restore(before);
            return Err(e);
        }
        Ok(Output::Committed)
    }

    fn rollback(&mut self) -> Result<Output> {
        let before = self.end_transaction()?;
        self.restore(before);
        Ok(Output::RolledBack)
    }

    fn end_transaction(&mut self) -> Result<Catalog> {
        self.before_begin
            .take()
            .ok_or_else(|| Error::Query("no transaction is open".into()))
    }

    fn restore(&mut self, catalog: Catalog) {
        self.pager.rollback();
        self.catalog_root = self.pager.catalog_root();
        self.catalog = catalog;
    }

    /// A table to be changed and then given to `change`.
    fn copy_of(&self, name: &str) -> Result<Table> {
        Ok(self.catalog.table(name)?.as_ref().clone())
    }

    /// Runs `work` on a copy of a table and stores the result under `name`,
    /// or changes nothing at all if any step fails.
    fn change(
        &mut self,
        name: &str,
        table: Table,
        work: impl FnOnce(&mut Pager, &mut Table) -> Result<()>,
    ) -> Result<()> {
        self.change_all(name, table, Vec::new(), work)
    }

    /// The same when the descriptions of other tables change too.
    fn change_all(
        &mut self,
        name: &str,
        mut table: Table,
        others: Vec<(String, Table)>,
        work: impl FnOnce(&mut Pager, &mut Table) -> Result<()>,
    ) -> Result<()> {
        self.save(|pager, catalog| {
            work(pager, &mut table)?;
            for (name, other) in &others {
                store_table(pager, catalog, name, other)?;
            }
            store_table(pager, catalog, name, &table)
        })?;
        for (name, table) in others.into_iter().chain([(name.to_string(), table)]) {
            self.catalog.tables.insert(name, Rc::new(table));
        }
        Ok(())
    }

    /// Runs `work`, which changes rows, and checks the rules afterwards. Keeps
    /// all changes or none.
    fn write(&mut self, work: impl FnOnce(&mut Pager, &mut Changes) -> Result<()>) -> Result<()> {
        // Taken out for a moment, so that `save` can change the rest.
        let catalog = std::mem::take(&mut self.catalog);
        let mut changes = Changes::new(&catalog);
        let saved = self.save(|pager, root| {
            work(pager, &mut changes)?;
            changes.finish(pager)?;
            for (name, table) in &changes.tables {
                store_table(pager, root, name, table)?;
            }
            Ok(())
        });
        let changed = changes.tables;
        self.catalog = catalog;
        saved?;
        for (name, table) in changed {
            self.catalog.tables.insert(name, Rc::new(table));
        }
        Ok(())
    }

    /// Runs `work` on the pages and the root of the catalog. Keeps all that it
    /// did, or nothing if it fails.
    fn save<T>(&mut self, work: impl FnOnce(&mut Pager, &mut PageId) -> Result<T>) -> Result<T> {
        let pager = &mut self.pager;
        let mut catalog = self.catalog_root;
        let done = work(pager, &mut catalog).inspect_err(|_| pager.undo_statement())?;
        if self.before_begin.is_some() {
            pager.finish_statement();
        } else if let Err(e) = pager.commit(catalog) {
            pager.rollback();
            return Err(e);
        }
        self.catalog_root = catalog;
        Ok(done)
    }
}

/// The new rows of an INSERT, ready to be worked out.
enum RowSource {
    /// `None` stands for DEFAULT.
    Values(Vec<Vec<Option<Bound>>>),
    Query(Rc<query::Query>),
}

fn store_table(pager: &mut Pager, root: &mut PageId, name: &str, table: &Table) -> Result<()> {
    let description = encode_table(name, table);
    btree::insert(pager, root, &table.id.to_be_bytes(), &description)
}

/// Replaces every row, which so far has `width` columns.
fn rewrite_rows(
    pager: &mut Pager,
    table: &mut Table,
    width: usize,
    change: &mut ChangeRow,
) -> Result<()> {
    // The old tree stays as it is while the new one grows.
    let old_root = std::mem::replace(&mut table.root, NONE);
    let mut cursor = Cursor::seek(pager, old_root, &[])?;
    while let Some((id, row)) = cursor.next(pager)? {
        let mut row = decode_row(&row, width)?;
        change(table, &mut row)?;
        btree::insert(pager, &mut table.root, &id, &encode_row(&row))?;
    }
    btree::clear(pager, old_root)
}

/// Adds all rows to index `i`, which is empty.
fn fill_index(pager: &mut Pager, name: &str, table: &mut Table, i: usize) -> Result<()> {
    let column = table.indexes[i].column;
    let mut cursor = Cursor::seek(pager, table.root, &[])?;
    while let Some((id, row)) = cursor.next(pager)? {
        let row = decode_row(&row, table.columns.len())?;
        let id = decode_id(&id)?;
        let key = entry_key(&row[column], id);
        btree::insert(pager, &mut table.indexes[i].root, &key, &[])?;
        check_unique(pager, name, table, &table.indexes[i], &row[column], id)?;
    }
    Ok(())
}

fn reject_duplicates<'a>(names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(Error::Query(format!("column \"{name}\" is listed twice")));
        }
    }
    Ok(())
}
