//! Queries that are ready to run, and how their parts work together: the rows
//! that `exec` finds go through GROUP BY, the window functions, DISTINCT,
//! ORDER BY and LIMIT, or are combined by UNION and the like.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::rc::Rc;

use crate::ast::{AggregateFunction, CompareOp, SetOp};
use crate::btree;
use crate::codec::{encode_row, is_cut, put_index_key};
use crate::error::{Error, Result};
use crate::exec::{self, ValueRows};
use crate::expr::{Bound, BoundSuffix, Nested, NoQueries, Queries};
use crate::group::{Grouping, Groups, distinct_key};
use crate::pager::Pager;
use crate::plan::{self, Access, Condition, Method, Source, SourceKind, Step, Wish};
use crate::sort::Sorter;
use crate::value::{DataType, Value};
use crate::window::{self, Window};

pub type Row = Vec<Value>;
/// The name and type of each column; `None` is the type of a bare NULL.
pub type Columns = Vec<(String, Option<DataType>)>;
/// Receives each row of a result; `Break` means that no more are needed.
pub type Emit<'a> = dyn FnMut(&mut Pager, Row) -> Result<ControlFlow<()>> + 'a;

/// How many rows a query keeps of its earlier results. The newest result is
/// always kept.
const KEPT_ROWS: usize = 100_000;

/// The largest table for which a query that runs again and again makes an
/// index of its own in memory.
const TEMPORARY_INDEX_ROWS: f64 = 1_000_000.0;

/// A query with what is known about its results. It belongs to one statement,
/// during which the data that it sees does not change.
pub struct Query {
    pub columns: Columns,
    plan: Plan,
    /// In how many places of the statement it stands; more than one only for
    /// views and names given by WITH.
    pub uses: Cell<usize>,
    /// The result for each combination of values from outside.
    results: RefCell<HashMap<Vec<u8>, Rc<Found>>>,
    kept_rows: Cell<usize>,
    estimate: Cell<Option<f64>>,
    /// How often it ran with values from outside.
    runs: Cell<usize>,
    /// For a source and a column of it; see `use_temporary_indexes`.
    temporary: RefCell<HashMap<(usize, usize), Rc<ValueRows>>>,
}

#[derive(Clone)]
pub struct Plan {
    pub body: Body,
    /// For a SELECT, over the same row as its output. Otherwise over the result.
    pub order: Vec<(Bound, bool)>,
    pub limit: Option<usize>,
    pub offset: usize,
}

#[derive(Clone)]
pub enum Body {
    Select(Box<Select>),
    Combined {
        first: Box<Branch>,
        rest: Vec<(SetOp, Branch)>,
    },
}

#[derive(Clone)]
pub struct Branch {
    pub query: Nested,
    /// What each column must become to fit the other branches.
    pub casts: Vec<Option<DataType>>,
}

#[derive(Clone)]
pub struct Select {
    pub sources: Vec<Source>,
    /// For each source that was added by a LEFT JOIN, its ON.
    pub left_on: Vec<Option<Vec<Bound>>>,
    /// WHERE and all other ON.
    pub conditions: Vec<Bound>,
    pub grouping: Option<Grouping>,
    pub having: Option<Bound>,
    pub windows: Vec<Window>,
    pub distinct: bool,
    pub output: Vec<Bound>,
}

/// The result of a query inside another.
pub struct Found {
    pub rows: Vec<Row>,
    /// For IN: the values, and whether NULL is among them.
    values: OnceCell<(HashSet<Vec<u8>>, bool)>,
}

impl Found {
    /// Whether a value is in the only column; `None` is unknown.
    pub fn contains(&self, value: &Value, data_type: Option<DataType>) -> Result<Option<bool>> {
        if self.rows.is_empty() {
            return Ok(Some(false)); // even for NULL
        }
        if *value == Value::Null {
            return Ok(None);
        }
        let (values, has_null) = match self.values.get() {
            Some(values) => values,
            None => {
                let mut values = HashSet::new();
                let mut has_null = false;
                for row in &self.rows {
                    let mut value = row[0].clone();
                    if let Some(data_type) = data_type {
                        value = value.cast(data_type, None)?;
                    }
                    has_null |= value == Value::Null;
                    values.insert(distinct_key(&[value]));
                }
                self.values.get_or_init(|| (values, has_null))
            }
        };
        Ok(if values.contains(&distinct_key(&[value])) {
            Some(true)
        } else {
            (!has_null).then_some(false)
        })
    }
}

impl Queries for Pager {
    fn rows(&mut self, query: &Query, outer: &[Value], max: usize) -> Result<Rc<Found>> {
        let key = encode_row(outer);
        if let Some(found) = query.results.borrow().get(&key) {
            return Ok(found.clone());
        }
        let mut rows = Vec::new();
        run(self, query, outer, max, &mut |_, row| {
            rows.push(row);
            Ok(ControlFlow::Continue(()))
        })?;
        let mut results = query.results.borrow_mut();
        let kept = query.kept_rows.get() + rows.len() + 1;
        if kept > KEPT_ROWS {
            results.clear();
            query.kept_rows.set(rows.len() + 1);
        } else {
            query.kept_rows.set(kept);
        }
        let values = OnceCell::new();
        let found = Rc::new(Found { rows, values });
        results.insert(key, found.clone());
        Ok(found)
    }
}

/// Runs a query and passes on its first `max` rows.
pub fn run(
    pager: &mut Pager,
    query: &Query,
    outer: &[Value],
    max: usize,
    emit: &mut Emit,
) -> Result<()> {
    let Plan {
        body,
        order,
        limit,
        offset,
    } = query.plan.filled(outer);
    let limit = limit.unwrap_or(usize::MAX).min(max);
    if limit == 0 {
        return Ok(());
    }
    let mut result = Collector::new(pager, &order, limit, offset, emit);
    match body {
        Body::Select(mut select) => {
            let needed = limit.saturating_add(offset);
            let mut way = select.prepare(pager, !outer.is_empty(), &order, needed)?;
            if let Way::Rows(plan) = &mut way
                && !outer.is_empty()
            {
                query.runs.set(query.runs.get() + 1);
                if query.runs.get() > 1 {
                    query.use_temporary_indexes(pager, &select.sources, &mut plan.steps)?;
                }
            }
            if let Way::Rows(plan) = &way {
                result.come_sorted_by(plan);
            }
            select.run(pager, &way, &order, &mut result)?;
        }
        Body::Combined { first, rest } => combine(pager, &first, &rest, &mut result)?,
    }
    result.finish(pager)
}

/// Describes how a query would run, one line per step.
pub fn explain(pager: &mut Pager, query: &Query) -> Result<Vec<String>> {
    let mut lines = Vec::new();
    query.explain(pager, &[], "", &mut Vec::new(), &mut lines)?;
    Ok(lines)
}

impl Query {
    pub fn new(columns: Columns, plan: Plan) -> Query {
        Query {
            columns,
            plan,
            uses: Cell::new(1),
            results: RefCell::default(),
            kept_rows: Cell::new(0),
            estimate: Cell::new(None),
            runs: Cell::new(0),
            temporary: RefCell::default(),
        }
    }

    /// In `WHERE t.user_id = u.id` a missing index would mean to read the whole
    /// table for every `u`. So from the second run on, remember where each
    /// value is.
    fn use_temporary_indexes(
        &self,
        pager: &mut Pager,
        sources: &[Source],
        steps: &mut [Step],
    ) -> Result<()> {
        for step in steps {
            let Some(table) = sources[step.source].table() else {
                continue;
            };
            let range = sources[step.source].range();
            let (access, conditions) = match &mut step.method {
                Method::Read(access) => (access, &step.on),
                Method::Hash { access, filter, .. } => (access, &*filter),
                Method::Lookup { .. } => continue,
            };
            let mut equal = conditions.iter().filter_map(|condition| {
                let Bound::Compare(left, CompareOp::Eq, right) = condition else {
                    return None;
                };
                match (&**left, &**right) {
                    (Bound::Column(i), Bound::Literal(value))
                    | (Bound::Literal(value), Bound::Column(i))
                        if range.contains(i) =>
                    {
                        Some((i - range.start, value))
                    }
                    _ => None,
                }
            });
            let (Access::Scan, Some((column, value))) = (&*access, equal.next()) else {
                continue;
            };
            let place = (step.source, column);
            let known = self.temporary.borrow().get(&place).cloned();
            let rows = match known {
                Some(rows) => rows,
                None if btree::estimate_count(pager, table.root)? > TEMPORARY_INDEX_ROWS => {
                    continue;
                }
                None => {
                    let rows = Rc::new(exec::rows_by_value(pager, table, column)?);
                    self.temporary.borrow_mut().insert(place, rows.clone());
                    rows
                }
            };
            let ids = exec::hash_key(value).and_then(|key| rows.get(&key).cloned());
            *access = Access::Rows(ids.unwrap_or_default());
        }
        Ok(())
    }

    fn explain(
        &self,
        pager: &mut Pager,
        outer: &[Value],
        indent: &str,
        shown: &mut Vec<*const Query>,
        lines: &mut Vec<String>,
    ) -> Result<()> {
        let deeper = format!("{indent}  ");
        let mut plan = self.plan.filled(outer);
        let mut is_sorted = plan.order.is_empty();
        let mut is_grouped = true;
        match &mut plan.body {
            Body::Select(select) => {
                let needed = plan.limit.unwrap_or(usize::MAX);
                let needed = needed.saturating_add(plan.offset);
                let steps = match select.prepare(pager, !outer.is_empty(), &plan.order, needed)? {
                    Way::Rows(found) => {
                        is_sorted = found.presorted == plan.order.len();
                        found.steps
                    }
                    Way::Ends(ends) => {
                        // Each reads one end of an index, with the same tables.
                        lines.push(format!("{indent}first or last row of each:"));
                        is_grouped = false;
                        ends.into_iter().flat_map(|end| end.plan.steps).collect()
                    }
                };
                if steps.is_empty() {
                    lines.push(format!("{indent}one row"));
                }
                for (step, line) in steps.iter().zip(plan::describe(&steps, &select.sources)) {
                    lines.push(format!("{indent}{line}"));
                    let SourceKind::Query { query, .. } = &select.sources[step.source].kind else {
                        continue;
                    };
                    let address = Rc::as_ptr(&query.query);
                    if shown.contains(&address) {
                        continue; // it is run once and shown once
                    }
                    shown.push(address);
                    let outer = query.outer_values(&[], &mut NoQueries)?;
                    query.query.explain(pager, &outer, &deeper, shown, lines)?;
                }
                let others = [
                    (select.grouping.is_some() && is_grouped, "group"),
                    (!select.windows.is_empty(), "window functions"),
                    (select.distinct, "distinct"),
                ];
                let others = others.iter().filter(|(used, _)| *used);
                lines.extend(others.map(|(_, what)| format!("{indent}{what}")));
            }
            Body::Combined { first, rest } => {
                let rest = rest.iter();
                let rest = rest.map(|(op, branch)| (op.name().to_lowercase(), branch));
                for (name, branch) in std::iter::once(("first".into(), &**first)).chain(rest) {
                    lines.push(format!("{indent}{name}:"));
                    let outer = branch.query.outer_values(&[], &mut NoQueries)?;
                    let query = &branch.query.query;
                    query.explain(pager, &outer, &deeper, shown, lines)?;
                }
            }
        }
        if !is_sorted {
            lines.push(format!("{indent}sort"));
        }
        Ok(())
    }
}

impl Nested {
    /// The result, if it is there already and the same for every row.
    pub fn known(&self) -> Option<Rc<Found>> {
        let outer = self.outer.iter().map(|expr| match expr {
            Bound::Literal(value) => Some(value.clone()),
            _ => None,
        });
        let key = encode_row(&outer.collect::<Option<Vec<_>>>()?);
        self.query.results.borrow().get(&key).cloned()
    }

    /// About how many rows it has. Its values from outside must be known.
    pub fn estimate(&self, pager: &mut Pager) -> Result<f64> {
        if let Some(found) = self.known() {
            return Ok(found.rows.len() as f64);
        }
        if self.outer.is_empty()
            && let Some(rows) = self.query.estimate.get()
        {
            return Ok(rows);
        }
        let outer = self.outer_values(&[], &mut NoQueries)?;
        let plan = self.query.plan.filled(&outer);
        let mut rows = match plan.body {
            Body::Select(mut select) => {
                let way = select.prepare(pager, false, &[], usize::MAX)?;
                let Way::Rows(found) = way else {
                    return Ok(1.0);
                };
                let rows = found.steps.last().map_or(1.0, |step| step.rows);
                match select.grouping {
                    Some(grouping) if grouping.keys.is_empty() => 1.0,
                    Some(_) => (rows * 0.1).max(1.0), // a guess
                    None => rows,
                }
            }
            Body::Combined { first, rest } => {
                let mut rows = first.query.estimate(pager)?;
                for (op, branch) in &rest {
                    if matches!(op, SetOp::Union | SetOp::UnionAll) {
                        rows += branch.query.estimate(pager)?;
                    }
                }
                rows
            }
        };
        if let Some(limit) = plan.limit {
            rows = rows.min(limit as f64);
        }
        if self.outer.is_empty() {
            self.query.estimate.set(Some(rows));
        }
        Ok(rows)
    }

    /// Adds conditions on the columns of the result, where they can use the
    /// indexes. `takes_conditions` must be true.
    fn with_conditions(&self, conditions: &[Bound]) -> Result<Nested> {
        let outer = self.outer_values(&[], &mut NoQueries)?;
        let mut plan = self.query.plan.filled(&outer);
        match &mut plan.body {
            Body::Select(select) => {
                for condition in conditions {
                    let mut condition = condition.clone();
                    condition.replace(&mut |part| match part {
                        Bound::Column(i) => Some(select.output[*i].clone()),
                        _ => None,
                    });
                    select.conditions.extend(condition.into_parts());
                }
            }
            Body::Combined { first, rest } => {
                let rest = rest.iter_mut().map(|(_, branch)| branch);
                for branch in std::iter::once(&mut **first).chain(rest) {
                    let mut conditions = conditions.to_vec();
                    for condition in &mut conditions {
                        condition.replace(&mut |part| match part {
                            Bound::Column(i) => branch.casts[*i].map(|to| {
                                let cast = vec![BoundSuffix::Cast(to, None)];
                                Bound::Suffixes(Box::new(Bound::Column(*i)), cast)
                            }),
                            _ => None,
                        });
                    }
                    branch.query = branch.query.with_conditions(&conditions)?;
                }
            }
        }
        Ok(Nested {
            query: Rc::new(Query::new(self.query.columns.clone(), plan)),
            outer: Vec::new(),
        })
    }
}

impl Plan {
    /// A copy with the values from outside filled in.
    fn filled(&self, outer: &[Value]) -> Plan {
        let mut plan = self.clone();
        if outer.is_empty() {
            return plan;
        }
        let mut fill = |expr: &mut Bound| {
            expr.replace(&mut |part| match part {
                Bound::Outer(i, _) => Some(Bound::Literal(outer[*i].clone())),
                _ => None,
            });
        };
        plan.order.iter_mut().for_each(|(expr, _)| fill(expr));
        match &mut plan.body {
            Body::Select(select) => {
                for source in &mut select.sources {
                    if let SourceKind::Query { query, .. } = &mut source.kind {
                        query.outer.iter_mut().for_each(&mut fill);
                    }
                }
                let left_on = select.left_on.iter_mut().flatten().flatten();
                left_on.for_each(&mut fill);
                let grouping = select.grouping.iter_mut().flat_map(Grouping::parts_mut);
                grouping.for_each(&mut fill);
                let windows = select.windows.iter_mut().flat_map(Window::parts_mut);
                windows.for_each(&mut fill);
                let others = select.conditions.iter_mut().chain(&mut select.having);
                others.chain(&mut select.output).for_each(&mut fill);
            }
            Body::Combined { first, rest } => {
                let rest = rest.iter_mut().map(|(_, branch)| branch);
                for branch in std::iter::once(&mut **first).chain(rest) {
                    branch.query.outer.iter_mut().for_each(&mut fill);
                }
            }
        }
        plan
    }

    /// Whether a condition on the result can be checked before the result is
    /// made, because it does not change what the remaining rows look like.
    fn takes_conditions(&self) -> bool {
        self.limit.is_none()
            && self.offset == 0
            && match &self.body {
                Body::Select(select) => {
                    !select.sources.is_empty()
                        && select.grouping.is_none()
                        && select.windows.is_empty()
                }
                Body::Combined { first, rest } => {
                    let is_union = |op: &SetOp| matches!(op, SetOp::Union | SetOp::UnionAll);
                    first.query.query.plan.takes_conditions()
                        && rest.iter().all(|(op, branch)| {
                            is_union(op) && branch.query.query.plan.takes_conditions()
                        })
                }
            }
    }
}

impl Select {
    /// Decides how to run it. `is_repeated` tells that the same query runs
    /// again with other values from outside. Of the result in the given order,
    /// only the first `needed` rows count.
    fn prepare(
        &mut self,
        pager: &mut Pager,
        is_repeated: bool,
        order: &[(Bound, bool)],
        needed: usize,
    ) -> Result<Way> {
        let left_on = self.left_on.iter_mut().flatten().flatten();
        for condition in self.conditions.iter_mut().chain(left_on) {
            settle(pager, condition)?;
        }
        for (source, left_on) in self.sources.iter_mut().zip(&mut self.left_on) {
            let range = source.range();
            let SourceKind::Query {
                query,
                is_named,
                keep,
            } = &mut source.kind
            else {
                continue;
            };
            let is_shared = query.query.uses.get() > 1;
            *keep = is_shared || is_repeated;
            if (is_shared && *is_named) || !query.query.plan.takes_conditions() {
                continue;
            }
            // Conditions on this source alone can be checked inside its query.
            // WHERE cannot if a LEFT JOIN may add NULLs after it.
            let conditions = left_on.as_mut().unwrap_or(&mut self.conditions);
            let inside = conditions.extract_if(.., |condition| {
                let (mut own, mut other) = (false, false);
                condition.visit_columns(&mut |i| {
                    own |= range.contains(&i);
                    other |= !range.contains(&i);
                });
                own && !other
            });
            let mut inside: Vec<Bound> = inside.collect();
            if inside.is_empty() {
                continue;
            }
            for condition in &mut inside {
                condition.replace(&mut |part| match part {
                    Bound::Column(i) => Some(Bound::Column(i - range.start)),
                    _ => None,
                });
            }
            *query = query.with_conditions(&inside)?;
            *keep = false;
        }

        if self.grouping.is_some() {
            let plan = self.plan(pager, None)?;
            return self.ends(pager, is_repeated, plan);
        }
        // Only the first columns help, up to the first real expression.
        let columns = order.iter().map_while(|(expr, descending)| match expr {
            Bound::Column(i) => Some((*i, *descending)),
            _ => None,
        });
        let columns: Vec<(usize, bool)> = columns.collect();
        let wish = Wish {
            has_more: columns.len() < order.len(),
            // How many are equal, and left out by DISTINCT, is not known.
            rows: if self.distinct || needed == usize::MAX {
                f64::INFINITY
            } else {
                needed as f64
            },
            columns,
            is_repeated,
        };
        let is_useful = self.windows.is_empty() && !wish.columns.is_empty();
        let plan = self.plan(pager, is_useful.then_some(&wish))?;
        Ok(Way::Rows(plan))
    }

    fn plan(&self, pager: &mut Pager, wish: Option<&Wish>) -> Result<plan::Plan> {
        let list = |conditions: &[Bound]| Condition::list(conditions, &self.sources);
        let left_on = self.left_on.iter().map(|on| on.as_deref().map(list));
        let left_on: Vec<_> = left_on.collect();
        let filter = list(&self.conditions);
        plan::plan(pager, &self.sources, &left_on, &filter, wish)
    }

    /// `SELECT MIN(a), MAX(b)` without GROUP BY needs only the ends of indexes
    /// on `a` and `b`, if there are such.
    fn ends(&self, pager: &mut Pager, is_repeated: bool, usual: plan::Plan) -> Result<Way> {
        let aggregates = match &self.grouping {
            Some(grouping) if grouping.keys.is_empty() => &grouping.aggregates[..],
            _ => &[],
        };
        let mut ends = Vec::new();
        let mut cost = 0.0;
        for aggregate in aggregates {
            let (AggregateFunction::Min | AggregateFunction::Max, Some(Bound::Column(column))) =
                (aggregate.function, &aggregate.argument)
            else {
                return Ok(Way::Rows(usual));
            };
            let wish = Wish {
                columns: vec![(*column, aggregate.function == AggregateFunction::Max)],
                has_more: false,
                rows: 1.0,
                is_repeated,
            };
            // As if it were SELECT a ... WHERE a IS NOT NULL ORDER BY a LIMIT 1.
            let mut select = Select {
                grouping: None,
                having: None,
                windows: Vec::new(),
                distinct: false,
                output: vec![Bound::Column(*column)],
                ..self.clone()
            };
            select.conditions.push(Bound::IsNull {
                expr: Box::new(Bound::Column(*column)),
                negated: true,
            });
            let plan = select.plan(pager, Some(&wish))?;
            cost += plan.cost;
            if plan.presorted == 0 || cost >= usual.cost {
                return Ok(Way::Rows(usual));
            }
            let order = vec![(Bound::Column(*column), wish.columns[0].1)];
            ends.push(End {
                select,
                order,
                plan,
            });
        }
        Ok(if ends.is_empty() {
            Way::Rows(usual)
        } else {
            Way::Ends(ends)
        })
    }

    /// Which columns of the long row any expression reads. `order` is how the
    /// result will be sorted.
    fn used_columns(&self, order: &[(Bound, bool)]) -> Vec<bool> {
        let width = self.sources.iter().map(Source::width).sum();
        let mut used = vec![false; width];
        let mut add = |expr: &Bound| {
            expr.visit_columns(&mut |i| {
                // Behind the long row are the results of window functions.
                if let Some(used) = used.get_mut(i) {
                    *used = true;
                }
            });
        };
        self.conditions.iter().for_each(&mut add);
        self.left_on.iter().flatten().flatten().for_each(&mut add);
        if let Some(grouping) = &self.grouping {
            // Everything after it reads the grouped rows.
            grouping.parts().for_each(&mut add);
        } else {
            self.windows
                .iter()
                .flat_map(Window::parts)
                .for_each(&mut add);
            self.output.iter().for_each(&mut add);
            order.iter().for_each(|(expr, _)| add(expr));
        }
        used
    }

    fn run(
        &self,
        pager: &mut Pager,
        way: &Way,
        order: &[(Bound, bool)],
        result: &mut Collector,
    ) -> Result<()> {
        let Select {
            sources,
            grouping,
            having,
            windows,
            output,
            ..
        } = self;
        let mut seen = self.distinct.then(HashSet::new);
        let mut finish = |pager: &mut Pager, row: &[Value]| {
            let values = output.iter().map(|expr| expr.eval(row, pager));
            let values = values.collect::<Result<Row>>()?;
            if let Some(seen) = &mut seen
                && !seen.insert(distinct_key(&values))
            {
                return Ok(ControlFlow::Continue(()));
            }
            result.add(pager, row, values)
        };

        let used = self.used_columns(order);
        // The window functions need all rows at once.
        let mut waiting: Vec<Row> = Vec::new();
        let steps = match way {
            Way::Rows(plan) => &plan.steps[..],
            Way::Ends(_) => &[],
        };
        if let Some(grouping) = grouping {
            let rows: Vec<Row> = if let Way::Ends(ends) = way {
                let ends = ends.iter().map(|end| end.find(pager));
                vec![ends.collect::<Result<Row>>()?]
            } else {
                let mut groups = Groups::new(grouping);
                exec::run(pager, sources, steps, &used, &mut |pager, row| {
                    groups.add(pager, row)?;
                    Ok(ControlFlow::Continue(()))
                })?;
                groups.finish().collect::<Result<_>>()?
            };
            for row in rows {
                if let Some(having) = having
                    && !having.matches(&row, pager)?
                {
                    continue;
                }
                if !windows.is_empty() {
                    waiting.push(row);
                } else if finish(pager, &row)?.is_break() {
                    break;
                }
            }
        } else if !windows.is_empty() {
            exec::run(pager, sources, steps, &used, &mut |_, row| {
                waiting.push(row.to_vec());
                Ok(ControlFlow::Continue(()))
            })?;
        } else {
            exec::run(pager, sources, steps, &used, &mut finish)?;
        }
        window::add_results(pager, windows, &mut waiting)?;
        for row in waiting {
            if finish(pager, &row)?.is_break() {
                break;
            }
        }
        Ok(())
    }
}

/// How a SELECT finds its rows.
enum Way {
    Rows(plan::Plan),
    /// One row, with the smallest or largest value of some columns.
    Ends(Vec<End>),
}

/// The search for one of them.
struct End {
    select: Select,
    order: Vec<(Bound, bool)>,
    plan: plan::Plan,
}

impl End {
    fn find(&self, pager: &mut Pager) -> Result<Value> {
        let mut found = Value::Null;
        let mut emit = |_: &mut Pager, mut row: Row| {
            found = row.swap_remove(0);
            Ok(ControlFlow::Break(()))
        };
        let mut result = Collector::new(pager, &self.order, 1, 0, &mut emit);
        result.come_sorted_by(&self.plan);
        let (sources, steps) = (&self.select.sources, &self.plan.steps);
        let used = self.select.used_columns(&self.order);
        exec::run(pager, sources, steps, &used, &mut |pager, row| {
            let values = self.select.output.iter().map(|expr| expr.eval(row, pager));
            let values = values.collect::<Result<Row>>()?;
            result.add(pager, row, values)
        })?;
        result.finish(pager)?;
        Ok(found)
    }
}

/// Works out what a condition compares with, if that is the same for all rows,
/// so that an index can look for it.
fn settle(pager: &mut Pager, condition: &mut Bound) -> Result<()> {
    let sides: Vec<&mut Bound> = match condition {
        Bound::Compare(left, _, right) => vec![left, right],
        Bound::In { list, .. } => list.iter_mut().collect(),
        Bound::Between { low, high, .. } => vec![low, high],
        Bound::Like { pattern, .. } => vec![pattern],
        Bound::InQuery { query, .. } => {
            if query.outer.iter().all(Bound::is_fixed) {
                let outer = query.outer_values(&[], pager)?;
                match pager.rows(&query.query, &outer, usize::MAX) {
                    Ok(_) => query.outer = outer.into_iter().map(Bound::Literal).collect(),
                    Err(Error::Query(_)) => {} // only matters if there is a row
                    Err(e) => return Err(e),
                }
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    for side in sides {
        if !matches!(side, Bound::Literal(_)) && side.is_fixed() {
            match side.eval(&[], pager) {
                Ok(value) => *side = Bound::Literal(value),
                Err(Error::Query(_)) => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

// ---- UNION, INTERSECT and EXCEPT ----

fn combine(
    pager: &mut Pager,
    first: &Branch,
    rest: &[(SetOp, Branch)],
    result: &mut Collector,
) -> Result<()> {
    if rest.iter().all(|(op, _)| *op == SetOp::UnionAll) {
        // Nothing has to wait for the other rows.
        for branch in std::iter::once(first).chain(rest.iter().map(|(_, branch)| branch)) {
            let mut done = false;
            branch.run(pager, &mut |pager, row| {
                let flow = result.add_row(pager, row)?;
                done = flow.is_break();
                Ok(flow)
            })?;
            if done {
                break;
            }
        }
        return Ok(());
    }

    let mut rows = first.rows(pager)?;
    // The keys of `rows`, while they are known to be different.
    let mut keys: Option<HashSet<Vec<u8>>> = None;
    for (op, branch) in rest {
        let mut next = branch.rows(pager)?;
        match op {
            SetOp::UnionAll => {
                rows.append(&mut next);
                keys = None;
            }
            SetOp::Union => {
                let mut known = keys.take().unwrap_or_else(|| keep_different(&mut rows));
                next.retain(|row| known.insert(distinct_key(row)));
                rows.append(&mut next);
                keys = Some(known);
            }
            SetOp::Intersect | SetOp::Except => {
                let wanted = *op == SetOp::Intersect;
                let others: HashSet<_> = next.iter().map(|row| distinct_key(row)).collect();
                rows.retain(|row| others.contains(&distinct_key(row)) == wanted);
                keys = Some(keep_different(&mut rows));
            }
        }
    }
    for row in rows {
        if result.add_row(pager, row)?.is_break() {
            break;
        }
    }
    Ok(())
}

/// Removes rows that are equal to an earlier one.
fn keep_different(rows: &mut Vec<Row>) -> HashSet<Vec<u8>> {
    let mut keys = HashSet::new();
    rows.retain(|row| keys.insert(distinct_key(row)));
    keys
}

impl Branch {
    fn run(&self, pager: &mut Pager, emit: &mut Emit) -> Result<()> {
        let outer = self.query.outer_values(&[], &mut NoQueries)?;
        run(
            pager,
            &self.query.query,
            &outer,
            usize::MAX,
            &mut |pager, mut row| {
                for (value, cast) in row.iter_mut().zip(&self.casts) {
                    if let Some(data_type) = cast {
                        *value = std::mem::replace(value, Value::Null).cast(*data_type, None)?;
                    }
                }
                emit(pager, row)
            },
        )
    }

    fn rows(&self, pager: &mut Pager) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        self.run(pager, &mut |_, row| {
            rows.push(row);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(rows)
    }
}

// ---- ORDER BY and LIMIT ----

/// Puts the result in order and cuts it to its limit. Rows that are in order
/// already, or need none, are passed on at once.
struct Collector<'a> {
    order: &'a [(Bound, bool)],
    descending: Vec<bool>,
    /// The rows come sorted by this many of the values in `order`, but of
    /// texts only the first `text_limit` bytes count.
    presorted: usize,
    text_limit: usize,
    /// What the rows in `sorter` have in common if `presorted` is not 0.
    group: Vec<u8>,
    /// Rows that wait for others.
    sorter: Sorter,
    limit: usize,
    offset: usize,
    /// How many rows had their final place so far.
    seen: usize,
    emit: &'a mut Emit<'a>,
}

impl<'a> Collector<'a> {
    fn new(
        pager: &Pager,
        order: &'a [(Bound, bool)],
        limit: usize,
        offset: usize,
        emit: &'a mut Emit<'a>,
    ) -> Collector<'a> {
        let descending: Vec<bool> = order.iter().map(|(_, descending)| *descending).collect();
        let wanted = limit.saturating_add(offset);
        Collector {
            order,
            presorted: 0,
            text_limit: 0,
            group: Vec::new(),
            sorter: Sorter::new(&descending, wanted, pager.sort_memory()),
            descending,
            limit,
            offset,
            seen: 0,
            emit,
        }
    }

    fn come_sorted_by(&mut self, plan: &plan::Plan) {
        self.presorted = plan.presorted;
        self.text_limit = plan.text_limit;
    }

    /// For a row that is its own result.
    fn add_row(&mut self, pager: &mut Pager, row: Row) -> Result<ControlFlow<()>> {
        if self.order.is_empty() {
            return self.pass_on(pager, row);
        }
        self.add(pager, &row.clone(), row)
    }

    /// `row` is what ORDER BY refers to, `values` the result.
    fn add(&mut self, pager: &mut Pager, row: &[Value], values: Row) -> Result<ControlFlow<()>> {
        if self.order.is_empty() {
            return self.pass_on(pager, values);
        }
        let keys = self.order.iter().map(|(expr, _)| expr.eval(row, pager));
        let keys = keys.collect::<Result<Row>>()?;
        if self.presorted > 0 {
            let mut group = Vec::new();
            // Behind a text that was cut, the order of the others says nothing.
            let mut is_exact = true;
            for key in &keys[..self.presorted] {
                put_index_key(&mut group, key, self.text_limit);
                if is_cut(key, self.text_limit - 1) {
                    is_exact = false;
                    break;
                }
            }
            if group != self.group {
                if self.pass_on_sorted(pager)?.is_break() {
                    return Ok(ControlFlow::Break(()));
                }
                self.group = group;
            }
            if is_exact && self.presorted == self.order.len() {
                return self.pass_on(pager, values);
            }
        }
        self.sorter.add(pager, keys, values)?;
        Ok(ControlFlow::Continue(()))
    }

    /// Takes the next row of the result in its final order.
    fn pass_on(&mut self, pager: &mut Pager, values: Row) -> Result<ControlFlow<()>> {
        self.seen += 1;
        if self.seen > self.offset && (self.emit)(pager, values)?.is_break() {
            return Ok(ControlFlow::Break(()));
        }
        Ok(if self.seen >= self.limit.saturating_add(self.offset) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    }

    /// Does the same with all that wait.
    fn pass_on_sorted(&mut self, pager: &mut Pager) -> Result<ControlFlow<()>> {
        if self.sorter.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }
        // How many rows can still end up in the result or before it.
        let wanted = self.limit.saturating_add(self.offset) - self.seen;
        let next = Sorter::new(&self.descending, wanted, pager.sort_memory());
        let mut sorted = std::mem::replace(&mut self.sorter, next).finish(pager)?;
        while let Some((_, values)) = sorted.next(pager)? {
            if self.pass_on(pager, values)?.is_break() {
                return Ok(ControlFlow::Break(()));
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    fn finish(mut self, pager: &mut Pager) -> Result<()> {
        let _ = self.pass_on_sorted(pager)?;
        Ok(())
    }
}
