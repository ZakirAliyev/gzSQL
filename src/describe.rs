//! Answers, without running a statement: which types do its parameters have,
//! and which columns does it return? Network clients ask this in advance. The
//! types come from `Binder`, which also prepares statements to be run.

use std::sync::Arc;

use crate::ast::{NewRows, QueryBody, SelectItem, Statement};
use crate::bind::Binder;
use crate::catalog::{Catalog, column_index};
use crate::error::Result;
use crate::pager::Version;
use crate::query::Columns;
use crate::show;
use crate::users::{Access, Right};
use crate::value::DataType;

#[derive(Debug, Clone, PartialEq)]
pub struct Description {
    /// `None` where nothing tells the type.
    pub parameters: Vec<Option<DataType>>,
    /// Name and type; `None` for a statement that returns no rows.
    pub columns: Option<Vec<(String, DataType)>>,
}

pub fn describe(
    catalog: &Catalog,
    access: Access,
    statement: &Statement,
    declared: &[Option<DataType>],
    version: Arc<Version>,
) -> Result<Description> {
    let mut binder = Binder::new(catalog, access);
    binder.version = Some(version);
    binder.parameters = Some(declared.to_vec());
    let columns = match statement {
        Statement::Select(query) => Some(binder.bind_query(query)?.columns.clone()),
        Statement::Explain(query) => {
            binder.bind_query(query)?;
            Some(vec![("plan".into(), Some(DataType::Text))])
        }
        Statement::Show(what) => {
            let columns = show::columns(*what).into_iter();
            Some(columns.map(|(name, t)| (name, Some(t))).collect())
        }
        Statement::Insert {
            table: name,
            columns: names,
            rows,
            returning,
        } => {
            let table = catalog.table(name)?;
            access.check(Right::Insert, table.id, name)?;
            let columns = &table.columns;
            let targets: Vec<usize> = match names {
                None => (0..columns.len()).collect(),
                Some(names) => {
                    let targets = names.iter().map(|n| column_index(n, columns));
                    targets.collect::<Result<_>>()?
                }
            };
            match rows {
                NewRows::Values(rows) => {
                    for row in rows {
                        for (value, i) in row.iter().zip(&targets) {
                            if let Some(value) = value {
                                binder.bind(value)?;
                                binder.note(value, Some(columns[*i].data_type));
                            }
                        }
                    }
                }
                NewRows::Query(query) => {
                    binder.bind_query(query)?;
                    if let QueryBody::Select(select) = &query.body {
                        for (item, i) in select.columns.iter().zip(&targets) {
                            let SelectItem::Expr { expr, .. } = item else {
                                break; // it may stand for several columns
                            };
                            binder.note(expr, Some(columns[*i].data_type));
                        }
                    }
                }
            }
            binder.use_table(name, table);
            match returning {
                None => None,
                Some(items) => Some(binder.output(items)?.0),
            }
        }
        Statement::Update {
            table: name,
            changes,
            filter,
        } => {
            let table = catalog.table(name)?;
            access.check(Right::Update, table.id, name)?;
            binder.use_table(name, table);
            for (column, value) in changes {
                let i = column_index(column, &table.columns)?;
                binder.bind(value)?;
                binder.note(value, Some(table.columns[i].data_type));
            }
            if let Some(filter) = filter {
                binder.bind_bool(filter)?;
            }
            None
        }
        Statement::Delete {
            table: name,
            filter,
        } => {
            let table = catalog.table(name)?;
            access.check(Right::Delete, table.id, name)?;
            binder.use_table(name, table);
            if let Some(filter) = filter {
                binder.bind_bool(filter)?;
            }
            None
        }
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::CreateView { .. }
        | Statement::DropTable { .. }
        | Statement::DropIndex { .. }
        | Statement::DropView { .. }
        | Statement::AlterTable { .. }
        | Statement::CreateUser { .. }
        | Statement::AlterUser { .. }
        | Statement::DropUser { .. }
        | Statement::Grant { .. }
        | Statement::Deallocate(_)
        | Statement::Backup(_)
        | Statement::Vacuum
        | Statement::KeepHistory(_)
        | Statement::Begin
        | Statement::Commit
        | Statement::Rollback => None,
    };
    Ok(Description {
        parameters: binder.parameters.unwrap_or_default(),
        columns: columns.as_ref().map(typed),
    })
}

/// A bare NULL has no type; TEXT is as good as any.
pub fn typed(columns: &Columns) -> Vec<(String, DataType)> {
    let columns = columns.iter();
    let columns = columns.map(|(name, t)| (name.clone(), t.unwrap_or(DataType::Text)));
    columns.collect()
}
