//! Answers, without running a statement: which types do its parameters have,
//! and which columns does it return? Network clients ask this in advance.
//!
//! A parameter gets its type from what it is used with: in `id = $1` it has the
//! type of `id`.

use std::collections::BTreeMap;

use crate::ast::{AggregateFunction, Expr, Select, SelectItem, SelectList, Statement};
use crate::engine::{Table, find_sources, no_table, scope_of, scope_of_sources};
use crate::error::Result;
use crate::expr::{ScopeTable, column_index, number_type, resolve};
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
    let mut types = Types {
        parameters: declared.to_vec(),
    };
    let find = |name: &String| tables.get(name).ok_or_else(|| no_table(name));
    let mut result = None;
    match statement {
        Statement::Select(select) => result = Some(types.select(tables, select)?),
        Statement::Explain(select) => {
            types.select(tables, select)?;
            result = Some(vec![("plan".into(), DataType::Text)]);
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
                        types.visit(value, &[])?;
                        types.note(value, Some(columns[*i].data_type));
                    }
                }
            }
            if let Some(list) = returning {
                result = Some(types.output(list, &scope_of(table, found))?);
            }
        }
        Statement::Update {
            table,
            changes,
            filter,
        } => {
            let found = find(table)?;
            let scope = scope_of(table, found);
            for (name, value) in changes {
                let i = column_index(name, &found.columns)?;
                types.visit(value, &scope)?;
                types.note(value, Some(found.columns[i].data_type));
            }
            types.conditions(filter, &scope)?;
        }
        Statement::Delete { table, filter } => {
            types.conditions(filter, &scope_of(table, find(table)?))?;
        }
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropTable { .. }
        | Statement::DropIndex { .. }
        | Statement::AlterTable { .. }
        | Statement::Begin
        | Statement::Commit
        | Statement::Rollback => {}
    }
    Ok(Description {
        parameters: types.parameters,
        columns: result,
    })
}

struct Types {
    parameters: Vec<Option<DataType>>,
}

impl Types {
    fn select(
        &mut self,
        tables: &BTreeMap<String, Table>,
        select: &Select,
    ) -> Result<Vec<(String, DataType)>> {
        let sources = find_sources(tables, select)?;
        let scope = scope_of_sources(&sources);
        // First everything that can tell the type of a parameter.
        for (i, join) in select.joins.iter().enumerate() {
            self.conditions([&join.on], &scope[..i + 2])?;
        }
        self.conditions(select.filter.iter().chain(&select.having), &scope)?;
        for expr in &select.group_by {
            self.visit(expr, &scope)?;
        }
        for item in &select.order_by {
            self.visit(find_alias(&item.expr, select).unwrap_or(&item.expr), &scope)?;
        }
        for count in select.limit.iter().chain(&select.offset) {
            self.visit(count, &[])?;
            self.note(count, Some(DataType::Int));
        }

        self.output(&select.columns, &scope)
    }

    /// The names and types of the result columns.
    fn output(
        &mut self,
        list: &SelectList,
        scope: &[ScopeTable],
    ) -> Result<Vec<(String, DataType)>> {
        let Some(items) = list else {
            let columns = scope.iter().flat_map(|t| t.columns);
            return Ok(columns.map(|c| (c.name.clone(), c.data_type)).collect());
        };
        let mut columns = Vec::new();
        for item in items {
            let data_type = self.visit(&item.expr, scope)?;
            // A bare NULL has no type; TEXT is as good as any.
            columns.push((output_name(item), data_type.unwrap_or(DataType::Text)));
        }
        Ok(columns)
    }

    fn conditions<'a>(
        &mut self,
        list: impl IntoIterator<Item = &'a Expr>,
        scope: &[ScopeTable],
    ) -> Result<()> {
        for expr in list {
            self.visit(expr, scope)?;
            self.note(expr, Some(DataType::Bool));
        }
        Ok(())
    }

    /// Learns the type of a parameter, unless it is known already.
    fn note(&mut self, expr: &Expr, data_type: Option<DataType>) {
        if let Expr::Parameter(n) = expr {
            let known = &mut self.parameters[n - 1];
            *known = known.or(data_type);
        }
    }

    /// Visits `expr` and what it is compared with.
    fn compared<'a>(
        &mut self,
        expr: &Expr,
        others: impl IntoIterator<Item = &'a Expr>,
        scope: &[ScopeTable],
    ) -> Result<()> {
        let data_type = self.visit(expr, scope)?;
        let mut other_type = None;
        for other in others {
            other_type = number_type(other_type, self.visit(other, scope)?);
            self.note(other, data_type);
        }
        self.note(expr, other_type);
        Ok(())
    }

    /// Visits parts that together make one value, and returns its type.
    fn same_type<'a, I: Iterator<Item = &'a Expr>>(
        &mut self,
        parts: impl Fn() -> I,
        scope: &[ScopeTable],
    ) -> Result<Option<DataType>> {
        let mut data_type = None;
        for part in parts() {
            data_type = number_type(data_type, self.visit(part, scope)?);
        }
        parts().for_each(|part| self.note(part, data_type));
        Ok(data_type)
    }

    /// Returns the type of the expression and learns from its parts. Wrong
    /// types are not reported here but when the statement runs.
    fn visit(&mut self, expr: &Expr, scope: &[ScopeTable]) -> Result<Option<DataType>> {
        let bool_type = Some(DataType::Bool);
        Ok(match expr {
            Expr::Parameter(n) => {
                if self.parameters.len() < *n {
                    self.parameters.resize(*n, None);
                }
                self.parameters[n - 1]
            }
            Expr::Column(name) => Some(resolve(name, scope)?.1),
            Expr::Literal(value) => value.data_type(),
            Expr::Math(first, rest) => {
                let parts = || std::iter::once(&**first).chain(rest.iter().map(|(_, p)| p));
                let data_type = self.same_type(parts, scope)?;
                let data_type = data_type.or(Some(DataType::Float));
                parts().for_each(|part| self.note(part, data_type));
                data_type
            }
            Expr::Compare(left, _, right) => {
                self.compared(left, [&**right], scope)?;
                bool_type
            }
            Expr::IsNull { expr, .. } => {
                self.visit(expr, scope)?;
                bool_type
            }
            Expr::Like { expr, pattern, .. } => {
                for part in [expr, pattern] {
                    self.visit(part, scope)?;
                    self.note(part, Some(DataType::Text));
                }
                bool_type
            }
            Expr::In { expr, list, .. } => {
                self.compared(expr, list.iter(), scope)?;
                bool_type
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.compared(expr, [&**low, &**high], scope)?;
                bool_type
            }
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => {
                let when = branches.iter().map(|(when, _)| when);
                match operand {
                    Some(operand) => self.compared(operand, when, scope)?,
                    None => self.conditions(when, scope)?,
                }
                let results = || {
                    let then = branches.iter().map(|(_, then)| then);
                    then.chain(otherwise.as_deref())
                };
                self.same_type(results, scope)?
            }
            Expr::Not(expr) => {
                self.conditions([&**expr], scope)?;
                bool_type
            }
            Expr::And(parts) | Expr::Or(parts) => {
                self.conditions(parts, scope)?;
                bool_type
            }
            Expr::Aggregate {
                function, argument, ..
            } => {
                let mut data_type = None;
                if let Some(argument) = argument {
                    data_type = self.visit(argument, scope)?;
                }
                match function {
                    AggregateFunction::Count => Some(DataType::Int),
                    AggregateFunction::Avg => Some(DataType::Float),
                    _ => data_type,
                }
            }
        })
    }
}

/// The heading of a result column.
pub fn output_name(item: &SelectItem) -> String {
    match (&item.alias, &item.expr) {
        (Some(alias), _) => alias.clone(),
        (None, Expr::Column(column)) => column.name.clone(),
        (None, Expr::Aggregate { function, .. }) => function.to_string(),
        (None, Expr::Case { .. }) => "case".into(),
        (None, _) => "expr".into(),
    }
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
