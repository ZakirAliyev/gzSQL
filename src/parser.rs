//! Recursive descent parser: one function per grammar rule, and operator
//! precedence comes from which function calls which (OR -> AND -> NOT -> compare -> + - -> * /).

use crate::ast::{
    AggregateFunction, ColumnDef, ColumnName, CompareOp, DefaultDef, Expr, IndexKind, Join, MathOp,
    OrderBy, Select, SelectItem, SelectList, Statement, Suffix, TableChange, TableName,
};
use crate::datetime::{self, Part};
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::functions::Function;
use crate::lexer::{Token, tokenize};
use crate::value::{DataType, DecimalSize, Value};

/// Deeper nesting is refused, since each level uses call stack.
const MAX_DEPTH: usize = 200;

const RESERVED: &[&str] = &[
    "and",
    "case",
    "create",
    "current_date",
    "current_timestamp",
    "distinct",
    "false",
    "from",
    "insert",
    "into",
    "is",
    "not",
    "null",
    "or",
    "select",
    "table",
    "true",
    "values",
    "where",
];

/// Words that may follow a table in FROM, so they are not read as its alias.
/// They are not reserved: a column may still be called `order`.
const AFTER_TABLE: &[&str] = &[
    "group", "having", "inner", "join", "left", "limit", "on", "order",
];

/// Parses one statement. `None` when the text is only spaces or comments.
pub fn parse(sql: &str) -> Result<Option<Statement>> {
    parse_with(sql, None)
}

/// The same for a statement with `$1`, `$2` and so on. With `None` they stay
/// parameters, which is enough to check and describe the statement.
pub fn parse_with(sql: &str, parameters: Option<&[Value]>) -> Result<Option<Statement>> {
    let mut parser = Parser {
        tokens: tokenize(sql)?,
        parameters,
        now: datetime::now(),
        in_default: false,
        pos: 0,
        depth: 0,
    };
    if matches!(parser.peek(), None | Some(Token::Semicolon)) && parser.tokens.len() <= 1 {
        return Ok(None);
    }
    let statement = parser.statement()?;
    parser.eat(&Token::Semicolon);
    match parser.peek() {
        None => Ok(Some(statement)),
        Some(_) => Err(parser.unexpected("end of statement")),
    }
}

struct Parser<'a> {
    tokens: Vec<Token>,
    parameters: Option<&'a [Value]>,
    /// NOW() is the same everywhere in a statement.
    now: i64,
    in_default: bool,
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn statement(&mut self) -> Result<Statement> {
        if self.eat_word("create") {
            if self.eat_word("table") {
                self.create_table()
            } else if self.eat_word("unique") {
                self.expect_word("index")?;
                self.create_index(true)
            } else if self.eat_word("index") {
                self.create_index(false)
            } else {
                Err(self.unexpected("TABLE or INDEX"))
            }
        } else if self.eat_word("drop") {
            self.drop()
        } else if self.eat_word("alter") {
            self.alter_table()
        } else if self.eat_word("insert") {
            self.insert()
        } else if self.eat_word("select") {
            self.select().map(Statement::Select)
        } else if self.eat_word("explain") {
            self.expect_word("select")?;
            self.select().map(Statement::Explain)
        } else if self.eat_word("update") {
            self.update()
        } else if self.eat_word("delete") {
            self.delete()
        } else if self.eat_word("begin") {
            self.eat_transaction_word();
            Ok(Statement::Begin)
        } else if self.eat_word("start") {
            self.expect_word("transaction")?;
            Ok(Statement::Begin)
        } else if self.eat_word("commit") {
            self.eat_transaction_word();
            Ok(Statement::Commit)
        } else if self.eat_word("rollback") {
            self.eat_transaction_word();
            Ok(Statement::Rollback)
        } else {
            Err(self.unexpected("a statement such as SELECT or INSERT"))
        }
    }

    /// `COMMIT TRANSACTION` and `COMMIT WORK` mean the same as `COMMIT`.
    fn eat_transaction_word(&mut self) {
        let _ = self.eat_word("transaction") || self.eat_word("work");
    }

    fn create_table(&mut self) -> Result<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.name()?;
        self.expect(Token::LParen, "(")?;
        let columns = self.comma_list(Self::column_def)?;
        self.expect(Token::RParen, ")")?;
        Ok(Statement::CreateTable {
            name,
            columns,
            if_not_exists,
        })
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        let found = self.eat_word("if");
        if found {
            self.expect_word("not")?;
            self.expect_word("exists")?;
        }
        Ok(found)
    }

    fn if_exists(&mut self) -> Result<bool> {
        let found = self.eat_word("if");
        if found {
            self.expect_word("exists")?;
        }
        Ok(found)
    }

    fn column_def(&mut self) -> Result<ColumnDef> {
        // Other databases allow `PRIMARY KEY (a, b)` after the columns.
        if (self.peek_word(0, "primary") && self.peek_word(1, "key"))
            || (self.peek_word(0, "unique")
                && self.tokens.get(self.pos + 1) == Some(&Token::LParen))
        {
            return Err(Error::Syntax(
                "write PRIMARY KEY or UNIQUE after the type of its column".into(),
            ));
        }
        let name = self.name()?;
        let serial = self.eat_word("serial");
        let (data_type, size) = if serial {
            (DataType::Int, None)
        } else {
            self.data_type()?
        };
        let mut column = ColumnDef {
            name,
            data_type,
            size,
            not_null: serial,
            default: None,
            serial,
            key: IndexKind::Plain,
        };
        loop {
            if self.eat_word("not") {
                self.expect_word("null")?;
                column.not_null = true;
            } else if self.eat_word("primary") {
                self.expect_word("key")?;
                column.key = IndexKind::Primary;
                column.not_null = true;
            } else if self.eat_word("unique") {
                if column.key == IndexKind::Plain {
                    column.key = IndexKind::Unique;
                }
            } else if !serial && column.default.is_none() && self.eat_word("default") {
                column.default = Some(self.default_value()?);
            } else {
                return Ok(column);
            }
        }
    }

    fn default_value(&mut self) -> Result<DefaultDef> {
        if self.now()?.is_some() {
            return Ok(DefaultDef::Now);
        }
        self.in_default = true;
        // Not `or_expr`: the NOT of a following NOT NULL is not part of it.
        let value = self.joined()?;
        self.in_default = false;
        Ok(DefaultDef::Expr(value))
    }

    /// Reads `NOW()`, `CURRENT_TIMESTAMP` or `CURRENT_DATE`.
    fn now(&mut self) -> Result<Option<Value>> {
        let is_now = self.peek_word(0, "now")
            && self.tokens.get(self.pos + 1) == Some(&Token::LParen)
            && self.tokens.get(self.pos + 2) == Some(&Token::RParen);
        let value = if is_now {
            self.pos += 2;
            Value::Timestamp(self.now)
        } else if self.peek_word(0, "current_timestamp") {
            Value::Timestamp(self.now)
        } else if self.peek_word(0, "current_date") {
            Value::Date(datetime::date_of(self.now))
        } else {
            return Ok(None);
        };
        self.pos += 1;
        if self.in_default {
            // It would be worked out once, when the table is created.
            return Err(Error::Syntax(
                "the current time must be alone in a DEFAULT".into(),
            ));
        }
        Ok(Some(value))
    }

    fn drop(&mut self) -> Result<Statement> {
        if self.eat_word("table") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            Ok(Statement::DropTable { name, if_exists })
        } else if self.eat_word("index") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            Ok(Statement::DropIndex { name, if_exists })
        } else {
            Err(self.unexpected("TABLE or INDEX"))
        }
    }

    fn alter_table(&mut self) -> Result<Statement> {
        self.expect_word("table")?;
        let table = self.name()?;
        let change = if self.eat_word("add") {
            self.eat_word("column");
            TableChange::AddColumn(self.column_def()?)
        } else if self.eat_word("drop") {
            self.eat_word("column");
            TableChange::DropColumn(self.name()?)
        } else if self.eat_word("rename") {
            if self.eat_word("to") {
                TableChange::RenameTable(self.name()?)
            } else {
                self.eat_word("column");
                let from = self.name()?;
                self.expect_word("to")?;
                let to = self.name()?;
                TableChange::RenameColumn { from, to }
            }
        } else {
            return Err(self.unexpected("ADD, DROP or RENAME"));
        };
        Ok(Statement::AlterTable { table, change })
    }

    fn create_index(&mut self, unique: bool) -> Result<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.name()?;
        self.expect_word("on")?;
        let table = self.name()?;
        self.expect(Token::LParen, "(")?;
        let column = self.name()?;
        self.expect(Token::RParen, ")")?;
        Ok(Statement::CreateIndex {
            name,
            table,
            column,
            unique,
            if_not_exists,
        })
    }

    fn insert(&mut self) -> Result<Statement> {
        self.expect_word("into")?;
        let table = self.name()?;
        let columns = if self.eat(&Token::LParen) {
            let names = self.comma_list(Self::name)?;
            self.expect(Token::RParen, ")")?;
            Some(names)
        } else {
            None
        };
        self.expect_word("values")?;
        let rows = self.comma_list(|p| {
            p.expect(Token::LParen, "(")?;
            let row = p.comma_list(|p| {
                if p.eat_word("default") {
                    Ok(None)
                } else {
                    p.or_expr().map(Some)
                }
            })?;
            p.expect(Token::RParen, ")")?;
            Ok(row)
        })?;
        let returning = if self.eat_word("returning") {
            Some(self.select_list()?)
        } else {
            None
        };
        Ok(Statement::Insert {
            table,
            columns,
            rows,
            returning,
        })
    }

    fn select_list(&mut self) -> Result<SelectList> {
        if self.eat(&Token::Star) {
            return Ok(None);
        }
        let items = self.comma_list(|p| {
            let expr = p.or_expr()?;
            let alias = if p.eat_word("as") {
                Some(p.name()?)
            } else {
                None
            };
            Ok(SelectItem { expr, alias })
        })?;
        Ok(Some(items))
    }

    fn select(&mut self) -> Result<Select> {
        let distinct = self.eat_word("distinct");
        let columns = self.select_list()?;
        // Programs send `SELECT 1` to see if the database answers.
        let from = if columns.is_some() && !self.eat_word("from") {
            None
        } else {
            if columns.is_none() {
                self.expect_word("from")?;
            }
            Some(self.table_name()?)
        };
        let mut joins = Vec::new();
        while from.is_some()
            && let Some(left) = self.join_kind()?
        {
            let table = self.table_name()?;
            self.expect_word("on")?;
            let on = self.or_expr()?;
            joins.push(Join { left, table, on });
        }
        let filter = if from.is_some() { self.filter()? } else { None };
        let mut group_by = Vec::new();
        if self.eat_word("group") {
            self.expect_word("by")?;
            group_by = self.comma_list(Self::or_expr)?;
        }
        let having = if self.eat_word("having") {
            Some(self.or_expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
        if self.eat_word("order") {
            self.expect_word("by")?;
            order_by = self.comma_list(|p| {
                let expr = p.or_expr()?;
                let descending = p.eat_word("desc");
                if !descending {
                    p.eat_word("asc");
                }
                Ok(OrderBy { expr, descending })
            })?;
        }
        let mut limit = None;
        let mut offset = None;
        if self.eat_word("limit") {
            limit = Some(self.row_count()?);
            if self.eat_word("offset") {
                offset = Some(self.row_count()?);
            }
        }
        Ok(Select {
            distinct,
            columns,
            from,
            joins,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    /// Reads `[INNER] JOIN` or `LEFT [OUTER] JOIN`; true means LEFT.
    fn join_kind(&mut self) -> Result<Option<bool>> {
        if self.eat_word("join") {
            return Ok(Some(false));
        }
        let left = self.eat_word("left");
        if left {
            self.eat_word("outer");
        } else if !self.eat_word("inner") {
            return Ok(None);
        }
        self.expect_word("join")?;
        Ok(Some(left))
    }

    fn table_name(&mut self) -> Result<TableName> {
        let table = self.name()?;
        let has_alias = self.eat_word("as")
            || match self.peek() {
                Some(Token::QuotedName(_)) => true,
                Some(Token::Word(w)) => !is_reserved(w) && !contains(AFTER_TABLE, w),
                _ => false,
            };
        let alias = if has_alias {
            self.name()?
        } else {
            table.clone()
        };
        Ok(TableName { table, alias })
    }

    fn column_name(&mut self) -> Result<ColumnName> {
        let first = self.name()?;
        Ok(if self.eat(&Token::Dot) {
            ColumnName {
                table: Some(first),
                name: self.name()?,
            }
        } else {
            ColumnName {
                table: None,
                name: first,
            }
        })
    }

    fn row_count(&mut self) -> Result<Expr> {
        match self.peek() {
            Some(Token::Parameter(_)) => self.operand(),
            Some(Token::Number(digits)) if digits.parse::<i64>().is_ok() => self.operand(),
            _ => Err(self.unexpected("a number of rows")),
        }
    }

    fn update(&mut self) -> Result<Statement> {
        let table = self.name()?;
        self.expect_word("set")?;
        let changes = self.comma_list(|p| {
            let column = p.name()?;
            p.expect(Token::Eq, "=")?;
            Ok((column, p.or_expr()?))
        })?;
        let filter = self.filter()?;
        Ok(Statement::Update {
            table,
            changes,
            filter,
        })
    }

    fn delete(&mut self) -> Result<Statement> {
        self.expect_word("from")?;
        let table = self.name()?;
        let filter = self.filter()?;
        Ok(Statement::Delete { table, filter })
    }

    fn filter(&mut self) -> Result<Option<Expr>> {
        if self.eat_word("where") {
            self.or_expr().map(Some)
        } else {
            Ok(None)
        }
    }

    fn or_expr(&mut self) -> Result<Expr> {
        let mut parts = vec![self.and_expr()?];
        while self.eat_word("or") {
            parts.push(self.and_expr()?);
        }
        Ok(single_or(parts, Expr::Or))
    }

    fn and_expr(&mut self) -> Result<Expr> {
        let mut parts = vec![self.not_expr()?];
        while self.eat_word("and") {
            parts.push(self.not_expr()?);
        }
        Ok(single_or(parts, Expr::And))
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.eat_word("not") {
            let inner = self.nested(Self::not_expr)?;
            Ok(Expr::Not(Box::new(inner)))
        } else {
            self.comparison()
        }
    }

    fn comparison(&mut self) -> Result<Expr> {
        let left = self.joined()?;
        if self.eat_word("is") {
            let negated = self.eat_word("not");
            self.expect_word("null")?;
            return Ok(Expr::IsNull {
                expr: Box::new(left),
                negated,
            });
        }
        let negated = self.peek_word(0, "not")
            && ["like", "in", "between"]
                .iter()
                .any(|w| self.peek_word(1, w));
        self.pos += usize::from(negated);
        let expr = Box::new(left);
        if self.eat_word("like") {
            let pattern = Box::new(self.joined()?);
            return Ok(Expr::Like {
                expr,
                pattern,
                negated,
            });
        }
        if self.eat_word("in") {
            self.expect(Token::LParen, "(")?;
            let list = self.comma_list(|p| p.nested(Self::or_expr))?;
            self.expect(Token::RParen, ")")?;
            return Ok(Expr::In {
                expr,
                list,
                negated,
            });
        }
        if self.eat_word("between") {
            let low = Box::new(self.joined()?);
            self.expect_word("and")?;
            let high = Box::new(self.joined()?);
            return Ok(Expr::Between {
                expr,
                low,
                high,
                negated,
            });
        }
        let op = match self.peek() {
            Some(Token::Eq) => CompareOp::Eq,
            Some(Token::NotEq) => CompareOp::NotEq,
            Some(Token::Lt) => CompareOp::Lt,
            Some(Token::LtEq) => CompareOp::LtEq,
            Some(Token::Gt) => CompareOp::Gt,
            Some(Token::GtEq) => CompareOp::GtEq,
            _ => return Ok(*expr),
        };
        self.pos += 1;
        let right = self.joined()?;
        Ok(Expr::Compare(expr, op, Box::new(right)))
    }

    /// Reads the rest of `CASE [x] WHEN y THEN z ... [ELSE z] END`.
    fn case(&mut self) -> Result<Expr> {
        let operand = if self.peek_word(0, "when") {
            None
        } else {
            Some(Box::new(self.nested(Self::or_expr)?))
        };
        let mut branches = Vec::new();
        while self.eat_word("when") {
            let when = self.nested(Self::or_expr)?;
            self.expect_word("then")?;
            branches.push((when, self.nested(Self::or_expr)?));
        }
        if branches.is_empty() {
            return Err(self.unexpected("WHEN"));
        }
        let otherwise = if self.eat_word("else") {
            Some(Box::new(self.nested(Self::or_expr)?))
        } else {
            None
        };
        self.expect_word("end")?;
        Ok(Expr::Case {
            operand,
            branches,
            otherwise,
        })
    }

    /// Reads `a || b || c`.
    fn joined(&mut self) -> Result<Expr> {
        let first = self.sum()?;
        if self.peek() != Some(&Token::Join) {
            return Ok(first);
        }
        let mut parts = vec![first];
        while self.eat(&Token::Join) {
            parts.push(self.sum()?);
        }
        Ok(Expr::Call(Function::Join, parts))
    }

    fn sum(&mut self) -> Result<Expr> {
        self.math(Self::product, |token| match token {
            Token::Plus => Some(MathOp::Add),
            Token::Minus => Some(MathOp::Subtract),
            _ => None,
        })
    }

    fn product(&mut self) -> Result<Expr> {
        self.math(Self::with_suffixes, |token| match token {
            Token::Star => Some(MathOp::Multiply),
            Token::Slash => Some(MathOp::Divide),
            Token::Percent => Some(MathOp::Modulo),
            _ => None,
        })
    }

    /// Reads `part (operator part)*`.
    fn math(
        &mut self,
        part: fn(&mut Self) -> Result<Expr>,
        operator: fn(&Token) -> Option<MathOp>,
    ) -> Result<Expr> {
        let first = part(self)?;
        let mut rest = Vec::new();
        while let Some(op) = self.peek().and_then(operator) {
            self.pos += 1;
            rest.push((op, part(self)?));
        }
        if rest.is_empty() {
            Ok(first)
        } else {
            Ok(Expr::Math(Box::new(first), rest))
        }
    }

    /// Reads a value and the `::type`, `-> key` and `->> key` behind it.
    fn with_suffixes(&mut self) -> Result<Expr> {
        let expr = self.operand()?;
        let mut suffixes = Vec::new();
        loop {
            if self.eat(&Token::Cast) {
                let (data_type, size) = self.data_type()?;
                suffixes.push(Suffix::Cast(data_type, size));
            } else if self.peek() == Some(&Token::Arrow) || self.peek() == Some(&Token::TextArrow) {
                let as_text = self.peek() == Some(&Token::TextArrow);
                self.pos += 1;
                let key = self.operand()?;
                suffixes.push(Suffix::Part { key, as_text });
            } else if suffixes.is_empty() {
                return Ok(expr);
            } else {
                return Ok(Expr::Suffixes(Box::new(expr), suffixes));
            }
        }
    }

    fn operand(&mut self) -> Result<Expr> {
        if self.eat(&Token::LParen) {
            let inner = self.nested(Self::or_expr)?;
            self.expect(Token::RParen, ")")?;
            return Ok(inner);
        }
        if let Some(Token::Parameter(n)) = self.peek() {
            let n = *n;
            self.pos += 1;
            return match self.parameters {
                None => Ok(Expr::Parameter(n)),
                Some(values) => match values.get(n - 1) {
                    Some(value) => Ok(Expr::Literal(value.clone())),
                    None => Err(Error::Query(format!("no value for ${n}"))),
                },
            };
        }
        if self.eat_word("case") {
            return self.case();
        }
        if let Some(now) = self.now()? {
            return Ok(Expr::Literal(now));
        }
        // `- x`; the sign of a number belongs to the number.
        let next = self.tokens.get(self.pos + 1);
        if self.peek() == Some(&Token::Minus) && !matches!(next, Some(Token::Number(_))) {
            self.pos += 1;
            let value = self.nested(Self::with_suffixes)?;
            let zero = Box::new(Expr::Literal(Value::Int(0)));
            return Ok(Expr::Math(zero, vec![(MathOp::Subtract, value)]));
        }
        match (self.peek(), next) {
            (Some(Token::Word(word)), Some(Token::LParen)) if !is_reserved(word) => {
                let word = word.to_lowercase();
                self.pos += 2;
                return self.call(&word);
            }
            // `DATE '2026-12-14'`
            (Some(Token::Word(word)), Some(Token::String(text))) => {
                if let Some(data_type) = DataType::parse(word) {
                    let text = Expr::Literal(Value::Text(text.clone()));
                    self.pos += 2;
                    let cast = Suffix::Cast(data_type, None);
                    return Ok(Expr::Suffixes(Box::new(text), vec![cast]));
                }
            }
            _ => {}
        }
        let is_name = match self.peek() {
            Some(Token::QuotedName(_)) => true,
            Some(Token::Word(w)) => !is_reserved(w),
            _ => false,
        };
        if is_name {
            Ok(Expr::Column(self.column_name()?))
        } else {
            Ok(Expr::Literal(self.literal()?))
        }
    }

    /// Reads a function's values after `name (`. The names are not reserved:
    /// without the parenthesis `count` is an ordinary column.
    fn call(&mut self, name: &str) -> Result<Expr> {
        let aggregate = match name {
            "count" => Some(AggregateFunction::Count),
            "sum" => Some(AggregateFunction::Sum),
            "avg" => Some(AggregateFunction::Avg),
            "min" => Some(AggregateFunction::Min),
            "max" => Some(AggregateFunction::Max),
            _ => None,
        };
        if let Some(function) = aggregate {
            return self.aggregate(function);
        }
        if name == "cast" {
            let value = self.nested(Self::or_expr)?;
            self.expect_word("as")?;
            let (data_type, size) = self.data_type()?;
            self.expect(Token::RParen, ")")?;
            let cast = Suffix::Cast(data_type, size);
            return Ok(Expr::Suffixes(Box::new(value), vec![cast]));
        }
        if name == "extract" {
            let part = match self.peek() {
                Some(Token::Word(word)) => Part::parse(word),
                _ => None,
            };
            let part = part.ok_or_else(|| self.unexpected("a part of a date such as YEAR"))?;
            self.pos += 1;
            self.expect_word("from")?;
            let value = self.nested(Self::or_expr)?;
            self.expect(Token::RParen, ")")?;
            return Ok(Expr::Call(Function::Extract(part), vec![value]));
        }
        let Some(function) = Function::parse(name) else {
            return Err(Error::Syntax(format!("no function \"{name}\"")));
        };
        let values = if self.peek() == Some(&Token::RParen) {
            Vec::new()
        } else {
            self.comma_list(|p| p.nested(Self::or_expr))?
        };
        self.expect(Token::RParen, ")")?;
        Ok(Expr::Call(function, values))
    }

    fn aggregate(&mut self, function: AggregateFunction) -> Result<Expr> {
        let distinct = self.eat_word("distinct");
        let is_count = function == AggregateFunction::Count && !distinct;
        let argument = if is_count && self.eat(&Token::Star) {
            None
        } else {
            Some(Box::new(self.nested(Self::or_expr)?))
        };
        self.expect(Token::RParen, ")")?;
        Ok(Expr::Aggregate {
            function,
            distinct,
            argument,
        })
    }

    fn literal(&mut self) -> Result<Value> {
        let negative = self.eat(&Token::Minus);
        if let Some(Token::Number(digits)) = self.peek() {
            // The sign is parsed with the digits so that i64::MIN fits.
            let text = format!("{}{digits}", if negative { "-" } else { "" });
            let value = number(&text)?;
            self.pos += 1;
            return Ok(value);
        }
        if negative {
            return Err(self.unexpected("a number"));
        }
        if let Some(Token::String(s)) = self.peek() {
            let value = Value::Text(s.clone());
            self.pos += 1;
            return Ok(value);
        }
        if self.eat_word("null") {
            Ok(Value::Null)
        } else if self.eat_word("true") {
            Ok(Value::Bool(true))
        } else if self.eat_word("false") {
            Ok(Value::Bool(false))
        } else {
            Err(self.unexpected("a value"))
        }
    }

    /// Reads a type, with its size if it is DECIMAL(10, 2).
    fn data_type(&mut self) -> Result<(DataType, Option<DecimalSize>)> {
        let data_type = match self.peek() {
            Some(Token::Word(word)) => DataType::parse(word),
            _ => None,
        };
        let data_type = data_type.ok_or_else(|| {
            self.unexpected(
                "a type (INT, FLOAT, DECIMAL, TEXT, BOOL, DATE, TIMESTAMP, BLOB or JSON)",
            )
        })?;
        self.pos += 1;
        if data_type != DataType::Decimal || !self.eat(&Token::LParen) {
            return Ok((data_type, None));
        }
        let precision = self.small_number()?;
        let scale = if self.eat(&Token::Comma) {
            self.small_number()?
        } else {
            0
        };
        self.expect(Token::RParen, ")")?;
        let size = DecimalSize::new(precision, scale).ok_or_else(|| {
            Error::Syntax(
                "a DECIMAL has 1 to 38 digits, and not more than that after the point".into(),
            )
        })?;
        Ok((data_type, Some(size)))
    }

    fn small_number(&mut self) -> Result<i64> {
        let number = match self.peek() {
            Some(Token::Number(digits)) => digits.parse().ok(),
            _ => None,
        };
        let number = number.ok_or_else(|| self.unexpected("a number of digits"))?;
        self.pos += 1;
        Ok(number)
    }

    /// A table or column name. Plain names ignore case, quoted ones keep it.
    fn name(&mut self) -> Result<String> {
        let name = match self.peek() {
            Some(Token::QuotedName(n)) => n.clone(),
            Some(Token::Word(w)) if !is_reserved(w) => w.to_lowercase(),
            _ => return Err(self.unexpected("a name")),
        };
        self.pos += 1;
        Ok(name)
    }

    // ---- helpers ----

    fn comma_list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.eat(&Token::Comma) {
            items.push(item(self)?);
        }
        Ok(items)
    }

    fn nested(&mut self, rule: fn(&mut Self) -> Result<Expr>) -> Result<Expr> {
        if self.depth == MAX_DEPTH {
            return Err(Error::Syntax("the condition is nested too deeply".into()));
        }
        self.depth += 1;
        let expr = rule(self);
        self.depth -= 1;
        expr
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    /// Moves past the next token if it is `token`.
    fn eat(&mut self, token: &Token) -> bool {
        let found = self.peek() == Some(token);
        self.pos += usize::from(found);
        found
    }

    /// Whether `word` stands `ahead` tokens after the next one.
    fn peek_word(&self, ahead: usize, word: &str) -> bool {
        let token = self.tokens.get(self.pos + ahead);
        matches!(token, Some(Token::Word(w)) if w.eq_ignore_ascii_case(word))
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let found = self.peek_word(0, word);
        self.pos += usize::from(found);
        found
    }

    fn expect(&mut self, token: Token, shown: &str) -> Result<()> {
        if self.eat(&token) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("'{shown}'")))
        }
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.eat_word(word) {
            Ok(())
        } else {
            Err(self.unexpected(&word.to_uppercase()))
        }
    }

    fn unexpected(&self, wanted: &str) -> Error {
        let found = match self.peek() {
            None => "the end".to_string(),
            Some(Token::Word(t) | Token::Number(t)) => format!("'{t}'"),
            Some(Token::QuotedName(t)) => format!("\"{t}\""),
            Some(Token::String(_)) => "a string".to_string(),
            Some(Token::Parameter(n)) => format!("${n}"),
            Some(other) => format!("{other:?}"),
        };
        Error::Syntax(format!("expected {wanted}, found {found}"))
    }
}

fn is_reserved(word: &str) -> bool {
    contains(RESERVED, word)
}

fn contains(words: &[&str], word: &str) -> bool {
    words.iter().any(|w| w.eq_ignore_ascii_case(word))
}

/// Avoids wrapping a lone expression in a one-item AND/OR.
fn single_or(mut parts: Vec<Expr>, wrap: fn(Vec<Expr>) -> Expr) -> Expr {
    if parts.len() == 1 {
        parts.remove(0)
    } else {
        wrap(parts)
    }
}

/// Whole numbers are INT, 1.5 is DECIMAL and 1.5e0 is FLOAT. What is too long
/// for its type takes the next one.
fn number(text: &str) -> Result<Value> {
    let is_float = text.contains(['e', 'E']);
    if let Ok(n) = text.parse() {
        return Ok(Value::Int(n));
    }
    if !is_float && let Some(n) = Decimal::parse(text) {
        return Ok(Value::Decimal(n));
    }
    match text.parse::<f64>() {
        Ok(n) if n.is_finite() && text.contains(['.', 'e', 'E']) => Ok(Value::Float(n)),
        _ => Err(Error::Syntax(format!("number {text} is out of range"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filter(condition: &str) -> Expr {
        match parse(&format!("SELECT * FROM t WHERE {condition}")) {
            Ok(Some(Statement::Select(select))) => select.filter.unwrap(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn and_binds_tighter_than_or() {
        assert_eq!(filter("a OR b AND c"), filter("a OR (b AND c)"));
        assert_ne!(filter("a OR b AND c"), filter("(a OR b) AND c"));
        assert_eq!(filter("NOT a = 1 AND b"), filter("(NOT (a = 1)) AND b"));
    }

    #[test]
    fn conditions_bind_tighter_than_not_and_and() {
        assert_eq!(
            filter("NOT a LIKE b AND c"),
            filter("(NOT (a LIKE b)) AND c")
        );
        assert_eq!(
            filter("a BETWEEN 1 AND 2 + 3 AND b NOT IN (1, 2) OR c"),
            filter("((a BETWEEN 1 AND (2 + 3)) AND (b NOT IN (1, 2))) OR c")
        );
        assert_ne!(filter("a NOT LIKE b"), filter("a LIKE b"));
    }

    #[test]
    fn reads_column_rules_in_any_order() {
        let parsed = |sql: &str| parse(sql).unwrap().unwrap();
        assert_eq!(
            parsed("CREATE TABLE t (a INT DEFAULT -1 + 2 NOT NULL UNIQUE, b INT PRIMARY KEY)"),
            parsed(
                "CREATE TABLE t (a INT UNIQUE NOT NULL DEFAULT -1 + 2, b INT NOT NULL PRIMARY KEY)"
            ),
        );
        // New keywords did not become forbidden names.
        parsed("CREATE TABLE t (key INT, default INT, unique INT, serial SERIAL, end INT)");
        parsed("SELECT key, default, like, in, end, when FROM t WHERE between IN (end)");
    }

    #[test]
    fn suffixes_bind_tightest_and_join_weakest() {
        assert_eq!(filter("a * b::int = c"), filter("(a * (b::int)) = c"));
        assert_eq!(filter("a::int"), filter("CAST(a AS INT)"));
        assert_eq!(filter("a || b + c = d"), filter("(a || (b + c)) = d"));
        assert_eq!(filter("a->'b'->>0 = c"), filter("((a->'b'->>0)) = c"));
        assert_eq!(filter("-a * b"), filter("(-a) * b"));
        assert_eq!(filter("a % b + c"), filter("(a % b) + c"));
        let parsed = |sql: &str| parse(sql).unwrap().unwrap();
        // New functions and types did not become forbidden names.
        parsed("SELECT date, left, now, json, upper FROM t WHERE extract = cast");
    }

    #[test]
    fn multiplication_binds_tighter_than_addition() {
        assert_eq!(filter("a + b * 2 > c"), filter("(a + (b * 2)) > c"));
        assert_ne!(filter("a + b * 2 > c"), filter("(a + b) * 2 > c"));
        assert_eq!(filter("a -5 = 0"), filter("a - 5 = 0"));
        assert_ne!(filter("a - b - c = 0"), filter("a - (b - c) = 0"));
    }

    #[test]
    fn names_ignore_case_unless_quoted() {
        assert_eq!(filter("Yas = 1"), filter("yas = 1"));
        assert_ne!(filter("\"Yas\" = 1"), filter("yas = 1"));
    }

    #[test]
    fn reads_the_whole_integer_range() {
        assert_eq!(
            filter("-9223372036854775808"),
            Expr::Literal(Value::Int(i64::MIN))
        );
        // One more does not fit into INT.
        let Expr::Literal(larger) = filter("9223372036854775808") else {
            panic!()
        };
        assert_eq!(larger.data_type(), Some(DataType::Decimal));
        let too_long = format!("SELECT * FROM t WHERE a = {}", "9".repeat(39));
        assert!(parse(&too_long).is_err());
        assert!(parse("SELECT * FROM t WHERE a = 1e999").is_err());
    }

    #[test]
    fn reads_joins_and_aliases() {
        let parsed = |sql: &str| parse(sql).unwrap().unwrap();
        assert_eq!(
            parsed("SELECT * FROM a x JOIN b ON x.n = b.n LEFT OUTER JOIN c AS y ON true LIMIT 5"),
            parsed(
                "SELECT * FROM a AS x INNER JOIN b AS b ON x.n = b.n LEFT JOIN c y ON true LIMIT 5"
            ),
        );
        // New keywords did not become forbidden names.
        parsed("SELECT order, left, count FROM limit WHERE join = 1 GROUP BY group ORDER BY order");
    }

    #[test]
    fn parameters_become_values() {
        let sql = "SELECT * FROM t WHERE a = $2 AND b = $1 LIMIT $3";
        let values = [Value::Text("x'".into()), Value::Null, Value::Int(5)];
        assert_eq!(
            parse_with(sql, Some(&values)).unwrap(),
            parse("SELECT * FROM t WHERE a = NULL AND b = 'x''' LIMIT 5").unwrap()
        );
        assert!(parse_with(sql, Some(&values[..2])).is_err());
        assert!(parse_with(sql, None).is_ok());
    }

    #[test]
    fn blank_input_is_no_statement() {
        for sql in ["", "  ;", "-- note"] {
            assert!(parse(sql).unwrap().is_none(), "{sql}");
        }
    }

    #[test]
    fn rejects_bad_statements() {
        for sql in [
            "DROP t",
            "DROP TABLE",
            "DROP TABLE IF NOT EXISTS t",
            "ALTER TABLE t",
            "ALTER TABLE t ADD a",
            "ALTER TABLE t RENAME a b",
            "CREATE TABLE IF EXISTS t (a INT)",
            "CREATE TABLE t (a INT PRIMARY)",
            "CREATE TABLE t (a INT, PRIMARY KEY (a))",
            "CREATE TABLE t (a INT, UNIQUE (a))",
            "CREATE TABLE t (a SERIAL DEFAULT 5)",
            "CREATE TABLE t (a INT DEFAULT 5 DEFAULT 6)",
            "CREATE UNIQUE TABLE t (a INT)",
            "INSERT INTO t VALUES (DEFAULT + 1)",
            "INSERT INTO t VALUES (1) RETURNING",
            "SELECT DISTINCT FROM a",
            "SELECT COUNT(DISTINCT *) FROM a",
            "SELECT * FROM t WHERE a NOT 5",
            "SELECT * FROM t WHERE a IN ()",
            "SELECT * FROM t WHERE a BETWEEN 1",
            "SELECT * FROM t WHERE a LIKE",
            "SELECT CASE END FROM t",
            "SELECT CASE WHEN a THEN 1 FROM t",
            "SELECT CASE a ELSE 1 END FROM t",
            "UPDATE t",
            "UPDATE t SET a",
            "UPDATE t SET a = 1 b = 2",
            "DELETE t",
            "BEGIN 5",
            "SELECT * FROM a JOIN b",
            "SELECT * FROM a LEFT b ON true",
            "SELECT * FROM a ORDER a",
            "SELECT * FROM a LIMIT -1",
            "SELECT * FROM a LIMIT 1.5",
            "SELECT a.b.c FROM a",
            "EXPLAIN DELETE FROM a",
            "SELECT SUM(*) FROM a",
            "SELECT COUNT() FROM a",
            "SELECT COUNT(a, b) FROM a",
            "SELECT LENGHT(a) FROM a",
            "SELECT CAST(a INT) FROM a",
            "SELECT CAST(a AS) FROM a",
            "SELECT EXTRACT(age FROM a) FROM a",
            "SELECT a:: FROM a",
            "SELECT a -> FROM a",
            "SELECT a || FROM a",
            "SELECT - FROM a",
            "SELECT NOW(1)",
            "CREATE TABLE t (a DECIMAL(0))",
            "CREATE TABLE t (a DECIMAL(5, 6))",
            "CREATE TABLE t (a DECIMAL(39))",
            "CREATE TABLE t (a DECIMAL(5,))",
            "CREATE TABLE t (a INT(5))",
            "CREATE TABLE t (a TIMESTAMP DEFAULT DATE_ADD('day', 1, NOW()))",
            "CREATE TABLE t (a DATE DEFAULT CURRENT_DATE + 1)",
            "SELECT a FROM a GROUP a",
            "CREATE TABLE t ()",
            "CREATE TABLE t (a DAY)",
            "CREATE TABLE select (a INT)",
            "CREATE INDEX i ON t (a, b)",
            "CREATE INDEX i (a)",
            "INSERT INTO t VALUES (1,)",
            "SELECT a b FROM t",
            "SELECT * FROM t WHERE",
            "SELECT * FROM t; SELECT * FROM t",
        ] {
            assert!(parse(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn deep_nesting_is_an_error_not_a_crash() {
        let sql = format!("SELECT * FROM t WHERE {}", "(".repeat(100_000));
        assert!(parse(&sql).is_err());
        let sql = format!("SELECT * FROM t WHERE {} a", "NOT ".repeat(100_000));
        assert!(parse(&sql).is_err());
        for part in [
            "CASE WHEN ",
            "CASE ",
            "a IN (",
            "COUNT(",
            "UPPER(",
            "CAST(",
            "- ",
            "EXTRACT(YEAR FROM ",
        ] {
            let sql = format!("SELECT * FROM t WHERE {} a", part.repeat(100_000));
            assert!(parse(&sql).is_err());
        }
        // A long flat expression is not nested, so it is fine.
        for part in ["+ a", "|| a", "::int", "-> 1"] {
            let sql = format!("SELECT * FROM t WHERE a {} = 1", part.repeat(100_000));
            assert!(parse(&sql).is_ok());
        }
    }
}
