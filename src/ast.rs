//! The tree the parser builds. It knows nothing about which tables exist.

use std::fmt;

use crate::functions::Function;
use crate::users::Right;
use crate::value::{DataType, DecimalSize, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub data_type: DataType,
    /// For DECIMAL(10, 2).
    pub size: Option<DecimalSize>,
    pub not_null: bool,
    pub default: Default,
    /// SERIAL: without a value, a row gets the next free number instead.
    pub serial: bool,
}

/// What a row gets when no value is given.
#[derive(Debug, Clone, PartialEq)]
pub enum Default {
    Value(Value),
    /// The time at which the row is added.
    Now,
}

/// A column as written in CREATE TABLE or ALTER TABLE.
#[derive(Debug, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub size: Option<DecimalSize>,
    pub not_null: bool,
    pub default: Option<DefaultDef>,
    pub serial: bool,
    pub key: IndexKind,
    pub references: Option<Reference>,
}

/// `PRIMARY KEY (a, b)` or `UNIQUE (a, b)` in CREATE TABLE.
#[derive(Debug, PartialEq)]
pub struct KeyDef {
    pub kind: IndexKind,
    pub columns: Vec<String>,
}

/// `REFERENCES users (id) ON DELETE CASCADE`
#[derive(Debug, PartialEq)]
pub struct Reference {
    pub table: String,
    /// `None` means the primary key.
    pub column: Option<String>,
    pub on_delete: OnDelete,
}

/// What happens to the rows that refer to a deleted row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OnDelete {
    /// The row cannot be deleted.
    Refuse,
    /// They are deleted too.
    Cascade,
    SetNull,
}

#[derive(Debug, PartialEq)]
pub enum DefaultDef {
    Expr(Expr),
    Now,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IndexKind {
    /// Only for speed.
    Plain,
    /// No two rows have the same value, except NULL.
    Unique,
    /// The same, for the column that identifies a row. It is never NULL.
    Primary,
}

#[derive(Debug, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        keys: Vec<KeyDef>,
        if_not_exists: bool,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
        if_not_exists: bool,
    },
    CreateView {
        name: String,
        columns: Option<Vec<String>>,
        /// The text of the query, which is what gets stored.
        sql: String,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
    AlterTable {
        table: String,
        change: TableChange,
    },
    Insert {
        table: String,
        /// `None` when the statement lists no columns: values go in table order.
        columns: Option<Vec<String>>,
        rows: NewRows,
        /// What to return of each new row.
        returning: Option<Vec<SelectItem>>,
    },
    Update {
        table: String,
        /// Column name and its new value.
        changes: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    CreateUser {
        name: String,
        password: String,
        superuser: bool,
        if_not_exists: bool,
    },
    /// `None` leaves something as it is.
    AlterUser {
        name: String,
        password: Option<String>,
        superuser: Option<bool>,
    },
    DropUser {
        name: String,
        if_exists: bool,
    },
    /// GRANT, or REVOKE if `takes` is set.
    Grant {
        takes: bool,
        rights: Vec<Right>,
        /// Tables and views.
        on: Vec<String>,
        users: Vec<String>,
    },
    Begin,
    Commit,
    Rollback,
    Select(Query),
    /// Shows how the query would run.
    Explain(Query),
    Show(Show),
    /// Writes a copy of the last saved state to a new file.
    Backup(String),
    /// For how many microseconds old versions are kept; see `history`.
    KeepHistory(i64),
    /// Makes the file as small as possible.
    Vacuum,
    /// Forgets a prepared statement, or all. Only the PostgreSQL protocol has
    /// such.
    Deallocate(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Show {
    Tables,
    Users,
    History,
}

impl Statement {
    /// Whether it only reads and returns rows.
    pub fn is_query(&self) -> bool {
        matches!(
            self,
            Statement::Select(_) | Statement::Explain(_) | Statement::Show(_)
        )
    }
}

#[derive(Debug, PartialEq)]
pub enum NewRows {
    /// `None` stands for the word DEFAULT.
    Values(Vec<Vec<Option<Expr>>>),
    Query(Query),
}

#[derive(Debug, PartialEq)]
pub enum TableChange {
    AddColumn(ColumnDef),
    DropColumn(String),
    RenameColumn { from: String, to: String },
    RenameTable(String),
}

/// A whole query, as it stands at the top, in parentheses or in a view.
#[derive(Debug, PartialEq)]
pub struct Query {
    pub with: Vec<With>,
    pub body: QueryBody,
    pub order_by: Vec<OrderBy>,
    /// A number or a parameter.
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

/// `WITH name (columns) AS (query)`
#[derive(Debug, PartialEq)]
pub struct With {
    pub name: String,
    pub columns: Option<Vec<String>>,
    pub query: Query,
}

#[derive(Debug, PartialEq)]
pub enum QueryBody {
    Select(Box<Select>),
    /// In parentheses, with an ORDER BY, LIMIT or WITH of its own.
    Query(Box<Query>),
    /// From left to right, as a list for the same reason as `Expr::Math`.
    Combined(Box<QueryBody>, Vec<(SetOp, QueryBody)>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SetOp {
    UnionAll,
    Union,
    Intersect,
    Except,
}

impl SetOp {
    pub fn name(self) -> &'static str {
        match self {
            SetOp::UnionAll => "UNION ALL",
            SetOp::Union => "UNION",
            SetOp::Intersect => "INTERSECT",
            SetOp::Except => "EXCEPT",
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub columns: Vec<SelectItem>,
    /// `None` for `SELECT 1`.
    pub from: Option<TableName>,
    pub joins: Vec<Join>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
}

#[derive(Debug, PartialEq)]
pub enum SelectItem {
    /// `*`, or `users.*` with a name.
    All(Option<String>),
    /// `SUM(total) AS sum`
    Expr { expr: Expr, alias: Option<String> },
}

/// `users AS u`; without an alias both are the same.
#[derive(Debug, PartialEq)]
pub struct TableName {
    pub table: From,
    pub alias: String,
    /// `AS OF` when. Only for a table or a view.
    pub as_of: Option<Expr>,
}

#[derive(Debug, PartialEq)]
pub enum From {
    /// A table, a view or a name given by WITH.
    Name(String),
    Query(Box<Query>),
}

#[derive(Debug, PartialEq)]
pub struct Join {
    /// LEFT JOIN: keep rows that find no partner.
    pub left: bool,
    pub table: TableName,
    pub on: Expr,
}

#[derive(Debug, PartialEq)]
pub struct OrderBy {
    pub expr: Expr,
    pub descending: bool,
}

/// `id` or `users.id`.
#[derive(Debug, PartialEq)]
pub struct ColumnName {
    pub table: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CompareOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MathOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
}

/// Something written behind a value.
#[derive(Debug, PartialEq)]
pub enum Suffix {
    /// `::INT`; CAST means the same.
    Cast(DataType, Option<DecimalSize>),
    /// `-> 'name'` or `-> 0`, and with `->>` the part becomes TEXT.
    Part { key: Expr, as_text: bool },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AggregateFunction {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

impl AggregateFunction {
    pub fn name(self) -> &'static str {
        match self {
            AggregateFunction::Count => "count",
            AggregateFunction::Sum => "sum",
            AggregateFunction::Avg => "avg",
            AggregateFunction::Min => "min",
            AggregateFunction::Max => "max",
        }
    }
}

impl fmt::Display for AggregateFunction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The functions that can be used with OVER.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowFunction {
    RowNumber,
    Rank,
    DenseRank,
    Ntile,
    Lag,
    Lead,
    FirstValue,
    LastValue,
    Aggregate(AggregateFunction),
}

impl WindowFunction {
    pub fn parse(name: &str) -> Option<WindowFunction> {
        Some(match name {
            "row_number" => WindowFunction::RowNumber,
            "rank" => WindowFunction::Rank,
            "dense_rank" => WindowFunction::DenseRank,
            "ntile" => WindowFunction::Ntile,
            "lag" => WindowFunction::Lag,
            "lead" => WindowFunction::Lead,
            "first_value" => WindowFunction::FirstValue,
            "last_value" => WindowFunction::LastValue,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            WindowFunction::RowNumber => "row_number",
            WindowFunction::Rank => "rank",
            WindowFunction::DenseRank => "dense_rank",
            WindowFunction::Ntile => "ntile",
            WindowFunction::Lag => "lag",
            WindowFunction::Lead => "lead",
            WindowFunction::FirstValue => "first_value",
            WindowFunction::LastValue => "last_value",
            WindowFunction::Aggregate(function) => function.name(),
        }
    }
}

/// `SUM(total) OVER (PARTITION BY user_id ORDER BY day)`
#[derive(Debug, PartialEq)]
pub struct Window {
    pub function: WindowFunction,
    /// Empty for COUNT(*).
    pub values: Vec<Expr>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderBy>,
    pub frame: Option<Frame>,
}

/// `ROWS BETWEEN start AND end`: the rows around the current one to look at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub start: Edge,
    pub end: Edge,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Edge {
    /// UNBOUNDED PRECEDING
    First,
    /// Counted from the current row; rows before it are negative.
    Row(i64),
    /// UNBOUNDED FOLLOWING
    Last,
}

// AND, OR and Math hold lists, not pairs: a condition with thousands of parts
// would otherwise become a tree too deep for the call stack.
#[derive(Debug, PartialEq)]
pub enum Expr {
    Column(ColumnName),
    Literal(Value),
    /// `$1`, while its value is not known yet.
    Parameter(usize),
    /// `NOW()`, the same everywhere in a statement.
    Now,
    /// `CURRENT_DATE`
    Today,
    Aggregate {
        function: AggregateFunction,
        /// Equal values count once.
        distinct: bool,
        /// Without an argument it is COUNT(*).
        argument: Option<Box<Expr>>,
    },
    /// `a - b + c` is a, then (Subtract, b), then (Add, c).
    Math(Box<Expr>, Vec<(MathOp, Expr)>),
    Window(Box<Window>),
    Call(Function, Vec<Expr>),
    /// `(SELECT ...)` as a value.
    Query(Box<Query>),
    Exists(Box<Query>),
    InQuery {
        expr: Box<Expr>,
        query: Box<Query>,
        negated: bool,
    },
    /// From left to right, as a list for the same reason as Math.
    Suffixes(Box<Expr>, Vec<Suffix>),
    Compare(Box<Expr>, CompareOp, Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    In {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    Case {
        /// `CASE x WHEN 1` compares x; `CASE WHEN x = 1` has conditions.
        operand: Option<Box<Expr>>,
        /// What to look for, and the result.
        branches: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
    Not(Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}
