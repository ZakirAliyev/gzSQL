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
use std::time::Duration;

use crate::ast::{
    Column, ColumnDef, Default, DefaultDef, Expr, IndexKind, KeyDef, NewRows, OnDelete, Reference,
    SelectItem, Statement, TableChange,
};
use crate::bind::Binder;
use crate::btree::{self, Cursor};
use crate::catalog::{
    Catalog, ForeignKey, Index, StoredView, Table, check_type, column_index, convert,
};
use crate::changes::{Changes, check_references, missing_entry, not_unique};
use crate::codec::{
    MAX_INDEX_COLUMNS, decode_id, decode_row, decode_used, encode_row, encode_table, encode_user,
    encode_view, entry_key, is_cut, split_entry, text_limit,
};
use crate::compact;
use crate::describe::{self, Description};
use crate::disk::{Disk, FileDisk};
use crate::error::{Error, Result};
use crate::exec::{matching_ids, read_row};
use crate::expr::{Bound, NoQueries};
use crate::history;
use crate::login::{self, Verifier};
use crate::pager::{NONE, PageId, Pager, Version};
use crate::parser::parse;
use crate::query;
use crate::show;
use crate::sort::Sorter;
use crate::users::{Access, Right, Rights, Role, User};
use crate::value::{DataType, Value};

/// 64 MB of pages.
const CACHE_PAGES: usize = 16_384;

/// How long VACUUM waits for queries that read an older version.
const MAX_READER_WAIT: Duration = Duration::from_secs(10);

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
    UserCreated,
    UserAltered,
    UserDropped,
    Granted,
    Revoked,
    Deallocated,
    BackedUp,
    Vacuumed,
    HistorySet,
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

impl Output {
    /// What was done, and to how many rows if that has a meaning.
    pub fn summary(&self) -> (&'static str, Option<usize>) {
        match self {
            Output::Nothing => ("", None),
            Output::TableCreated => ("CREATE TABLE", None),
            Output::IndexCreated => ("CREATE INDEX", None),
            Output::ViewCreated => ("CREATE VIEW", None),
            Output::TableDropped => ("DROP TABLE", None),
            Output::IndexDropped => ("DROP INDEX", None),
            Output::ViewDropped => ("DROP VIEW", None),
            Output::TableAltered => ("ALTER TABLE", None),
            Output::UserCreated => ("CREATE USER", None),
            Output::UserAltered => ("ALTER USER", None),
            Output::UserDropped => ("DROP USER", None),
            Output::Granted => ("GRANT", None),
            Output::Revoked => ("REVOKE", None),
            Output::Deallocated => ("DEALLOCATE", None),
            Output::BackedUp => ("BACKUP", None),
            Output::Vacuumed => ("VACUUM", None),
            Output::HistorySet => ("KEEP HISTORY", None),
            Output::Skipped(_) => ("SKIPPED", None),
            Output::Inserted(n) => ("INSERT", Some(*n)),
            Output::Updated(n) => ("UPDATE", Some(*n)),
            Output::Deleted(n) => ("DELETE", Some(*n)),
            Output::Begun => ("BEGIN", None),
            Output::Committed => ("COMMIT", None),
            Output::RolledBack => ("ROLLBACK", None),
            Output::Rows { rows, .. } => ("SELECT", Some(rows.len())),
        }
    }
}

/// Takes the result of a query, piece by piece. `Break` means that nothing more
/// is wanted.
pub trait Receiver {
    /// Comes once, before any row.
    fn columns(&mut self, columns: Vec<(String, DataType)>) -> ControlFlow<()>;
    fn row(&mut self, row: Vec<Value>) -> ControlFlow<()>;
}

/// A result kept in memory as a whole.
#[derive(Default)]
pub struct Collected {
    pub columns: Vec<(String, DataType)>,
    pub rows: Vec<Vec<Value>>,
}

impl Receiver for Collected {
    fn columns(&mut self, columns: Vec<(String, DataType)>) -> ControlFlow<()> {
        self.columns = columns;
        ControlFlow::Continue(())
    }

    fn row(&mut self, row: Vec<Value>) -> ControlFlow<()> {
        self.rows.push(row);
        ControlFlow::Continue(())
    }
}

pub struct Database {
    pager: Pager,
    /// With the changes of the open transaction.
    catalog: Arc<Catalog>,
    catalog_root: PageId,
    /// The catalog as it was at BEGIN, while a transaction is open.
    before_begin: Option<Arc<Catalog>>,
    role: Role,
}

/// The data as of one commit. Threads can read it while the database changes;
/// the file keeps what it needs until it is dropped.
pub struct Snapshot {
    catalog: Arc<Catalog>,
    version: Arc<Version>,
}

impl Snapshot {
    /// See `Database::describe`.
    pub fn describe(
        &self,
        role: &Role,
        statement: &Statement,
        declared: &[Option<DataType>],
    ) -> Result<Description> {
        let access = self.catalog.access(role.for_statement(statement))?;
        let version = self.version.clone();
        describe::describe(&self.catalog, access, statement, declared, version)
    }

    pub fn users(&self) -> &BTreeMap<String, Arc<User>> {
        &self.catalog.users
    }

    /// Runs SELECT, EXPLAIN or SHOW. Setting `cancelled` stops it.
    pub fn query(
        &self,
        role: &Role,
        statement: &Statement,
        cancelled: Arc<AtomicBool>,
        receiver: &mut dyn Receiver,
    ) -> Result<()> {
        let access = self.catalog.access(role)?;
        let mut binder = Binder::new(&self.catalog, access);
        binder.version = Some(self.version.clone());
        let mut pager = self.version.reader(cancelled);
        run_query(
            &mut pager,
            &self.catalog,
            access,
            binder,
            statement,
            receiver,
        )
    }

    /// Writes a copy to a new file, with only what is needed. Setting
    /// `cancelled` stops it.
    pub fn back_up(&self, role: &Role, path: &Path, cancelled: Arc<AtomicBool>) -> Result<()> {
        self.catalog.access(role)?.check_superuser()?;
        compact::back_up(&mut self.version.reader(cancelled), &self.catalog, path)
    }
}

fn run_query(
    pager: &mut Pager,
    catalog: &Catalog,
    access: Access,
    mut binder: Binder,
    statement: &Statement,
    receiver: &mut dyn Receiver,
) -> Result<()> {
    if let Statement::Show(what) = statement {
        let _ = receiver.columns(show::columns(*what));
        for row in show::rows(*what, pager, catalog, access)? {
            let _ = receiver.row(row);
        }
        return Ok(());
    }
    let (Statement::Select(query) | Statement::Explain(query)) = statement else {
        return Err(Error::Query("this is not a query".into()));
    };
    let query = binder.bind_query(query)?;
    if let Statement::Explain(_) = statement {
        let lines = query::explain(pager, &query)?;
        let _ = receiver.columns(vec![("plan".into(), DataType::Text)]);
        for line in lines {
            let _ = receiver.row(vec![Value::Text(line)]);
        }
        return Ok(());
    }
    if receiver.columns(describe::typed(&query.columns)).is_break() {
        return Ok(());
    }
    query::run(pager, &query, &[], usize::MAX, &mut |_, row| {
        Ok(receiver.row(row))
    })
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Database::with_disk(Box::new(FileDisk::open(path.as_ref())?), CACHE_PAGES)
    }

    /// Opens a file that must exist, for queries only. Others may do the same
    /// at the same time.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Database> {
        let disk = FileDisk::open_read_only(path.as_ref())?;
        Database::with_disk(Box::new(disk), CACHE_PAGES)
    }

    pub fn with_disk(disk: Box<dyn Disk>, cache_pages: usize) -> Result<Database> {
        let mut pager = Pager::open(disk, cache_pages)?;
        let root = pager.catalog_root();
        let mut catalog = Catalog::load(&mut pager, root)?;
        catalog.last_id = pager.state().last_id;
        Ok(Database {
            pager,
            catalog: Arc::new(catalog),
            catalog_root: root,
            before_begin: None,
            role: Role::Owner,
        })
    }

    /// Runs the next statements in the name of somebody. Without this they may
    /// do everything.
    pub fn set_role(&mut self, role: Role) {
        self.role = role;
    }

    pub fn tables(&self) -> &BTreeMap<String, Arc<Table>> {
        &self.catalog.tables
    }

    /// The table that a foreign key refers to.
    pub fn table_by_id(&self, id: u64) -> Option<(&String, &Arc<Table>)> {
        self.catalog.table_by_id(id)
    }

    pub fn views(&self) -> &BTreeMap<String, Arc<StoredView>> {
        &self.catalog.views
    }

    pub fn users(&self) -> &BTreeMap<String, Arc<User>> {
        &self.catalog.users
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
        self.check_rights(&statement)?;
        match statement {
            Statement::CreateTable {
                name,
                if_not_exists,
                ..
            } if if_not_exists && self.catalog.tables.contains_key(&name) => {
                Ok(Output::Skipped("CREATE TABLE"))
            }
            Statement::CreateTable {
                name,
                columns,
                keys,
                ..
            } => self.create_table(&name, columns, keys),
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
                columns,
                unique,
                ..
            } => {
                let kind = if unique {
                    IndexKind::Unique
                } else {
                    IndexKind::Plain
                };
                self.create_index(name, &table, &columns, kind)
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
            Statement::CreateUser {
                name,
                if_not_exists,
                ..
            } if if_not_exists && self.catalog.users.contains_key(&name) => {
                Ok(Output::Skipped("CREATE USER"))
            }
            Statement::CreateUser {
                name,
                password,
                superuser,
                ..
            } => self.create_user(name, &password, superuser),
            Statement::AlterUser {
                name,
                password,
                superuser,
            } => self.alter_user(name, password.as_deref(), superuser),
            Statement::DropUser { name, if_exists }
                if if_exists && !self.catalog.users.contains_key(&name) =>
            {
                Ok(Output::Skipped("DROP USER"))
            }
            Statement::DropUser { name, .. } => self.drop_user(&name),
            Statement::Grant {
                takes,
                rights,
                on,
                users,
            } => self.grant(takes, Rights::of(&rights), &on, &users),
            Statement::Backup(path) => {
                self.check_no_transaction("BACKUP")?;
                let cancelled = self.pager.cancel_flag();
                let snapshot = self.snapshot();
                snapshot.back_up(&self.role, Path::new(&path), cancelled)?;
                Ok(Output::BackedUp)
            }
            Statement::KeepHistory(keep) => {
                self.check_no_transaction("KEEP HISTORY")?;
                let set = history::set_keep(&mut self.pager, keep);
                set.inspect_err(|_| self.pager.rollback())?;
                Ok(Output::HistorySet)
            }
            Statement::Vacuum => self.vacuum(&mut |_| {}),
            Statement::Deallocate(_) => Err(Error::Query(
                "only connections of PostgreSQL clients have prepared statements".into(),
            )),
            Statement::Select(_) | Statement::Explain(_) | Statement::Show(_) => {
                let mut found = Collected::default();
                self.query(&statement, &mut found)?;
                let columns = found.columns.into_iter();
                Ok(Output::Rows {
                    columns: columns.map(|(name, _)| name).collect(),
                    rows: found.rows,
                })
            }
        }
    }

    /// Rights on rows are checked later, where it is known what is read.
    fn check_rights(&self, statement: &Statement) -> Result<()> {
        let access = self.catalog.access(self.role.for_statement(statement))?;
        match statement {
            Statement::Begin
            | Statement::Commit
            | Statement::Rollback
            | Statement::Insert { .. }
            | Statement::Update { .. }
            | Statement::Delete { .. }
            | Statement::Deallocate(_) => Ok(()),
            _ if statement.is_query() => Ok(()),
            // Everybody may change their own password.
            Statement::AlterUser {
                name,
                superuser: None,
                ..
            } if matches!(access, Access::Only(own, _) if own == name) => Ok(()),
            _ => access.check_superuser(),
        }
    }

    fn access(&self) -> Result<Access<'_>> {
        self.catalog.access(&self.role)
    }

    fn binder(&self) -> Result<Binder<'_>> {
        let mut binder = Binder::new(&self.catalog, self.access()?);
        binder.version = Some(self.pager.version());
        Ok(binder)
    }

    /// Runs SELECT, EXPLAIN or SHOW without keeping the whole result in memory. It
    /// sees the changes of the open transaction.
    pub fn query(&mut self, statement: &Statement, receiver: &mut dyn Receiver) -> Result<()> {
        let access = self.catalog.access(&self.role)?;
        let mut binder = Binder::new(&self.catalog, access);
        binder.version = Some(self.pager.version());
        let pager = &mut self.pager;
        run_query(pager, &self.catalog, access, binder, statement, receiver)
    }

    /// Sorting more than this many bytes of rows uses temporary files.
    pub fn set_sort_memory(&self, bytes: usize) {
        self.pager.set_sort_memory(bytes);
    }

    /// The data as of the last commit.
    pub fn snapshot(&self) -> Snapshot {
        let catalog = self.before_begin.as_ref().unwrap_or(&self.catalog);
        Snapshot {
            catalog: catalog.clone(),
            version: self.pager.version(),
        }
    }

    /// Grows whenever something is saved.
    pub fn commit_number(&self) -> u64 {
        self.pager.commit_number()
    }

    /// Tells which parameters a statement needs and which columns it returns.
    /// `declared` holds the parameter types that are known already.
    pub fn describe(
        &self,
        statement: &Statement,
        declared: &[Option<DataType>],
    ) -> Result<Description> {
        let access = self.catalog.access(self.role.for_statement(statement))?;
        let version = self.pager.version();
        describe::describe(&self.catalog, access, statement, declared, version)
    }

    /// Set this to true from any thread to stop the running statement. It must
    /// be set back to false before the next one.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.pager.cancel_flag()
    }

    fn create_table(
        &mut self,
        name: &str,
        definitions: Vec<ColumnDef>,
        keys: Vec<KeyDef>,
    ) -> Result<Output> {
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
        for key in keys {
            let columns = index_columns(&key.columns, &table)?;
            if key.kind == IndexKind::Primary {
                for column in &columns {
                    table.columns[*column].not_null = true;
                }
            }
            self.add_key(name, &mut table, columns, key.kind)?;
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
                let [column] = primary.columns[..] else {
                    return Err(Error::Query(format!(
                        "the PRIMARY KEY of \"{}\" has several columns; name the one to refer to",
                        reference.table
                    )));
                };
                column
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
        let mut catalog = Catalog::clone(&self.catalog);
        catalog.views.insert(name.clone(), Arc::new(view.clone()));
        let mut binder = Binder::new(&catalog, Access::All);
        binder.version = Some(self.pager.version());
        binder.view(&name)?;
        drop(binder);
        self.save(|pager, root| {
            let description = encode_view(&name, &view);
            btree::insert(pager, root, &id.to_be_bytes(), &description)
        })?;
        self.catalog = Arc::new(catalog);
        Ok(Output::ViewCreated)
    }

    fn drop_view(&mut self, name: &str) -> Result<Output> {
        let Some(view) = self.catalog.views.get(name) else {
            self.catalog.table(name)?;
            return Err(Error::Query(format!("\"{name}\" is a table, not a view")));
        };
        let id = view.id;
        let users = self.users_without(id);
        self.save(|pager, root| {
            store_users(pager, root, &users)?;
            btree::delete(pager, root, &id.to_be_bytes())
        })?;
        let catalog = Arc::make_mut(&mut self.catalog);
        catalog.last_id = catalog.last_id();
        catalog.views.remove(name);
        catalog.users.extend(users);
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
                let (value, _) = Binder::new(&Catalog::default(), Access::All).bind(&default)?;
                let value = value.eval(&[], &mut NoQueries)?;
                column.default = Default::Value(convert(value, &column)?);
            }
        }
        if column.serial && table.columns.iter().any(|c| c.serial) {
            return Err(Error::Query("a table can have one SERIAL column".into()));
        }
        table.columns.push(column);
        if definition.key != IndexKind::Plain {
            self.add_key(name, table, vec![table.columns.len() - 1], definition.key)?;
        }
        Ok(())
    }

    /// Adds an empty index that keeps the values of some columns unique.
    fn add_key(
        &self,
        name: &str,
        table: &mut Table,
        columns: Vec<usize>,
        kind: IndexKind,
    ) -> Result<()> {
        let is_primary = |i: &Index| i.kind == IndexKind::Primary;
        let base = if kind == IndexKind::Primary {
            if table.indexes.iter().any(is_primary) {
                return Err(Error::Query("a table can have one PRIMARY KEY".into()));
            }
            format!("{name}_pkey")
        } else {
            let names = columns.iter().map(|i| table.columns[*i].name.as_str());
            format!("{name}_{}_key", names.collect::<Vec<_>>().join("_"))
        };
        // Add a number if the name is taken.
        let is_new = |name: &String| {
            self.catalog.find_index(name).is_none() && table.indexes.iter().all(|i| i.name != *name)
        };
        let mut names = std::iter::once(base.clone())
            .chain((1..).map(|n| format!("{base}{n}")))
            .filter(is_new);
        let name = names.next().unwrap_or(base); // the names never end
        table.indexes.push(Index {
            name,
            columns,
            kind,
            root: NONE,
        });
        Ok(())
    }

    fn create_index(
        &mut self,
        name: String,
        table_name: &str,
        columns: &[String],
        kind: IndexKind,
    ) -> Result<Output> {
        if self.catalog.find_index(&name).is_some() {
            return Err(Error::Query(format!("index \"{name}\" already exists")));
        }
        let table = self.copy_of(table_name)?;
        let columns = index_columns(columns, &table)?;
        self.change(table_name, table, |pager, table| {
            table.indexes.push(Index {
                name,
                columns,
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
        let users = self.users_without(table.id);
        self.save(|pager, catalog| {
            for index in &table.indexes {
                btree::clear(pager, index.root)?;
            }
            btree::clear(pager, table.root)?;
            store_users(pager, catalog, &users)?;
            btree::delete(pager, catalog, &table.id.to_be_bytes())
        })?;
        let catalog = Arc::make_mut(&mut self.catalog);
        catalog.last_id = catalog.last_id();
        catalog.tables.remove(name);
        catalog.users.extend(users);
        Ok(Output::TableDropped)
    }

    // ---- users ----

    fn create_user(&mut self, name: String, password: &str, superuser: bool) -> Result<Output> {
        if self.catalog.users.contains_key(&name) {
            return Err(Error::Query(format!("user \"{name}\" already exists")));
        }
        if self.catalog.users.is_empty() && !superuser {
            return Err(Error::Query(
                "the first user must be a SUPERUSER, or nobody could manage the others".into(),
            ));
        }
        let user = User {
            id: self.catalog.next_id(),
            stamp: u64::from_le_bytes(login::random()?),
            superuser,
            password: Verifier::new(password)?,
            rights: BTreeMap::new(),
        };
        self.change_users(vec![(name, Arc::new(user))])?;
        Ok(Output::UserCreated)
    }

    fn alter_user(
        &mut self,
        name: String,
        password: Option<&str>,
        superuser: Option<bool>,
    ) -> Result<Output> {
        let mut user = self.catalog.user(&name)?.as_ref().clone();
        if superuser == Some(false) {
            self.check_not_last_superuser(&name)?;
        }
        user.superuser = superuser.unwrap_or(user.superuser);
        if let Some(password) = password {
            user.password = Verifier::new(password)?;
        }
        self.change_users(vec![(name, Arc::new(user))])?;
        Ok(Output::UserAltered)
    }

    fn drop_user(&mut self, name: &str) -> Result<Output> {
        let id = self.catalog.user(name)?.id;
        self.check_not_last_superuser(name)?;
        self.save(|pager, root| btree::delete(pager, root, &id.to_be_bytes()))?;
        let catalog = Arc::make_mut(&mut self.catalog);
        catalog.last_id = catalog.last_id();
        catalog.users.remove(name);
        Ok(Output::UserDropped)
    }

    fn check_not_last_superuser(&self, name: &str) -> Result<()> {
        let mut users = self.catalog.users.iter();
        if users.any(|(other, user)| user.superuser && other != name) {
            return Ok(());
        }
        Err(Error::Query(format!(
            "\"{name}\" is the last SUPERUSER; nobody could manage the users any more"
        )))
    }

    fn grant(
        &mut self,
        takes: bool,
        rights: Rights,
        on: &[String],
        names: &[String],
    ) -> Result<Output> {
        let ids = on.iter().map(|name| self.catalog.id_of(name));
        let ids = ids.collect::<Result<Vec<_>>>()?;
        let mut users = BTreeMap::new();
        for name in names {
            let mut user = self.catalog.user(name)?.as_ref().clone();
            for id in &ids {
                let old = user.rights.remove(id).unwrap_or(Rights::NONE);
                let new = if takes {
                    old.without(rights)
                } else {
                    old.with(rights)
                };
                if new != Rights::NONE {
                    user.rights.insert(*id, new);
                }
            }
            users.insert(name.clone(), Arc::new(user));
        }
        self.change_users(users.into_iter().collect())?;
        Ok(if takes {
            Output::Revoked
        } else {
            Output::Granted
        })
    }

    /// The users who have rights on a table or view, without these rights,
    /// for when it is dropped.
    fn users_without(&self, id: u64) -> Vec<(String, Arc<User>)> {
        let users = self.catalog.users.iter();
        let users = users.filter(|(_, user)| user.rights.contains_key(&id));
        let users = users.map(|(name, user)| {
            let mut user = user.as_ref().clone();
            user.rights.remove(&id);
            (name.clone(), Arc::new(user))
        });
        users.collect()
    }

    fn change_users(&mut self, users: Vec<(String, Arc<User>)>) -> Result<()> {
        self.save(|pager, root| store_users(pager, root, &users))?;
        Arc::make_mut(&mut self.catalog).users.extend(users);
        Ok(())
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
                other != i && x.columns == index.columns && x.kind != IndexKind::Plain
            });
            if let [column] = index.columns[..]
                && !has_other
            {
                self.check_not_referred(table_name, &table, column)?;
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
                    for index in table.indexes.extract_if(.., |x| x.columns.contains(&i)) {
                        btree::clear(pager, index.root)?;
                    }
                    for column in table.indexes.iter_mut().flat_map(|x| &mut x.columns) {
                        *column -= usize::from(*column > i);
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
                Arc::make_mut(&mut self.catalog).tables.remove(name);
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
        let access = self.access()?;
        access.check(Right::Insert, table.id, table_name)?;
        if returning.is_some() {
            access.check(Right::Select, table.id, table_name)?;
        }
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
        let mut binder = self.binder()?;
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

        drop(binder); // it holds on to the last version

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
        let access = self.access()?;
        access.check(Right::Update, table.id, table_name)?;
        let filter = self.bind_filter(filter, table_name, &table)?;
        reject_duplicates(changes.iter().map(|(name, _)| name.as_str()))?;
        let mut binder = self.binder()?;
        binder.use_table(table_name, &table);
        let mut new_values = Vec::new();
        for (name, expr) in &changes {
            let i = column_index(name, &table.columns)?;
            let (expr, data_type) = binder.bind(expr)?;
            check_type(data_type, &table.columns[i])?;
            if reads_columns(&expr) {
                access.check(Right::Select, table.id, table_name)?;
            }
            new_values.push((i, expr));
        }
        drop(binder); // it holds on to the last version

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
        self.access()?.check(Right::Delete, table.id, table_name)?;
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
        let mut binder = self.binder()?;
        binder.use_table(name, table);
        let filter = binder.bind_bool(&filter)?;
        // How many rows it finds tells what is in them.
        if reads_columns(&filter) {
            self.access()?.check(Right::Select, table.id, name)?;
        }
        Ok(filter.into_parts())
    }

    /// Makes the file as small as possible. This saves several times, always
    /// the same data in other places, and calls `saved` after each: snapshots
    /// made before hinder the next step and should be replaced then.
    pub fn vacuum(&mut self, saved: &mut dyn FnMut(&Database)) -> Result<Output> {
        self.access()?.check_superuser()?;
        self.check_no_transaction("VACUUM")?;
        if self.pager.state().keep > 0 {
            return Err(Error::Query(
                "VACUUM cannot move the history; KEEP NO HISTORY deletes it".into(),
            ));
        }
        // First out of the way, then to the front.
        for leave_front in [true, false] {
            self.pager.wait_for_readers(MAX_READER_WAIT)?;
            self.pager.start_moving(leave_front);
            let mut catalog = Catalog::clone(&self.catalog);
            let root = compact::rebuild(&mut self.pager, &mut catalog, self.catalog_root);
            let root = root.and_then(|root| self.pager.commit(root).map(|()| root));
            self.catalog_root = root.inspect_err(|_| self.pager.rollback())?;
            self.catalog = Arc::new(catalog);
            saved(self);
        }
        self.pager.wait_for_readers(MAX_READER_WAIT)?;
        let cut = self.pager.cut_end();
        cut.inspect_err(|_| self.pager.rollback())?;
        saved(self);
        Ok(Output::Vacuumed)
    }

    fn check_no_transaction(&self, what: &str) -> Result<()> {
        if self.in_transaction() {
            return Err(Error::Query(format!(
                "{what} cannot run inside a transaction"
            )));
        }
        Ok(())
    }

    /// Checks that every page can be read and has one use, and that the
    /// indexes agree with their tables. Gives the number of pages in the file
    /// and how many of them are free.
    pub fn check(&mut self) -> Result<(u32, u32)> {
        for user in self.catalog.users.values() {
            if user
                .rights
                .keys()
                .any(|id| self.catalog.name_of(*id).is_none())
            {
                return Err(Error::Corrupt("a user has rights on nothing".into()));
            }
        }
        let pager = &mut self.pager;
        let mut used = Vec::new();
        for root in self.catalog.roots().into_iter().chain([self.catalog_root]) {
            btree::visit_pages(pager, root, &mut |id| {
                used.push(id);
                Ok(true)
            })?;
        }
        history::check(pager, &mut used)?;
        let pages = pager.check_pages(&used)?;
        for table in self.catalog.tables.values() {
            check_references(pager, &self.catalog, table)?;
            let mut rows = 0_u64;
            let mut cursor = Cursor::seek(pager, table.root, &[])?;
            while let Some((id, row)) = cursor.next(pager)? {
                rows += 1;
                let row = decode_row(&row, table.columns.len())?;
                for index in &table.indexes {
                    let key = entry_key(index, &row, decode_id(&id)?);
                    if btree::get(pager, index.root, &key)?.is_none() {
                        return Err(missing_entry(index));
                    }
                }
            }
            for index in &table.indexes {
                let mut entries = 0;
                let mut last = None;
                let mut cursor = Cursor::seek(pager, index.root, &[])?;
                while let Some((key, _)) = cursor.next(pager)? {
                    entries += 1;
                    if index.kind == IndexKind::Plain {
                        continue;
                    }
                    let (values, id) = split_entry(&key)?;
                    if let Some((last, other)) = &last
                        && last == values
                    {
                        let row = read_row(pager, table, id)?;
                        let other = read_row(pager, table, *other)?;
                        let mut columns = index.columns.iter();
                        if columns.all(|i| row[*i] == other[*i] && row[*i] != Value::Null) {
                            return Err(Error::Corrupt(format!(
                                "index \"{}\" has a value twice",
                                index.name
                            )));
                        }
                    }
                    last = Some((values.to_vec(), id));
                }
                if entries != rows {
                    return Err(Error::Corrupt(format!(
                        "index \"{}\" has {entries} entries for {rows} rows",
                        index.name
                    )));
                }
            }
        }
        Ok(pages)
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
            && let Err(e) =
                history::commit(&mut self.pager, self.catalog_root, self.catalog.last_id())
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

    fn end_transaction(&mut self) -> Result<Arc<Catalog>> {
        self.before_begin
            .take()
            .ok_or_else(|| Error::Query("no transaction is open".into()))
    }

    fn restore(&mut self, catalog: Arc<Catalog>) {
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
            Arc::make_mut(&mut self.catalog)
                .tables
                .insert(name, Arc::new(table));
        }
        Ok(())
    }

    /// Runs `work`, which changes rows, and checks the rules afterwards. Keeps
    /// all changes or none.
    fn write(&mut self, work: impl FnOnce(&mut Pager, &mut Changes) -> Result<()>) -> Result<()> {
        let catalog = self.catalog.clone();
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
        drop(catalog); // so that it can be changed in place
        saved?;
        for (name, table) in changed {
            Arc::make_mut(&mut self.catalog)
                .tables
                .insert(name, Arc::new(table));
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
        } else if let Err(e) = history::commit(pager, catalog, self.catalog.last_id()) {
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

fn store_users(pager: &mut Pager, root: &mut PageId, users: &[(String, Arc<User>)]) -> Result<()> {
    for (name, user) in users {
        btree::insert(
            pager,
            root,
            &user.id.to_be_bytes(),
            &encode_user(name, user),
        )?;
    }
    Ok(())
}

fn reads_columns(expr: &Bound) -> bool {
    let mut found = false;
    expr.visit_columns(&mut |_| found = true);
    found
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

/// Adds all rows to index `i`, which is empty. The entries are sorted first:
/// then each goes next to the one before, instead of all over the file.
fn fill_index(pager: &mut Pager, name: &str, table: &mut Table, i: usize) -> Result<()> {
    let index = table.indexes[i].clone();
    let mut sorter = Sorter::new(&[false], usize::MAX, pager.sort_memory());
    let mut cursor = Cursor::seek(pager, table.root, &[])?;
    let columns = 0..table.columns.len();
    let used: Vec<bool> = columns.map(|c| index.columns.contains(&c)).collect();
    let mut row = vec![Value::Null; used.len()];
    while let Some(id) = cursor.next_with(pager, |id, bytes| {
        decode_used(bytes, &mut row, &used)?;
        decode_id(id)
    })? {
        let key = entry_key(&index, &row, id);
        let mut values = index.columns.iter().map(|column| &row[*column]);
        let can_repeat = index.kind == IndexKind::Plain || values.any(|v| *v == Value::Null);
        let keys = vec![Value::Blob(key)];
        sorter.add(pager, keys, vec![Value::Bool(can_repeat)])?;
    }
    let mut sorted = sorter.finish(pager)?;
    // The rows whose values have the same key as the current ones.
    let mut equal: Vec<u64> = Vec::new();
    let mut last = Vec::new();
    while let Some((key, can_repeat)) = sorted.next(pager)? {
        let ([Value::Blob(key)], [Value::Bool(can_repeat)]) = (&key[..], &can_repeat[..]) else {
            continue; // there are no others
        };
        btree::insert(pager, &mut table.indexes[i].root, key, &[])?;
        if *can_repeat {
            continue;
        }
        let (values, id) = split_entry(key)?;
        if last != values {
            equal.clear();
            last = values.to_vec();
        }
        if !equal.is_empty() {
            // Only the beginning of long texts is in the key.
            let row = read_row(pager, table, id)?;
            let limit = text_limit(index.columns.len());
            for other in &equal {
                let other = read_row(pager, table, *other)?;
                if index.columns.iter().all(|i| row[*i] == other[*i]) {
                    return Err(not_unique(name, table, &index, &row));
                }
            }
            debug_assert!(index.columns.iter().any(|i| is_cut(&row[*i], limit - 1)));
        }
        equal.push(id);
    }
    Ok(())
}

/// The positions of the columns that an index shall have.
fn index_columns(names: &[String], table: &Table) -> Result<Vec<usize>> {
    if names.len() > MAX_INDEX_COLUMNS {
        return Err(Error::Query(format!(
            "an index can have at most {MAX_INDEX_COLUMNS} columns"
        )));
    }
    reject_duplicates(names.iter().map(String::as_str))?;
    let columns = names.iter().map(|name| column_index(name, &table.columns));
    columns.collect()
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
