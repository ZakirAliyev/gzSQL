//! Prepares statements to be run: finds the columns that names stand for and
//! checks types, once, before any row is read.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use crate::ast::{
    self, AggregateFunction, ColumnName, Expr, From, MathOp, OrderBy, QueryBody, SelectItem, SetOp,
    Suffix, TableName, WindowFunction,
};
use crate::catalog::{Catalog, Table};
use crate::datetime;
use crate::error::{Error, Result};
use crate::expr::{Bound, BoundSuffix, Nested, NoQueries, math_type};
use crate::functions::{Function, Kind};
use crate::group::{Aggregate, Grouping};
use crate::history;
use crate::pager::{PageId, Version};
use crate::parser::{MAX_QUERIES, parse_query};
use crate::plan::{MAX_TABLES, Source, SourceKind};
use crate::query::{Body, Branch, Columns, Plan, Query, Select};
use crate::users::{Access, Right};
use crate::value::{DataType, Value, common_type};
use crate::window::Window;

/// A table whose columns can be named in an expression.
struct ScopeTable {
    name: String,
    columns: Vec<(String, DataType)>,
}

/// One query around the expression that is being bound.
#[derive(Default)]
struct Level {
    /// The columns of these, one after the other, make the long row.
    tables: Vec<ScopeTable>,
    /// The aggregates found so far, or `None` where they are not allowed.
    aggregates: Option<Vec<Aggregate>>,
    /// The same for window functions.
    windows: Option<Vec<Window>>,
    /// What the query needs from the one around it; see `Nested`.
    outer: Vec<Bound>,
}

impl Level {
    /// Finds a column's position in the long row, and its type.
    fn find(&self, name: &ColumnName) -> Result<Option<(usize, DataType)>> {
        let mut found = None;
        let mut position = 0;
        for table in &self.tables {
            let searched = name.table.as_ref().is_none_or(|t| *t == table.name);
            for (column, data_type) in &table.columns {
                if searched && *column == name.name {
                    if found.is_some() {
                        let name = &name.name;
                        return Err(Error::Query(if self.tables.len() > 1 {
                            format!("column \"{name}\" is in several tables; write table.{name}")
                        } else {
                            format!("there are several columns \"{name}\"")
                        }));
                    }
                    found = Some((position, *data_type));
                }
                position += 1;
            }
        }
        Ok(found)
    }
}

/// The body of a query, its ORDER BY, and its columns.
type BoundBody = (Body, Vec<(Bound, bool)>, Columns);

/// An old catalog, and its root.
type Then = (PageId, Arc<Catalog>);

pub struct Binder<'a> {
    now_catalog: &'a Catalog,
    /// Where to look up old versions. It must stay while the query runs.
    pub version: Option<Arc<Version>>,
    /// What is used instead of `now_catalog` at this place, inside an old view.
    then: Option<Then>,
    /// The old versions so far, by the time that was asked for.
    past: HashMap<i64, Then>,
    /// What the user may read. Inside a view it is everything.
    access: Access<'a>,
    /// What NOW() gives.
    now: i64,
    /// While a statement is described but not run: what is known about the
    /// types of `$1`, `$2` and so on. A parameter gets its type from what it is
    /// used with: in `id = $1` it has the type of `id`.
    pub parameters: Option<Vec<Option<DataType>>>,
    /// From the outermost query to the one being bound.
    levels: Vec<Level>,
    /// The names given by WITH; later ones hide earlier ones.
    named: Vec<(String, Rc<Query>)>,
    /// The views used so far. Each is bound once, however often it is used.
    views: HashMap<(Option<PageId>, String), Rc<Query>>,
    /// Queries around this place, also those of views.
    depth: usize,
}

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a Catalog, access: Access<'a>) -> Binder<'a> {
        Binder {
            now_catalog: catalog,
            version: None,
            then: None,
            past: HashMap::new(),
            access,
            now: datetime::now(),
            parameters: None,
            levels: Vec::new(),
            named: Vec::new(),
            views: HashMap::new(),
            depth: 0,
        }
    }

    fn catalog(&self) -> &Catalog {
        match &self.then {
            Some((_, catalog)) => catalog,
            None => self.now_catalog,
        }
    }

    /// Finds the version that an AS OF means. `None` while a statement is only
    /// described and the time is a parameter.
    fn version_at(&mut self, as_of: &Expr) -> Result<Option<Then>> {
        // It cannot use columns, as it is the same for the whole table.
        let levels = std::mem::take(&mut self.levels);
        let bound = self.bind(as_of);
        self.levels = levels;
        let (bound, data_type) = bound?;
        self.note(as_of, Some(DataType::Timestamp));
        let is_time = |t| matches!(t, DataType::Date | DataType::Timestamp | DataType::Text);
        if let Some(wrong) = data_type.filter(|t| !is_time(*t)) {
            return Err(Error::Query(format!("AS OF needs a time, got {wrong}")));
        }
        let value = bound.eval(&[], &mut NoQueries)?;
        let time = match value.cast(DataType::Timestamp, None)? {
            Value::Timestamp(time) => time,
            _ if self.parameters.is_some() => return Ok(None),
            _ => return Err(Error::Query("AS OF needs a time, got NULL".into())),
        };
        if let Some(known) = self.past.get(&time) {
            return Ok(Some(known.clone()));
        }
        let Some(version) = &self.version else {
            return Err(Error::Query("AS OF cannot be used here".into()));
        };
        let (root, catalog) = history::catalog_at(version, time)?;
        let found = (root, Arc::new(catalog));
        self.past.insert(time, found.clone());
        Ok(Some(found))
    }

    /// Makes the columns of one table known, for statements that are not
    /// queries.
    pub fn use_table(&mut self, name: &str, table: &Table) {
        let columns = table.columns.iter();
        let mut level = Level::default();
        level.tables.push(ScopeTable {
            name: name.to_string(),
            columns: columns.map(|c| (c.name.clone(), c.data_type)).collect(),
        });
        self.levels.push(level);
    }

    fn resolve(&mut self, name: &ColumnName) -> Result<(Bound, DataType)> {
        for depth in (0..self.levels.len()).rev() {
            let Some((position, data_type)) = self.levels[depth].find(name)? else {
                continue;
            };
            let mut bound = Bound::Column(position);
            // Every query in between hands the value on to the next.
            for level in &mut self.levels[depth + 1..] {
                let known = level.outer.iter().position(|outer| *outer == bound);
                let i = known.unwrap_or_else(|| {
                    level.outer.push(bound);
                    level.outer.len() - 1
                });
                bound = Bound::Outer(i, data_type);
            }
            return Ok((bound, data_type));
        }
        if let Some(table) = &name.table {
            let mut tables = self.levels.iter().flat_map(|level| &level.tables);
            if !tables.any(|t| t.name == *table) {
                return Err(Error::Query(format!("no table \"{table}\" in this query")));
            }
        }
        Err(Error::Query(format!("no column \"{}\"", name.name)))
    }

    // ---- queries ----

    /// Binds a query that stands alone.
    pub fn bind_query(&mut self, query: &ast::Query) -> Result<Rc<Query>> {
        let levels = std::mem::take(&mut self.levels);
        let nested = self.bind_nested(query, None)?;
        self.levels = levels;
        Ok(nested.query)
    }

    /// Binds a query inside the current one. `names` replaces those of its
    /// columns.
    fn bind_nested(&mut self, query: &ast::Query, names: Option<&[String]>) -> Result<Nested> {
        self.bind_level(|binder| {
            let mut query = binder.query(query)?;
            if let Some(names) = names {
                if names.len() != query.columns.len() {
                    return Err(Error::Query(format!(
                        "{} names for {} columns",
                        names.len(),
                        query.columns.len()
                    )));
                }
                for (column, name) in query.columns.iter_mut().zip(names) {
                    column.0.clone_from(name);
                }
            }
            Ok(query)
        })
    }

    fn bind_level(&mut self, bind: impl FnOnce(&mut Self) -> Result<Query>) -> Result<Nested> {
        if self.depth == MAX_QUERIES {
            return Err(Error::Query("queries are nested too deeply".into()));
        }
        self.depth += 1;
        self.levels.push(Level::default());
        let query = Rc::new(bind(self)?);
        let level = self.levels.pop().unwrap_or_default();
        self.depth -= 1;
        let outer = level.outer;
        Ok(Nested { query, outer })
    }

    fn query(&mut self, query: &ast::Query) -> Result<Query> {
        let known = self.named.len();
        for with in &query.with {
            if self.named[known..]
                .iter()
                .any(|(name, _)| *name == with.name)
            {
                return Err(Error::Query(format!("\"{}\" is in WITH twice", with.name)));
            }
            // It cannot use columns from outside, so that it can be shared.
            let levels = std::mem::take(&mut self.levels);
            let nested = self.bind_nested(&with.query, with.columns.as_deref())?;
            self.levels = levels;
            self.named.push((with.name.clone(), nested.query));
        }
        let bound = self.body(
            &query.body,
            &query.order_by,
            query.limit.as_ref(),
            query.offset.as_ref(),
        )?;
        self.named.truncate(known);
        Ok(bound)
    }

    fn body(
        &mut self,
        body: &QueryBody,
        order_by: &[OrderBy],
        limit: Option<&Expr>,
        offset: Option<&Expr>,
    ) -> Result<Query> {
        let limit = self.row_count(limit)?;
        let offset = self.row_count(offset)?.unwrap_or(0);
        let (body, order, columns) = match body {
            QueryBody::Select(select) => self.select(select, order_by)?,
            QueryBody::Query(_) => self.combined(body, &[], order_by)?,
            QueryBody::Combined(first, rest) => self.combined(first, rest, order_by)?,
        };
        let plan = Plan {
            body,
            order,
            limit,
            offset,
        };
        Ok(Query::new(columns, plan))
    }

    /// The value of LIMIT or OFFSET.
    fn row_count(&mut self, expr: Option<&Expr>) -> Result<Option<usize>> {
        match expr {
            None => Ok(None),
            Some(Expr::Literal(Value::Int(n))) if *n >= 0 => {
                Ok(Some(usize::try_from(*n).unwrap_or(usize::MAX)))
            }
            Some(expr @ Expr::Parameter(_)) => {
                self.bind(expr)?;
                self.note(expr, Some(DataType::Int));
                Ok(None)
            }
            Some(_) => Err(Error::Query(
                "LIMIT and OFFSET need a number that is not negative".into(),
            )),
        }
    }

    /// Binds queries joined by UNION and the like.
    fn combined(
        &mut self,
        first: &QueryBody,
        rest: &[(SetOp, QueryBody)],
        order_by: &[OrderBy],
    ) -> Result<BoundBody> {
        let mut bind = |body: &QueryBody| {
            self.bind_level(|binder| match body {
                QueryBody::Query(query) => binder.query(query),
                body => binder.body(body, &[], None, None),
            })
        };
        let first = bind(first)?;
        let mut columns = first.query.columns.clone();
        let mut parts = Vec::new();
        for (op, body) in rest {
            let part = bind(body)?;
            let (expected, found) = (columns.len(), part.query.columns.len());
            if expected != found {
                return Err(Error::Query(format!(
                    "{} needs queries with equally many columns, got {expected} and {found}",
                    op.name()
                )));
            }
            for ((name, a), (_, b)) in columns.iter_mut().zip(&part.query.columns) {
                if let (Some(a), Some(b)) = (*a, *b)
                    && !a.widens_to(b)
                    && !b.widens_to(a)
                {
                    return Err(Error::Query(format!(
                        "{}: column \"{name}\" cannot be both {a} and {b}",
                        op.name()
                    )));
                }
                *a = common_type(*a, *b);
            }
            parts.push((*op, part));
        }
        let branch = |query: Nested| {
            let types = query.query.columns.iter().zip(&columns);
            let casts = types.map(|((_, from), (_, to))| if from == to { None } else { *to });
            let casts = casts.collect();
            Branch { query, casts }
        };
        let parts = parts.into_iter();
        let body = Body::Combined {
            first: Box::new(branch(first)),
            rest: parts.map(|(op, part)| (op, branch(part))).collect(),
        };

        // ORDER BY sees only the columns of the result.
        let level = self.level();
        level.tables = vec![scope_table("", &columns)];
        let mut order = Vec::new();
        for item in order_by {
            let expr = not_fixed(self.bind(&item.expr)?.0, "ORDER BY")?;
            order.push((expr, item.descending));
        }
        Ok((body, order, columns))
    }

    fn level(&mut self) -> &mut Level {
        if self.levels.is_empty() {
            self.levels.push(Level::default());
        }
        let last = self.levels.len() - 1;
        &mut self.levels[last]
    }

    fn select(&mut self, select: &ast::Select, order_by: &[OrderBy]) -> Result<BoundBody> {
        let mut sources = Vec::new();
        let mut left_on = Vec::new();
        let mut conditions = Vec::new();
        let from = select.from.iter().map(|table| (table, None));
        let joins = select.joins.iter().map(|join| (&join.table, Some(join)));
        for (table, join) in from.chain(joins) {
            let source = self.source(table, &sources)?;
            let columns: Columns = (0..source.width()).map(|i| source.column(i)).collect();
            let name = &source.name;
            self.level().tables.push(scope_table(name, &columns));
            sources.push(source);
            // ON sees only the tables up to its own.
            let on = match join {
                None => Vec::new(),
                Some(join) => self.bind_bool(&join.on)?.into_parts(),
            };
            if join.is_some_and(|join| join.left) {
                left_on.push(Some(on));
            } else {
                left_on.push(None);
                conditions.extend(on);
            }
        }
        if let Some(filter) = &select.filter {
            conditions.extend(self.bind_bool(filter)?.into_parts());
        }
        let mut keys = Vec::new();
        for expr in &select.group_by {
            keys.push(not_fixed(self.bind(expr)?.0, "GROUP BY")?);
        }

        self.level().aggregates = Some(Vec::new());
        let mut having = match &select.having {
            Some(having) => Some(self.bind_bool(having)?),
            None => None,
        };
        self.level().windows = Some(Vec::new());
        let (mut columns, mut output) = (Columns::new(), Vec::new());
        let mut aliases = Vec::new();
        for item in &select.columns {
            if let SelectItem::Expr { alias, .. } = item {
                aliases.push((alias.as_ref(), output.len()));
            }
            let (names, values) = self.output(std::slice::from_ref(item))?;
            columns.extend(names);
            output.extend(values);
        }
        let mut order = Vec::new();
        for item in order_by {
            // `SELECT SUM(a) AS total ... ORDER BY total`
            let alias = match &item.expr {
                Expr::Column(column) if column.table.is_none() => {
                    let mut aliases = aliases.iter();
                    aliases.find(|(alias, _)| *alias == Some(&column.name))
                }
                _ => None,
            };
            let expr = match alias {
                Some((_, i)) => output[*i].clone(),
                None => not_fixed(self.bind(&item.expr)?.0, "ORDER BY")?,
            };
            order.push((expr, item.descending));
        }
        if select.distinct && order.iter().any(|(expr, _)| !output.contains(expr)) {
            return Err(Error::Query(
                "with DISTINCT, ORDER BY can only use what is selected".into(),
            ));
        }

        let level = self.level();
        let aggregates = level.aggregates.take().unwrap_or_default();
        let mut windows = level.windows.take().unwrap_or_default();
        let is_grouped = !keys.is_empty() || !aggregates.is_empty() || having.is_some();
        let tables = level.tables.iter();
        let names: Vec<&String> = tables
            .flat_map(|t| t.columns.iter().map(|c| &c.0))
            .collect();
        let order_exprs = order.iter_mut().map(|(expr, _)| expr);
        let mut late: Vec<&mut Bound> = output.iter_mut().chain(order_exprs).collect();
        late.extend(&mut having);
        late.extend(windows.iter_mut().flat_map(Window::parts_mut));
        let mut width = names.len();
        let mut grouping = None;
        if is_grouped {
            width = keys.len() + aggregates.len();
            let found = Grouping { keys, aggregates };
            for expr in &mut late {
                found.rewrite(expr, &names)?;
            }
            grouping = Some(found);
        }
        // The results of window functions stand behind everything else.
        for expr in late {
            expr.replace(&mut |part| match part {
                Bound::Window(i) => Some(Bound::Column(width + i)),
                _ => None,
            });
        }
        let body = Body::Select(Box::new(Select {
            sources,
            left_on,
            conditions,
            grouping,
            having,
            windows,
            distinct: select.distinct,
            output,
        }));
        Ok((body, order, columns))
    }

    /// Finds what a name in FROM stands for. `before` are the ones before it.
    fn source(&mut self, table: &TableName, before: &[Source]) -> Result<Source> {
        let alias = &table.alias;
        if before.iter().any(|s| s.name == *alias) {
            return Err(Error::Query(format!(
                "\"{alias}\" is in the query twice; give one an alias, as in {alias} x"
            )));
        }
        if before.len() == MAX_TABLES {
            return Err(Error::Query(format!(
                "a query can use at most {MAX_TABLES} tables"
            )));
        }
        let nested = |query: &Rc<Query>, is_named| {
            query.uses.set(query.uses.get() + 1);
            SourceKind::Query {
                query: Nested {
                    query: query.clone(),
                    outer: Vec::new(),
                },
                is_named,
                keep: false,
            }
        };
        let kind = match &table.table {
            From::Query(query) => {
                // It cannot see the other tables of this FROM.
                let hidden = std::mem::take(&mut self.level().tables);
                let query = self.bind_nested(query, None)?;
                self.level().tables = hidden;
                query.query.uses.set(1);
                SourceKind::Query {
                    query,
                    is_named: false,
                    keep: false,
                }
            }
            From::Name(name) => {
                let mut named = self.named.iter().rev();
                let query = named.find(|(known, _)| known == name);
                if let Some((_, query)) = query
                    && table.as_of.is_none()
                {
                    nested(query, true)
                } else {
                    let around = self.then.clone();
                    if let Some(as_of) = &table.as_of
                        && let Some(then) = self.version_at(as_of)?
                    {
                        self.then = Some(then);
                    }
                    // The rights are those of now.
                    let kind = if let Some(view) = self.catalog().views.get(name) {
                        self.access.check(Right::Select, view.id, name)?;
                        nested(&self.view(name)?, false)
                    } else {
                        let table = self.catalog().table(name)?;
                        self.access.check(Right::Select, table.id, name)?;
                        SourceKind::Table(table.clone())
                    };
                    self.then = around;
                    kind
                }
            }
        };
        Ok(Source {
            name: alias.clone(),
            offset: before.last().map_or(0, |s| s.range().end),
            kind,
        })
    }

    /// Binds a view, unless that was done before.
    pub fn view(&mut self, name: &str) -> Result<Rc<Query>> {
        let key = (self.then.as_ref().map(|then| then.0), name.to_string());
        if let Some(query) = self.views.get(&key) {
            return Ok(query.clone());
        }
        let Some(view) = self.catalog().views.get(name).cloned() else {
            return Err(Error::Query(format!("no view \"{name}\"")));
        };
        // Nothing of the query around it is visible inside.
        let levels = std::mem::take(&mut self.levels);
        let named = std::mem::take(&mut self.named);
        let access = std::mem::replace(&mut self.access, Access::All);
        let bound = parse_query(&view.sql)
            .and_then(|query| self.bind_nested(&query, view.columns.as_deref()));
        let bound = bound.map_err(|e| match e {
            Error::Query(m) | Error::Syntax(m) => Error::Query(format!("view \"{name}\": {m}")),
            other => other,
        })?;
        self.levels = levels;
        self.named = named;
        self.access = access;
        self.views.insert(key, bound.query.clone());
        Ok(bound.query)
    }

    /// Binds what SELECT or RETURNING lists: the names and types, and the values.
    pub fn output(&mut self, items: &[SelectItem]) -> Result<(Columns, Vec<Bound>)> {
        let mut columns = Vec::new();
        let mut values = Vec::new();
        for item in items {
            match item {
                SelectItem::Expr { expr, alias } => {
                    let (bound, data_type) = self.bind(expr)?;
                    let name = alias.as_deref().unwrap_or_else(|| output_name(expr));
                    columns.push((name.to_string(), data_type));
                    values.push(bound);
                }
                SelectItem::All(wanted) => {
                    let mut position = 0;
                    let mut found = false;
                    for table in &self.level().tables {
                        let all = wanted.as_ref().is_none_or(|name| *name == table.name);
                        found |= all;
                        for (name, data_type) in &table.columns {
                            if all {
                                columns.push((name.clone(), Some(*data_type)));
                                values.push(Bound::Column(position));
                            }
                            position += 1;
                        }
                    }
                    if !found {
                        return Err(Error::Query(match wanted {
                            Some(name) => format!("no table \"{name}\" in this query"),
                            None => "* needs a table in FROM".into(),
                        }));
                    }
                }
            }
        }
        Ok((columns, values))
    }

    /// Binds a query that gives values, so it must have one column.
    fn bind_list(&mut self, query: &ast::Query) -> Result<(Nested, Option<DataType>)> {
        let nested = self.bind_nested(query, None)?;
        match &nested.query.columns[..] {
            [(_, data_type)] => {
                let data_type = *data_type;
                Ok((nested, data_type))
            }
            columns => Err(Error::Query(format!(
                "a query used as a value must have one column, this one has {}",
                columns.len()
            ))),
        }
    }

    fn bind_in_query(&mut self, expr: &Expr, query: &ast::Query, negated: bool) -> Result<Bound> {
        let (mut bound, mut data_type) = self.bind(expr)?;
        let (query, found) = self.bind_list(query)?;
        self.note(expr, found);
        read_quoted(&mut bound, &mut data_type, found)?;
        if let (Some(a), Some(b)) = (data_type, found)
            && !a.comparable(b)
        {
            return Err(Error::Query(format!("cannot compare {a} with {b}")));
        }
        let common = common_type(data_type, found);
        if let (Some(from), Some(to)) = (data_type, common)
            && from != to
        {
            let cast = vec![BoundSuffix::Cast(to, None)];
            bound = Bound::Suffixes(Box::new(bound), cast);
        }
        Ok(Bound::InQuery {
            expr: Box::new(bound),
            query,
            data_type: common.filter(|_| common != found),
            negated,
        })
    }

    fn bind_window(&mut self, window: &ast::Window) -> Result<(Bound, Option<DataType>)> {
        let function = window.function;
        let name = function.name();
        // While they are taken out, one inside this one is an error.
        let taken = self.levels.last_mut().and_then(|l| l.windows.take());
        let Some(mut windows) = taken else {
            return Err(Error::Query(format!(
                "{name} with OVER can only be used in SELECT and ORDER BY, and not inside another"
            )));
        };
        let (least, most) = match function {
            WindowFunction::RowNumber | WindowFunction::Rank | WindowFunction::DenseRank => (0, 0),
            WindowFunction::Lag | WindowFunction::Lead => (1, 3),
            WindowFunction::Aggregate(AggregateFunction::Count) => (0, 1),
            _ => (1, 1),
        };
        if window.values.len() < least || window.values.len() > most {
            return Err(Error::Query(format!(
                "{name} cannot have {} values",
                window.values.len()
            )));
        }
        let int = Some(DataType::Int);
        let mut values = Vec::new();
        let data_type = match (function, &window.values[..]) {
            (WindowFunction::Lag | WindowFunction::Lead, [value, rest @ ..]) => {
                let default = rest.get(1);
                let (mut same, data_type) =
                    self.bind_same(name, std::iter::once(value).chain(default))?;
                if let Some(distance) = rest.first() {
                    same.insert(1, self.bind_int(distance, name)?);
                }
                values = same;
                data_type
            }
            (WindowFunction::Ntile, [count]) => {
                values.push(self.bind_int(count, name)?);
                int
            }
            (_, [value]) => {
                let (bound, data_type) = self.bind(value)?;
                values.push(bound);
                match function {
                    WindowFunction::Aggregate(function) => aggregate_type(function, data_type)?,
                    _ => data_type,
                }
            }
            _ => int, // the others count
        };
        let mut partition = Vec::new();
        for expr in &window.partition_by {
            partition.push(not_fixed(self.bind(expr)?.0, "PARTITION BY")?);
        }
        let mut order = Vec::new();
        for item in &window.order_by {
            let expr = not_fixed(self.bind(&item.expr)?.0, "ORDER BY")?;
            order.push((expr, item.descending));
        }
        let window = Window {
            function,
            values,
            partition,
            order,
            frame: window.frame,
        };
        // The same one in SELECT and ORDER BY is worked out once.
        let known = windows.iter().position(|w| *w == window);
        let i = known.unwrap_or(windows.len());
        if known.is_none() {
            windows.push(window);
        }
        self.level().windows = Some(windows);
        Ok((Bound::Window(i), data_type))
    }

    fn bind_int(&mut self, expr: &Expr, name: &str) -> Result<Bound> {
        self.bind_typed(expr, DataType::Int, |data_type| {
            format!("{name} needs INT, got {data_type}")
        })
    }

    // ---- expressions ----

    /// Returns the type too; `None` is the type of a bare NULL.
    pub fn bind(&mut self, expr: &Expr) -> Result<(Bound, Option<DataType>)> {
        let bool_type = Some(DataType::Bool);
        Ok(match expr {
            Expr::Column(name) => {
                let (bound, data_type) = self.resolve(name)?;
                (bound, Some(data_type))
            }
            Expr::Literal(v) => (Bound::Literal(v.clone()), v.data_type()),
            Expr::Parameter(n) => {
                let Some(parameters) = &mut self.parameters else {
                    return Err(Error::Query(format!("no value for ${n}")));
                };
                if parameters.len() < *n {
                    parameters.resize(*n, None);
                }
                (Bound::Literal(Value::Null), parameters[n - 1])
            }
            Expr::Now => {
                let value = Value::Timestamp(self.now);
                (Bound::Literal(value), Some(DataType::Timestamp))
            }
            Expr::Today => {
                let value = Value::Date(datetime::date_of(self.now));
                (Bound::Literal(value), Some(DataType::Date))
            }
            Expr::Query(query) => {
                let (query, data_type) = self.bind_list(query)?;
                (Bound::Query(query), data_type)
            }
            Expr::Exists(query) => (Bound::Exists(self.bind_nested(query, None)?), bool_type),
            Expr::InQuery {
                expr,
                query,
                negated,
            } => (self.bind_in_query(expr, query, *negated)?, bool_type),
            Expr::Window(window) => self.bind_window(window)?,
            Expr::Aggregate {
                function,
                distinct,
                argument,
            } => self.bind_aggregate(*function, *distinct, argument.as_deref())?,
            Expr::Math(first, rest) => self.bind_math(first, rest)?,
            Expr::Call(function, values) => self.bind_call(*function, values)?,
            Expr::Suffixes(expr, suffixes) => self.bind_suffixes(expr, suffixes)?,
            Expr::Compare(left, op, right) => {
                let (left, right) = self.bind_compared(left, [&**right])?;
                let right = right
                    .into_iter()
                    .next()
                    .unwrap_or(Bound::Literal(Value::Null));
                (
                    Bound::Compare(Box::new(left), *op, Box::new(right)),
                    bool_type,
                )
            }
            Expr::IsNull { expr, negated } => {
                let expr = Box::new(self.bind(expr)?.0);
                let negated = *negated;
                (Bound::IsNull { expr, negated }, bool_type)
            }
            Expr::Like {
                expr,
                pattern,
                negated,
            } => (
                Bound::Like {
                    expr: Box::new(self.bind_text(expr)?),
                    pattern: Box::new(self.bind_text(pattern)?),
                    negated: *negated,
                },
                bool_type,
            ),
            Expr::In {
                expr,
                list,
                negated,
            } => {
                let (expr, list) = self.bind_compared(expr, list)?;
                let bound = Bound::In {
                    expr: Box::new(expr),
                    list,
                    negated: *negated,
                };
                (bound, bool_type)
            }
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let (expr, bounds) = self.bind_compared(expr, [&**low, &**high])?;
                let mut bounds = bounds.into_iter().map(Box::new);
                let null = || Box::new(Bound::Literal(Value::Null));
                let bound = Bound::Between {
                    expr: Box::new(expr),
                    low: bounds.next().unwrap_or_else(null),
                    high: bounds.next().unwrap_or_else(null),
                    negated: *negated,
                };
                (bound, bool_type)
            }
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => {
                let when = branches.iter().map(|(when, _)| when);
                let (operand, when) = match operand {
                    None => (
                        None,
                        when.map(|w| self.bind_bool(w)).collect::<Result<_>>()?,
                    ),
                    Some(operand) => {
                        let (operand, when) = self.bind_compared(operand, when)?;
                        (Some(Box::new(operand)), when)
                    }
                };
                let null = Expr::Literal(Value::Null);
                let results = branches.iter().map(|(_, then)| then);
                let results = results.chain([otherwise.as_deref().unwrap_or(&null)]);
                let (mut then, data_type) = self.bind_same("CASE", results)?;
                let otherwise = then.pop().unwrap_or(Bound::Literal(Value::Null));
                let case = Bound::Case {
                    operand,
                    branches: when.into_iter().zip(then).collect(),
                    otherwise: Box::new(otherwise),
                };
                (case, data_type)
            }
            Expr::Not(e) => (Bound::Not(Box::new(self.bind_bool(e)?)), bool_type),
            Expr::And(parts) => (Bound::And(self.bind_all(parts)?), bool_type),
            Expr::Or(parts) => (Bound::Or(self.bind_all(parts)?), bool_type),
        })
    }

    /// Learns the type of a parameter, unless it is known already.
    pub fn note(&mut self, expr: &Expr, data_type: Option<DataType>) {
        if let (Expr::Parameter(n), Some(parameters)) = (expr, &mut self.parameters)
            && let Some(known) = parameters.get_mut(n - 1)
        {
            *known = known.or(data_type);
        }
    }

    /// Binds a value and what it is compared with.
    fn bind_compared<'e>(
        &mut self,
        expr: &Expr,
        others: impl IntoIterator<Item = &'e Expr>,
    ) -> Result<(Bound, Vec<Bound>)> {
        let (mut bound, mut data_type) = self.bind(expr)?;
        let mut other_type = None;
        let mut list = Vec::new();
        for other in others {
            let (mut value, mut value_type) = self.bind(other)?;
            self.note(other, data_type);
            read_quoted(&mut bound, &mut data_type, value_type)?;
            read_quoted(&mut value, &mut value_type, data_type)?;
            if let (Some(a), Some(b)) = (data_type, value_type)
                && !a.comparable(b)
            {
                return Err(Error::Query(format!("cannot compare {a} with {b}")));
            }
            other_type = common_type(other_type, value_type);
            list.push(value);
        }
        self.note(expr, other_type);
        Ok((bound, list))
    }

    /// Binds values of which one will be the result, so that they get one type.
    fn bind_same<'e>(
        &mut self,
        place: &str,
        values: impl IntoIterator<Item = &'e Expr>,
    ) -> Result<(Vec<Bound>, Option<DataType>)> {
        let mut list = Vec::new();
        for expr in values {
            let (bound, data_type) = self.bind(expr)?;
            list.push((expr, bound, data_type));
        }
        let types = || list.iter().filter_map(|(_, _, data_type)| *data_type);
        // A text in quotes becomes a date if the others are dates.
        let quoted = types().find(|t| t.is_quoted());
        for (_, bound, data_type) in &mut list {
            read_quoted(bound, data_type, quoted)?;
        }
        let types = list.iter().map(|(_, _, data_type)| *data_type);
        let common = types.fold(None, common_type);
        let mut result = Vec::new();
        for (expr, bound, data_type) in list {
            self.note(expr, common);
            match (data_type, common) {
                (Some(from), Some(to)) if from != to => {
                    if !from.widens_to(to) {
                        return Err(Error::Query(format!(
                            "{place} cannot give both {to} and {from}"
                        )));
                    }
                    let cast = vec![BoundSuffix::Cast(to, None)];
                    result.push(Bound::Suffixes(Box::new(bound), cast));
                }
                _ => result.push(bound),
            }
        }
        Ok((result, common))
    }

    fn bind_math(
        &mut self,
        first: &Expr,
        rest: &[(MathOp, Expr)],
    ) -> Result<(Bound, Option<DataType>)> {
        let (first_bound, mut data_type) = self.bind(first)?;
        check_math(data_type)?;
        let mut bound = Vec::new();
        let mut has_date = data_type == Some(DataType::Date);
        for (op, part) in rest {
            let (value, part_type) = self.bind(part)?;
            check_math(part_type)?;
            has_date |= part_type == Some(DataType::Date);
            data_type = math_type(data_type, *op, part_type)?;
            bound.push((*op, value));
        }
        let wanted = if has_date {
            DataType::Int // a number of days
        } else {
            data_type.unwrap_or(DataType::Float)
        };
        for part in std::iter::once(first).chain(rest.iter().map(|(_, part)| part)) {
            self.note(part, Some(wanted));
        }
        // Two NULLs give a NULL, which still needs a type for the client.
        let data_type = data_type.or(Some(DataType::Float));
        Ok((Bound::Math(Box::new(first_bound), bound), data_type))
    }

    fn bind_call(
        &mut self,
        function: Function,
        values: &[Expr],
    ) -> Result<(Bound, Option<DataType>)> {
        let kinds = function.kinds(values.len())?;
        if kinds[0] == Kind::Same {
            let (bound, data_type) = self.bind_same(function.name(), values)?;
            return Ok((Bound::Call(function, bound, data_type), data_type));
        }
        let mut list = Vec::new();
        let mut types = Vec::new();
        for (expr, kind) in values.iter().zip(kinds) {
            let (mut bound, mut data_type) = self.bind(expr)?;
            match kind {
                Kind::Time => {
                    read_quoted(&mut bound, &mut data_type, Some(DataType::Date))?;
                }
                Kind::Json => {
                    read_quoted(&mut bound, &mut data_type, Some(DataType::Json))?;
                }
                _ => {}
            }
            if let Some(found) = data_type
                && !kind.accepts(found)
            {
                return Err(Error::Query(format!(
                    "{} needs {}, got {found}",
                    function.name(),
                    kind.name()
                )));
            }
            self.note(expr, kind.usual_type());
            list.push(bound);
            types.push(data_type);
        }
        let is_text = |t: &Option<DataType>| t.is_none_or(|t| t == DataType::Text);
        if function == Function::Join && !types.iter().any(is_text) {
            return Err(Error::Query("|| needs TEXT on one side".into()));
        }
        let data_type = function.result_type(&types);
        Ok((Bound::Call(function, list, data_type), data_type))
    }

    fn bind_suffixes(
        &mut self,
        expr: &Expr,
        suffixes: &[Suffix],
    ) -> Result<(Bound, Option<DataType>)> {
        let (mut bound, mut data_type) = self.bind(expr)?;
        let mut list = Vec::new();
        for (i, suffix) in suffixes.iter().enumerate() {
            match suffix {
                Suffix::Cast(to, size) => {
                    if i == 0 {
                        self.note(expr, Some(*to));
                    }
                    if let Some(from) = data_type
                        && !from.casts_to(*to)
                    {
                        return Err(Error::Query(format!("{from} cannot become {to}")));
                    }
                    data_type = Some(*to);
                    list.push(BoundSuffix::Cast(*to, *size));
                }
                Suffix::Part { key, as_text } => {
                    if i == 0 {
                        self.note(expr, Some(DataType::Json));
                        read_quoted(&mut bound, &mut data_type, Some(DataType::Json))?;
                    }
                    if let Some(other) = data_type
                        && other != DataType::Json
                    {
                        return Err(Error::Query(format!("-> needs JSON, got {other}")));
                    }
                    let (key_bound, key_type) = self.bind(key)?;
                    if !matches!(key_type, None | Some(DataType::Text | DataType::Int)) {
                        return Err(Error::Query(
                            "-> needs a name or a position in a list".into(),
                        ));
                    }
                    self.note(key, Some(DataType::Text));
                    let (key, as_text) = (key_bound, *as_text);
                    data_type = Some(if as_text {
                        DataType::Text
                    } else {
                        DataType::Json
                    });
                    list.push(BoundSuffix::Part { key, as_text });
                }
            }
        }
        let mut bound = Bound::Suffixes(Box::new(bound), list);
        // `DATE '2026-12-14'` is a fixed value, which an index can look for.
        if self.parameters.is_none() && bound.is_fixed() && !bound.has_query() {
            bound = Bound::Literal(bound.eval(&[], &mut NoQueries)?);
        }
        Ok((bound, data_type))
    }

    fn bind_text(&mut self, expr: &Expr) -> Result<Bound> {
        self.bind_typed(expr, DataType::Text, |data_type| {
            format!("LIKE needs TEXT, got {data_type}")
        })
    }

    /// Binds a condition.
    pub fn bind_bool(&mut self, expr: &Expr) -> Result<Bound> {
        self.bind_typed(expr, DataType::Bool, |data_type| {
            format!("a condition must be BOOL, this one is {data_type}")
        })
    }

    /// Binds a value that must have the type `wanted`.
    fn bind_typed(
        &mut self,
        expr: &Expr,
        wanted: DataType,
        complaint: impl Fn(DataType) -> String,
    ) -> Result<Bound> {
        let (bound, data_type) = self.bind(expr)?;
        match data_type {
            Some(other) if other != wanted => Err(Error::Query(complaint(other))),
            _ => {
                self.note(expr, Some(wanted));
                Ok(bound)
            }
        }
    }

    fn bind_all(&mut self, parts: &[Expr]) -> Result<Vec<Bound>> {
        parts.iter().map(|p| self.bind_bool(p)).collect()
    }

    fn bind_aggregate(
        &mut self,
        function: AggregateFunction,
        distinct: bool,
        argument: Option<&Expr>,
    ) -> Result<(Bound, Option<DataType>)> {
        // While it is taken out, an aggregate inside this one is an error.
        let taken = self.levels.last_mut().and_then(|l| l.aggregates.take());
        let Some(mut aggregates) = taken else {
            return Err(Error::Query(format!(
                "{function} cannot be used here; to filter groups, use HAVING"
            )));
        };
        let (argument, argument_type) = match argument {
            None => (None, None),
            Some(expr) => {
                let (bound, data_type) = self.bind(expr)?;
                // By the rules of SQL it would belong to the query outside,
                // which surprises most people. So do not guess.
                let mut uses_own = false;
                bound.visit_columns(&mut |_| uses_own = true);
                if !uses_own && bound.uses_outer() {
                    return Err(Error::Query(format!(
                        "{function} must use a column of its own query"
                    )));
                }
                (Some(bound), data_type)
            }
        };
        let data_type = aggregate_type(function, argument_type)?;
        let aggregate = Aggregate {
            function,
            distinct,
            argument,
        };
        // The same one in SELECT and ORDER BY is worked out once.
        let known = aggregates.iter().position(|a| *a == aggregate);
        let i = known.unwrap_or(aggregates.len());
        if known.is_none() {
            aggregates.push(aggregate);
        }
        if let Some(level) = self.levels.last_mut() {
            level.aggregates = Some(aggregates);
        }
        Ok((Bound::Aggregate(i), data_type))
    }
}

fn aggregate_type(
    function: AggregateFunction,
    argument: Option<DataType>,
) -> Result<Option<DataType>> {
    let adds = matches!(function, AggregateFunction::Sum | AggregateFunction::Avg);
    if let Some(other) = argument
        && adds
        && !other.is_number()
    {
        return Err(Error::Query(format!(
            "{function} needs a number, got {other}"
        )));
    }
    Ok(match function {
        AggregateFunction::Count => Some(DataType::Int),
        AggregateFunction::Avg if argument == Some(DataType::Decimal) => argument,
        AggregateFunction::Avg => Some(DataType::Float),
        _ => argument,
    })
}

/// Dates and the like can only be written as text in quotes. Where one is
/// expected, such a text becomes it: in `day > '2026-12-14'`.
fn read_quoted(
    bound: &mut Bound,
    data_type: &mut Option<DataType>,
    wanted: Option<DataType>,
) -> Result<()> {
    let (Bound::Literal(Value::Text(text)), Some(mut wanted)) = (&*bound, wanted) else {
        return Ok(());
    };
    if !wanted.is_quoted() {
        return Ok(());
    }
    if wanted == DataType::Date && !datetime::is_plain_date(text) {
        wanted = DataType::Timestamp; // do not lose the time
    }
    let value = Value::Text(text.clone()).cast(wanted, None)?;
    *bound = Bound::Literal(value);
    *data_type = Some(wanted);
    Ok(())
}

fn check_math(data_type: Option<DataType>) -> Result<()> {
    match data_type {
        Some(DataType::Timestamp) => Err(Error::Query(
            "cannot calculate with TIMESTAMP; use DATE_ADD or DATE_DIFF".into(),
        )),
        Some(other) if !other.is_number() && other != DataType::Date => {
            Err(Error::Query(format!("cannot calculate with {other}")))
        }
        _ => Ok(()),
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

fn scope_table(name: &str, columns: &Columns) -> ScopeTable {
    let columns = columns.iter();
    ScopeTable {
        name: name.to_string(),
        // A bare NULL has no type; TEXT is as good as any.
        columns: columns
            .map(|(name, data_type)| (name.clone(), data_type.unwrap_or(DataType::Text)))
            .collect(),
    }
}

/// The heading of a result column without AS.
fn output_name(expr: &Expr) -> &str {
    match expr {
        Expr::Column(column) => &column.name,
        Expr::Aggregate { function, .. } => function.name(),
        Expr::Window(window) => window.function.name(),
        Expr::Call(function, _) => match function.name() {
            "||" => "expr",
            name => name,
        },
        Expr::Case { .. } => "case",
        Expr::Exists(_) => "exists",
        // A cast changes the type but not what the value is.
        Expr::Suffixes(expr, suffixes) => match &suffixes[..] {
            [Suffix::Cast(..)] => output_name(expr),
            _ => "expr",
        },
        _ => "expr",
    }
}
