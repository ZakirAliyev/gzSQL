//! The tree the parser builds. It knows nothing about which tables exist.

use std::fmt;

use crate::functions::Function;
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
        if_not_exists: bool,
    },
    CreateIndex {
        name: String,
        table: String,
        column: String,
        unique: bool,
        if_not_exists: bool,
    },
    DropTable {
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
        /// `None` stands for the word DEFAULT.
        rows: Vec<Vec<Option<Expr>>>,
        /// What to return of each new row.
        returning: Option<SelectList>,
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
    Begin,
    Commit,
    Rollback,
    Select(Select),
    /// Shows how the query would run, without running it.
    Explain(Select),
}

#[derive(Debug, PartialEq)]
pub enum TableChange {
    AddColumn(ColumnDef),
    DropColumn(String),
    RenameColumn { from: String, to: String },
    RenameTable(String),
}

/// `None` means `*`.
pub type SelectList = Option<Vec<SelectItem>>;

#[derive(Debug, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub columns: SelectList,
    /// `None` for `SELECT 1`.
    pub from: Option<TableName>,
    pub joins: Vec<Join>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderBy>,
    /// A number or a parameter.
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

/// `SUM(total) AS sum`
#[derive(Debug, PartialEq)]
pub struct SelectItem {
    pub expr: Expr,
    pub alias: Option<String>,
}

/// `users AS u`; without an alias both are the same.
#[derive(Debug, PartialEq)]
pub struct TableName {
    pub table: String,
    pub alias: String,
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

// AND, OR and Math hold lists, not pairs: a condition with thousands of parts
// would otherwise become a tree too deep for the call stack.
#[derive(Debug, PartialEq)]
pub enum Expr {
    Column(ColumnName),
    Literal(Value),
    /// `$1`, while its value is not known yet.
    Parameter(usize),
    Aggregate {
        function: AggregateFunction,
        /// Equal values count once.
        distinct: bool,
        /// Without an argument it is COUNT(*).
        argument: Option<Box<Expr>>,
    },
    /// `a - b + c` is a, then (Subtract, b), then (Add, c).
    Math(Box<Expr>, Vec<(MathOp, Expr)>),
    Call(Function, Vec<Expr>),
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
