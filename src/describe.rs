//! Answers, without running a statement: which types do its parameters have,
//! and which columns does it return? Network clients ask this in advance. The
//! types come from `Binder`, which also prepares statements to be run.

use std::collections::BTreeMap;

use crate::ast::{Expr, Select, SelectItem, SelectList, Statement, Suffix};
use crate::engine::{Table, find_sources, no_table, scope_of, scope_of_sources};
use crate::error::Result;
use crate::expr::{Binder, column_index};
use crate::value::DataType;

#[derive(Debug, Clone, PartialEq)]
pub struct Description {
    /// `None` where nothing tells the type.
    pub parameters: Vec<Option<DataType>>,
    /// Name and type; `None` for a statement that returns no rows.
    pub columns: Option<Vec<(String, DataType)>>,
}

pub fn describe(
    tables: &BTreeMap<String, Table>,
    statement: &Statement,
    declared: &[Option<DataType>],
) -> Result<Description> {
    let find = |name: &String| tables.get(name).ok_or_else(|| no_table(name));
    let mut binder = Binder::new(&[]);
    binder.parameters = Some(declared.to_vec());
    let columns = match statement {
        Statement::Select(select) => return describe_select(tables, select, binder.parameters),
        Statement::Explain(select) => {
            let mut description = describe_select(tables, select, binder.parameters)?;
            description.columns = Some(vec![("plan".into(), DataType::Text)]);
            return Ok(description);
        }
        Statement::Insert {
            table,
            columns: names,
            rows,
            returning,
        } => {
            let found = find(table)?;
            let columns = &found.columns;
            let targets: Vec<usize> = match names {
                None => (0..columns.len()).collect(),
                Some(names) => names
                    .iter()
                    .map(|n| column_index(n, columns))
                    .collect::<Result<_>>()?,
            };
            for row in rows {
                for (value, i) in row.iter().zip(&targets) {
                    if let Some(value) = value {
                        binder.bind(value)?;
                        binder.note(value, Some(columns[*i].data_type));
                    }
                }
            }
            match returning {
                None => None,
                Some(list) => {
                    let scope = scope_of(table, found);
                    let mut binder = Binder {
                        scope: &scope,
                        aggregates: None,
                        parameters: binder.parameters,
                    };
                    let columns = output(&mut binder, list)?;
                    return Ok(Description {
                        parameters: binder.parameters.unwrap_or_default(),
                        columns: Some(columns),
                    });
                }
            }
        }
        Statement::Update {
            table,
            changes,
            filter,
        } => {
            let found = find(table)?;
            let scope = scope_of(table, found);
            let mut binder = Binder {
                scope: &scope,
                aggregates: None,
                parameters: binder.parameters,
            };
            for (name, value) in changes {
                let i = column_index(name, &found.columns)?;
                binder.bind(value)?;
                binder.note(value, Some(found.columns[i].data_type));
            }
            if let Some(filter) = filter {
                binder.bind_bool(filter)?;
            }
            return Ok(Description {
                parameters: binder.parameters.unwrap_or_default(),
                columns: None,
            });
        }
        Statement::Delete { table, filter } => {
            let scope = scope_of(table, find(table)?);
            let mut binder = Binder {
                scope: &scope,
                aggregates: None,
                parameters: binder.parameters,
            };
            if let Some(filter) = filter {
                binder.bind_bool(filter)?;
            }
            return Ok(Description {
                parameters: binder.parameters.unwrap_or_default(),
                columns: None,
            });
        }
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropTable { .. }
        | Statement::DropIndex { .. }
        | Statement::AlterTable { .. }
        | Statement::Begin
        | Statement::Commit
        | Statement::Rollback => None,
    };
    Ok(Description {
        parameters: binder.parameters.unwrap_or_default(),
        columns,
    })
}

fn describe_select(
    tables: &BTreeMap<String, Table>,
    select: &Select,
    parameters: Option<Vec<Option<DataType>>>,
) -> Result<Description> {
    let sources = find_sources(tables, select)?;
    let scope = scope_of_sources(&sources);
    let mut binder = Binder::new(&scope);
    binder.parameters = parameters;
    // First everything that can tell the type of a parameter.
    for (i, join) in select.joins.iter().enumerate() {
        binder.scope = &scope[..i + 2];
        binder.bind_bool(&join.on)?;
    }
    binder.scope = &scope;
    if let Some(filter) = &select.filter {
        binder.bind_bool(filter)?;
    }
    for expr in &select.group_by {
        binder.bind(expr)?;
    }
    binder.aggregates = Some(Vec::new());
    if let Some(having) = &select.having {
        binder.bind_bool(having)?;
    }
    for item in &select.order_by {
        binder.bind(find_alias(&item.expr, select).unwrap_or(&item.expr))?;
    }
    for count in select.limit.iter().chain(&select.offset) {
        binder.bind(count)?;
        binder.note(count, Some(DataType::Int));
    }
    let columns = output(&mut binder, &select.columns)?;
    Ok(Description {
        parameters: binder.parameters.unwrap_or_default(),
        columns: Some(columns),
    })
}

/// The names and types of the result columns.
fn output(binder: &mut Binder, list: &SelectList) -> Result<Vec<(String, DataType)>> {
    let Some(items) = list else {
        let columns = binder.scope.iter().flat_map(|t| t.columns);
        return Ok(columns.map(|c| (c.name.clone(), c.data_type)).collect());
    };
    let mut columns = Vec::new();
    for item in items {
        let (_, data_type) = binder.bind(&item.expr)?;
        // A bare NULL has no type; TEXT is as good as any.
        columns.push((output_name(item), data_type.unwrap_or(DataType::Text)));
    }
    Ok(columns)
}

/// The heading of a result column.
pub fn output_name(item: &SelectItem) -> String {
    fn name_of(expr: &Expr) -> &str {
        match expr {
            Expr::Column(column) => &column.name,
            Expr::Aggregate { function, .. } => function.name(),
            Expr::Call(function, _) => match function.name() {
                "||" => "expr",
                name => name,
            },
            Expr::Case { .. } => "case",
            // A cast changes the type but not what the value is.
            Expr::Suffixes(expr, suffixes) => match &suffixes[..] {
                [Suffix::Cast(..)] => name_of(expr),
                _ => "expr",
            },
            _ => "expr",
        }
    }
    let name = item.alias.as_deref().unwrap_or_else(|| name_of(&item.expr));
    name.to_string()
}

/// `SELECT SUM(a) AS total ... ORDER BY total`: what `total` stands for.
pub fn find_alias<'a>(expr: &Expr, select: &'a Select) -> Option<&'a Expr> {
    let Expr::Column(column) = expr else {
        return None;
    };
    let mut items = select.columns.iter().flatten();
    let item = items.find(|item| item.alias.as_ref() == Some(&column.name))?;
    column.table.is_none().then_some(&item.expr)
}
