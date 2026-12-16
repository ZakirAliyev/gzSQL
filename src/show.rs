//! SHOW TABLES, SHOW USERS and SHOW HISTORY.

use crate::ast::{Column, Default, IndexKind, OnDelete, Show};
use crate::catalog::{Catalog, Index, Table};
use crate::error::Result;
use crate::history;
use crate::pager::Pager;
use crate::users::{Access, Rights};
use crate::value::{DataType, Value};

pub fn columns(show: Show) -> Vec<(String, DataType)> {
    let column = |name: &str, data_type| (name.to_string(), data_type);
    match show {
        Show::Tables => vec![column("tables", DataType::Text)],
        Show::Users => vec![
            column("user", DataType::Text),
            column("superuser", DataType::Bool),
            column("rights", DataType::Text),
        ],
        Show::History => vec![
            column("kept", DataType::Text),
            column("since", DataType::Timestamp),
            column("versions", DataType::Int),
            column("bytes", DataType::Int),
        ],
    }
}

/// Lists only what the user may know about.
pub fn rows(
    show: Show,
    pager: &mut Pager,
    catalog: &Catalog,
    access: Access,
) -> Result<Vec<Vec<Value>>> {
    Ok(match show {
        Show::Tables => {
            let lines = tables(catalog, access).into_iter();
            lines.map(|line| vec![Value::Text(line)]).collect()
        }
        Show::Users => users(catalog, access),
        Show::History => {
            access.check_superuser()?;
            vec![history::show(pager)?]
        }
    })
}

fn users(catalog: &Catalog, access: Access) -> Vec<Vec<Value>> {
    let is_shown = |name: &str| match access {
        Access::All => true,
        Access::Only(own, _) => own == name,
    };
    let users = catalog.users.iter().filter(|(name, _)| is_shown(name));
    let rows = users.map(|(name, user)| {
        let rights = user.rights.iter().filter_map(|(id, rights)| {
            let name = catalog.name_of(*id)?;
            Some(format!("{rights} ON {name}"))
        });
        let rights = if user.superuser {
            "everything".to_string()
        } else {
            rights.collect::<Vec<_>>().join("; ")
        };
        vec![
            Value::Text(name.clone()),
            Value::Bool(user.superuser),
            Value::Text(rights),
        ]
    });
    rows.collect()
}

/// Each table with its columns, then its indexes, and then the views.
fn tables(catalog: &Catalog, access: Access) -> Vec<String> {
    let mut lines = Vec::new();
    for (name, table) in catalog.tables.iter().filter(|(_, t)| access.sees(t.id)) {
        let columns = table.columns.iter().enumerate().map(|(i, column)| {
            let is_primary = |x: &Index| x.columns == [i] && x.kind == IndexKind::Primary;
            let mut text = describe_column(column, table.indexes.iter().any(is_primary));
            text.push_str(&describe_references(catalog, table, i));
            text
        });
        let columns: Vec<String> = columns.collect();
        lines.push(format!("{name} ({})", columns.join(", ")));
        for index in &table.indexes {
            let names = index.columns.iter();
            let names: Vec<&str> = names.map(|i| table.columns[*i].name.as_str()).collect();
            let kind = match index.kind {
                IndexKind::Plain => "",
                IndexKind::Unique => "unique ",
                IndexKind::Primary if names.len() > 1 => "primary key ",
                IndexKind::Primary => "unique ",
            };
            lines.push(format!(
                "  {kind}index {} ({})",
                index.name,
                names.join(", ")
            ));
        }
    }
    for (name, view) in catalog.views.iter().filter(|(_, v)| access.sees(v.id)) {
        let columns = view.columns.as_ref();
        let columns = columns.map_or(String::new(), |c| format!(" ({})", c.join(", ")));
        lines.push(match access {
            Access::All => format!("view {name}{columns} AS {}", view.sql),
            // How it is made may tell about tables that the user cannot see.
            Access::Only(..) => format!("view {name}{columns}"),
        });
    }
    if let Access::Only(_, user) = access {
        // Without a right on it, a table is not listed at all.
        debug_assert!(user.rights.values().all(|rights| *rights != Rights::NONE));
    }
    lines
}

fn describe_references(catalog: &Catalog, table: &Table, column: usize) -> String {
    let mut text = String::new();
    for key in table.foreign_keys.iter().filter(|key| key.column == column) {
        if let Some((name, parent)) = catalog.table_by_id(key.parent) {
            let column = &parent.columns[key.parent_column].name;
            text.push_str(&format!(" REFERENCES {name} ({column})"));
        }
        text.push_str(match key.on_delete {
            OnDelete::Refuse => "",
            OnDelete::Cascade => " ON DELETE CASCADE",
            OnDelete::SetNull => " ON DELETE SET NULL",
        });
    }
    text
}

fn describe_column(column: &Column, is_primary: bool) -> String {
    let mut text = column.name.clone();
    if column.serial {
        text.push_str(" SERIAL");
    } else {
        text.push_str(&format!(" {}", column.data_type));
        if let Some(size) = column.size {
            text.push_str(&format!("({}, {})", size.precision, size.scale));
        }
    }
    if is_primary {
        text.push_str(" PRIMARY KEY");
    } else if column.not_null && !column.serial {
        text.push_str(" NOT NULL");
    }
    match &column.default {
        Default::Now => text.push_str(" DEFAULT NOW()"),
        Default::Value(Value::Null) => {}
        Default::Value(value) => {
            let number = |t: DataType| t.is_number() || t == DataType::Bool;
            let shown = if value.data_type().is_some_and(number) {
                value.to_string()
            } else {
                format!("'{}'", value.to_string().replace('\'', "''"))
            };
            text.push_str(&format!(" DEFAULT {shown}"));
        }
    }
    text
}
