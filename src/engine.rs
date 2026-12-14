//! Runs statements against the B+Trees.
//!
//! Each table is a tree from row number to row. Each index is a tree whose keys
//! are the column's value followed by the row number. The catalog is a tree
//! from table number to the table's description, and the file header points to it.
//!
//! Every statement is all or nothing. Outside BEGIN ... COMMIT each one is
//! saved at once; inside, a failed statement is undone and the transaction
//! goes on.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::ast::{Column, Expr, Select, Statement, TableName};
use crate::btree::{self, Cursor};
use crate::codec::{decode_id, decode_row, decode_table, encode_row, encode_table, entry_key};
use crate::describe::{self, Description, find_alias, output_name};
use crate::disk::{Disk, FileDisk};
use crate::error::{Error, Result};
use crate::exec::{self, matching_ids, read_row};
use crate::expr::{Binder, Bound, ScopeTable, bind, bind_bool, column_index};
use crate::group::{Grouping, Groups};
use crate::pager::{NONE, PageId, Pager};
use crate::parser::parse;
use crate::plan::{self, Condition, MAX_TABLES, Source};
use crate::value::{DataType, Value};

/// 16 MB of pages.
const CACHE_PAGES: usize = 4096;

#[derive(Debug, Clone)]
pub struct Table {
    pub(crate) id: u64,
    pub columns: Vec<Column>,
    pub indexes: Vec<Index>,
    pub(crate) root: PageId,
    pub(crate) next_row: u64,
}

#[derive(Debug, Clone)]
pub struct Index {
    pub name: String,
    /// Position of the indexed column in the table.
    pub column: usize,
    pub(crate) root: PageId,
}

#[derive(Debug, PartialEq)]
pub enum Output {
    /// The input was only spaces or comments.
    Nothing,
    TableCreated,
    IndexCreated,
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
    /// The whole catalog, with the changes of the open transaction.
    tables: BTreeMap<String, Table>,
    catalog_root: PageId,
    /// The tables as they were at BEGIN, while a transaction is open.
    before_begin: Option<BTreeMap<String, Table>>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Database::with_disk(Box::new(FileDisk::open(path.as_ref())?), CACHE_PAGES)
    }

    pub fn with_disk(disk: Box<dyn Disk>, cache_pages: usize) -> Result<Database> {
        let mut pager = Pager::open(disk, cache_pages)?;
        let mut tables = BTreeMap::new();
        let root = pager.catalog_root();
        let mut cursor = Cursor::seek(&mut pager, root, &[])?;
        while let Some((key, value)) = cursor.next(&mut pager)? {
            let (name, table) = decode_table(decode_id(&key)?, &value)?;
            tables.insert(name, table);
        }
        Ok(Database {
            pager,
            tables,
            catalog_root: root,
            before_begin: None,
        })
    }

    pub fn tables(&self) -> &BTreeMap<String, Table> {
        &self.tables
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
            Statement::CreateTable { name, columns } => self.create_table(name, columns),
            Statement::CreateIndex {
                name,
                table,
                column,
            } => self.create_index(name, &table, &column),
            Statement::Insert {
                table,
                columns,
                rows,
            } => self.insert(&table, columns, rows),
            Statement::Update {
                table,
                changes,
                filter,
            } => self.update(&table, changes, filter),
            Statement::Delete { table, filter } => self.delete(&table, filter),
            Statement::Begin => self.begin(),
            Statement::Commit => self.commit(),
            Statement::Rollback => self.rollback(),
            Statement::Select(select) => self.select(select, false, View::Latest),
            Statement::Explain(select) => self.select(select, true, View::Latest),
        }
    }

    /// Runs a query for someone outside the open transaction: they see the
    /// data as of the last commit. The old pages stay until the next commit,
    /// so this needs no waiting and no copying.
    pub fn run_outside(&mut self, statement: Statement) -> Result<Output> {
        match statement {
            Statement::Select(select) => self.select(select, false, View::Committed),
            Statement::Explain(select) => self.select(select, true, View::Committed),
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
        describe::describe(self.visible_tables(view), statement, declared)
    }

    fn visible_tables(&self, view: View) -> &BTreeMap<String, Table> {
        match (&self.before_begin, view) {
            (Some(tables), View::Committed) => tables,
            _ => &self.tables,
        }
    }

    /// Set this to true from any thread to stop the running statement. It must
    /// be set back to false before the next one.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.pager.cancel_flag()
    }

    fn create_table(&mut self, name: String, columns: Vec<Column>) -> Result<Output> {
        if self.tables.contains_key(&name) {
            return Err(Error::Query(format!("table \"{name}\" already exists")));
        }
        reject_duplicates(columns.iter().map(|c| c.name.as_str()))?;
        let last_id = self.tables.values().map(|t| t.id).max().unwrap_or(0);
        let table = Table {
            id: last_id + 1,
            columns,
            indexes: Vec::new(),
            root: NONE,
            next_row: 1,
        };
        self.change(&name, table, |_, _| Ok(()))?;
        Ok(Output::TableCreated)
    }

    fn create_index(&mut self, name: String, table_name: &str, column: &str) -> Result<Output> {
        let mut all_indexes = self.tables.values().flat_map(|t| &t.indexes);
        if all_indexes.any(|i| i.name == name) {
            return Err(Error::Query(format!("index \"{name}\" already exists")));
        }
        let table = self.table(table_name)?.clone();
        let column = column_index(column, &table.columns)?;
        self.change(table_name, table, |pager, table| {
            let mut root = NONE;
            let mut cursor = Cursor::seek(pager, table.root, &[])?;
            while let Some((id, row)) = cursor.next(pager)? {
                let row = decode_row(&row, table.columns.len())?;
                let key = entry_key(&row[column], decode_id(&id)?);
                btree::insert(pager, &mut root, &key, &[])?;
            }
            table.indexes.push(Index { name, column, root });
            Ok(())
        })?;
        Ok(Output::IndexCreated)
    }

    fn insert(
        &mut self,
        table_name: &str,
        names: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
    ) -> Result<Output> {
        let table = self.table(table_name)?.clone();

        // targets[i] is the table column that receives the i-th value.
        let targets: Vec<usize> = match &names {
            None => (0..table.columns.len()).collect(),
            Some(names) => {
                reject_duplicates(names.iter().map(String::as_str))?;
                names
                    .iter()
                    .map(|n| column_index(n, &table.columns))
                    .collect::<Result<_>>()?
            }
        };

        let count = rows.len();
        self.change(table_name, table, |pager, table| {
            for values in rows {
                let row = build_row(values, &targets, &table.columns)?;
                let id = table.next_row;
                table.next_row += 1;
                btree::insert(pager, &mut table.root, &id.to_be_bytes(), &encode_row(&row))?;
                for index in &mut table.indexes {
                    let key = entry_key(&row[index.column], id);
                    btree::insert(pager, &mut index.root, &key, &[])?;
                }
            }
            Ok(())
        })?;
        Ok(Output::Inserted(count))
    }

    fn update(
        &mut self,
        table_name: &str,
        changes: Vec<(String, Expr)>,
        filter: Option<Expr>,
    ) -> Result<Output> {
        let table = self.table(table_name)?.clone();
        let filter = bind_filter(filter, table_name, &table)?;
        reject_duplicates(changes.iter().map(|(name, _)| name.as_str()))?;
        let mut new_values = Vec::new();
        for (name, expr) in &changes {
            let i = column_index(name, &table.columns)?;
            let (expr, data_type) = bind(expr, &scope_of(table_name, &table))?;
            check_type(data_type, &table.columns[i])?;
            new_values.push((i, expr));
        }

        let mut count = 0;
        self.change(table_name, table, |pager, table| {
            // Find all rows first. Changing them during the search could move a
            // row ahead of the search and change it twice.
            let ids = matching_ids(pager, table, &filter)?;
            count = ids.len();
            for id in ids {
                let old = read_row(pager, table, id)?;
                let mut new = old.clone();
                for (i, expr) in &new_values {
                    new[*i] = convert(expr.eval(&old)?, &table.columns[*i])?;
                }
                check_not_null(&new, &table.columns)?;
                btree::insert(pager, &mut table.root, &id.to_be_bytes(), &encode_row(&new))?;
                for index in &mut table.indexes {
                    let old_key = entry_key(&old[index.column], id);
                    let new_key = entry_key(&new[index.column], id);
                    if old_key != new_key {
                        delete_entry(pager, index, &old_key)?;
                        btree::insert(pager, &mut index.root, &new_key, &[])?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(Output::Updated(count))
    }

    fn delete(&mut self, table_name: &str, filter: Option<Expr>) -> Result<Output> {
        let table = self.table(table_name)?.clone();
        let filter = bind_filter(filter, table_name, &table)?;
        let mut count = 0;
        self.change(table_name, table, |pager, table| {
            let ids = matching_ids(pager, table, &filter)?;
            count = ids.len();
            for id in ids {
                let row = read_row(pager, table, id)?;
                btree::delete(pager, &mut table.root, &id.to_be_bytes())?;
                for index in &mut table.indexes {
                    let key = entry_key(&row[index.column], id);
                    delete_entry(pager, index, &key)?;
                }
            }
            Ok(())
        })?;
        Ok(Output::Deleted(count))
    }

    fn select(&mut self, select: Select, explain: bool, view: View) -> Result<Output> {
        // Not `visible_tables`: the pager must stay free to be changed.
        let tables = match (&self.before_begin, view) {
            (Some(tables), View::Committed) => tables,
            _ => &self.tables,
        };
        let sources = find_sources(tables, &select)?;
        let scope = scope_of_sources(&sources);
        let limit = row_count(select.limit.as_ref())?;
        let offset = row_count(select.offset.as_ref())?.unwrap_or(0);

        // The long row holds the columns of all tables; see `ScopeTable`.
        let all_columns: Vec<&Column> = scope.iter().flat_map(|t| t.columns).collect();
        let mut left_on = vec![None; sources.len().min(1)];
        let mut conditions = Vec::new();
        for (i, join) in select.joins.iter().enumerate() {
            // ON sees only the tables up to its own.
            let on = Condition::list(bind_bool(&join.on, &scope[..i + 2])?, &sources);
            if join.left {
                left_on.push(Some(on));
            } else {
                left_on.push(None);
                conditions.extend(on);
            }
        }
        if let Some(filter) = &select.filter {
            conditions.extend(Condition::list(bind_bool(filter, &scope)?, &sources));
        }

        let mut keys = Vec::new();
        for expr in &select.group_by {
            keys.push(not_fixed(bind(expr, &scope)?.0, "GROUP BY")?);
        }

        // From here on aggregates are allowed.
        let mut binder = Binder {
            scope: &scope,
            aggregates: Some(Vec::new()),
        };
        let mut names = Vec::new();
        let mut output = Vec::new();
        match &select.columns {
            None => {
                names.extend(all_columns.iter().map(|c| c.name.clone()));
                output.extend((0..all_columns.len()).map(Bound::Column));
            }
            Some(items) => {
                for item in items {
                    names.push(output_name(item));
                    output.push(binder.bind(&item.expr)?.0);
                }
            }
        }
        let mut having = match &select.having {
            Some(having) => Some(binder.bind_bool(having)?),
            None => None,
        };
        let mut order = Vec::new();
        for item in &select.order_by {
            let expr = find_alias(&item.expr, &select).unwrap_or(&item.expr);
            let expr = not_fixed(binder.bind(expr)?.0, "ORDER BY")?;
            order.push((expr, item.descending));
        }

        let grouping = Grouping {
            keys,
            aggregates: binder.aggregates.unwrap_or_default(),
            columns: &all_columns,
        };
        let is_grouped =
            !grouping.keys.is_empty() || !grouping.aggregates.is_empty() || having.is_some();
        if is_grouped {
            let order = order.iter_mut().map(|(expr, _)| expr);
            for expr in output.iter_mut().chain(order).chain(&mut having) {
                grouping.rewrite(expr)?;
            }
        }

        let steps = plan::plan(&mut self.pager, &sources, &left_on, &conditions)?;
        if explain {
            let mut lines = plan::describe(&steps, &sources);
            if is_grouped {
                lines.push("group".into());
            }
            if !order.is_empty() {
                lines.push("sort".into());
            }
            return Ok(Output::Rows {
                columns: vec!["plan".into()],
                rows: lines.into_iter().map(|l| vec![Value::Text(l)]).collect(),
            });
        }

        let mut found = Collector::new(output, order, limit, offset);
        let pager = &mut self.pager;
        if limit == Some(0) {
            // Nothing to look for.
        } else if is_grouped {
            let mut groups = Groups::new(&grouping);
            exec::run(pager, &sources, &steps, &mut |row| {
                groups.add(row)?;
                Ok(ControlFlow::Continue(()))
            })?;
            for row in groups.finish() {
                let row = row?;
                let passes = having.as_ref().map_or(Ok(true), |h| h.matches(&row))?;
                if passes && found.add(&row)?.is_break() {
                    break;
                }
            }
        } else {
            exec::run(pager, &sources, &steps, &mut |row| found.add(row))?;
        }
        Ok(Output::Rows {
            columns: names,
            rows: found.finish(),
        })
    }

    /// Checks that every page can be read and that the indexes agree with
    /// their tables.
    pub fn check(&mut self) -> Result<()> {
        let pager = &mut self.pager;
        for table in self.tables.values() {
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
                let mut cursor = Cursor::seek(pager, index.root, &[])?;
                while cursor.next(pager)?.is_some() {
                    entries += 1;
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
        self.before_begin = Some(self.tables.clone());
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

    fn end_transaction(&mut self) -> Result<BTreeMap<String, Table>> {
        self.before_begin
            .take()
            .ok_or_else(|| Error::Query("no transaction is open".into()))
    }

    fn restore(&mut self, tables: BTreeMap<String, Table>) {
        self.pager.rollback();
        self.catalog_root = self.pager.catalog_root();
        self.tables = tables;
    }

    fn table(&self, name: &str) -> Result<&Table> {
        self.tables.get(name).ok_or_else(|| no_table(name))
    }

    /// Runs `work` on a copy of the table and keeps the result, or nothing at
    /// all if any step fails.
    fn change(
        &mut self,
        name: &str,
        mut table: Table,
        work: impl FnOnce(&mut Pager, &mut Table) -> Result<()>,
    ) -> Result<()> {
        let pager = &mut self.pager;
        let mut catalog = self.catalog_root;
        let done = work(pager, &mut table).and_then(|()| {
            let description = encode_table(name, &table);
            btree::insert(pager, &mut catalog, &table.id.to_be_bytes(), &description)
        });
        if let Err(e) = done {
            pager.undo_statement();
            return Err(e);
        }
        if self.before_begin.is_some() {
            pager.finish_statement();
        } else if let Err(e) = pager.commit(catalog) {
            pager.rollback();
            return Err(e);
        }
        self.catalog_root = catalog;
        self.tables.insert(name.to_string(), table);
        Ok(())
    }
}

/// The tables of a query, each with its place in the long row.
pub(crate) fn find_sources<'a>(
    tables: &'a BTreeMap<String, Table>,
    select: &'a Select,
) -> Result<Vec<Source<'a>>> {
    let names = select.from.iter();
    let names = names.chain(select.joins.iter().map(|j| &j.table));
    let mut sources: Vec<Source> = Vec::new();
    for TableName { table: name, alias } in names {
        let table = tables.get(name).ok_or_else(|| no_table(name))?;
        if sources.iter().any(|s| s.name == alias) {
            return Err(Error::Query(format!(
                "\"{alias}\" is in the query twice; give one an alias, as in {alias} x"
            )));
        }
        if sources.len() == MAX_TABLES {
            return Err(Error::Query(format!(
                "a query can use at most {MAX_TABLES} tables"
            )));
        }
        let offset = sources.last().map_or(0, |s| s.range().end);
        sources.push(Source {
            name: alias,
            table,
            offset,
        });
    }
    Ok(sources)
}

pub(crate) fn scope_of_sources<'a>(sources: &[Source<'a>]) -> Vec<ScopeTable<'a>> {
    let scope = sources.iter().map(|s| ScopeTable {
        name: s.name,
        columns: &s.table.columns,
    });
    scope.collect()
}

/// The value of LIMIT or OFFSET.
fn row_count(expr: Option<&Expr>) -> Result<Option<usize>> {
    match expr {
        None => Ok(None),
        Some(Expr::Literal(Value::Int(n))) if *n >= 0 => {
            Ok(Some(usize::try_from(*n).unwrap_or(usize::MAX)))
        }
        Some(_) => Err(Error::Query(
            "LIMIT and OFFSET need a number that is not negative".into(),
        )),
    }
}

pub(crate) fn no_table(name: &str) -> Error {
    Error::Query(format!("no table \"{name}\""))
}

pub(crate) fn scope_of<'a>(name: &'a str, table: &'a Table) -> [ScopeTable<'a>; 1] {
    let columns = &table.columns;
    [ScopeTable { name, columns }]
}

/// For UPDATE and DELETE, which work on one table. An empty list accepts all.
fn bind_filter(filter: Option<Expr>, name: &str, table: &Table) -> Result<Vec<Bound>> {
    match filter {
        None => Ok(Vec::new()),
        Some(filter) => Ok(bind_bool(&filter, &scope_of(name, table))?.into_parts()),
    }
}

/// In other databases `ORDER BY 1` means the first column. Here it would do
/// nothing, so say it instead of giving a surprising result.
fn not_fixed(expr: Bound, place: &str) -> Result<Bound> {
    match expr {
        Bound::Literal(_) => Err(Error::Query(format!(
            "{place} needs a column, not a fixed value"
        ))),
        expr => Ok(expr),
    }
}

/// Gathers the result of a query, in order and within its limit.
struct Collector {
    output: Vec<Bound>,
    order: Vec<(Bound, bool)>,
    limit: Option<usize>,
    offset: usize,
    /// The values to sort by, and the row.
    rows: Vec<(Vec<Value>, Vec<Value>)>,
}

impl Collector {
    fn new(
        output: Vec<Bound>,
        order: Vec<(Bound, bool)>,
        limit: Option<usize>,
        offset: usize,
    ) -> Collector {
        let rows = Vec::new();
        Collector {
            output,
            order,
            limit,
            offset,
            rows,
        }
    }

    /// How many sorted rows can end up in the result or before it.
    fn needed(&self) -> usize {
        let limit = self.limit.unwrap_or(usize::MAX);
        limit.saturating_add(self.offset)
    }

    fn add(&mut self, row: &[Value]) -> Result<ControlFlow<()>> {
        let order = self.order.iter();
        let keys = order
            .map(|(expr, _)| expr.eval(row))
            .collect::<Result<_>>()?;
        let output = self.output.iter();
        let values = output.map(|expr| expr.eval(row)).collect::<Result<_>>()?;
        self.rows.push((keys, values));

        let needed = self.needed();
        if self.order.is_empty() {
            if self.rows.len() >= needed {
                return Ok(ControlFlow::Break(()));
            }
        } else if self.rows.len() >= needed.saturating_mul(2).saturating_add(1000) {
            // Drop what cannot win any more, so LIMIT 10 never holds a whole table.
            self.sort();
            self.rows.truncate(needed);
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Rows that are equal stay in the order they were found.
    fn sort(&mut self) {
        let order = &self.order;
        self.rows.sort_by(|(a, _), (b, _)| {
            for ((a, b), (_, descending)) in a.iter().zip(b).zip(order) {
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
        });
    }

    fn finish(mut self) -> Vec<Vec<Value>> {
        if !self.order.is_empty() {
            self.sort();
        }
        let limit = self.limit.unwrap_or(usize::MAX);
        let rows = self.rows.into_iter().skip(self.offset).take(limit);
        rows.map(|(_, values)| values).collect()
    }
}

/// NULL sorts as the smallest value.
fn sort_order(a: &Value, b: &Value) -> Ordering {
    let is_value = |v: &Value| *v != Value::Null;
    a.compare(b)
        .unwrap_or_else(|| is_value(a).cmp(&is_value(b)))
}

fn missing_entry(index: &Index) -> Error {
    Error::Corrupt(format!("index \"{}\" has a missing entry", index.name))
}

fn delete_entry(pager: &mut Pager, index: &mut Index, key: &[u8]) -> Result<()> {
    if btree::delete(pager, &mut index.root, key)? {
        Ok(())
    } else {
        Err(missing_entry(index))
    }
}

fn build_row(values: Vec<Expr>, targets: &[usize], columns: &[Column]) -> Result<Vec<Value>> {
    if values.len() != targets.len() {
        return Err(Error::Query(format!(
            "expected {} values, got {}",
            targets.len(),
            values.len()
        )));
    }
    let mut row = vec![Value::Null; columns.len()];
    for (value, i) in values.into_iter().zip(targets) {
        let value = match value {
            Expr::Literal(value) => value,
            expr => bind(&expr, &[])?.0.eval(&[])?, // such as 2 * 3
        };
        row[*i] = convert(value, &columns[*i])?;
    }
    check_not_null(&row, columns)?;
    Ok(row)
}

fn check_not_null(row: &[Value], columns: &[Column]) -> Result<()> {
    for (value, column) in row.iter().zip(columns) {
        if column.not_null && *value == Value::Null {
            return Err(Error::Query(format!(
                "column \"{}\" cannot be NULL",
                column.name
            )));
        }
    }
    Ok(())
}

fn convert(value: Value, column: &Column) -> Result<Value> {
    check_type(value.data_type(), column)?;
    Ok(match (value, column.data_type) {
        (Value::Int(n), DataType::Float) => Value::Float(n as f64),
        (value, _) => value,
    })
}

/// Types must match, except that an INT may go into a FLOAT column.
fn check_type(actual: Option<DataType>, column: &Column) -> Result<()> {
    match (actual, column.data_type) {
        (None, _) | (Some(DataType::Int), DataType::Float) => Ok(()),
        (Some(actual), expected) if actual == expected => Ok(()),
        (Some(actual), expected) => Err(Error::Query(format!(
            "column \"{}\" is {expected}, got {actual}",
            column.name
        ))),
    }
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
