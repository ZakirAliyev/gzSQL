//! Recursive descent parser: one function per grammar rule, and operator
//! precedence comes from which function calls which (OR -> AND -> NOT -> compare -> + - -> * /).

use crate::ast::{
    AggregateFunction, Column, ColumnName, CompareOp, Expr, Join, MathOp, OrderBy, Select,
    SelectItem, Statement, TableName,
};
use crate::error::{Error, Result};
use crate::lexer::{Token, tokenize};
use crate::value::{DataType, Value};

/// Deeper nesting is refused, since each level uses call stack.
const MAX_DEPTH: usize = 200;

const RESERVED: &[&str] = &[
    "and", "create", "false", "from", "insert", "into", "is", "not", "null", "or", "select",
    "table", "true", "values", "where",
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
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn statement(&mut self) -> Result<Statement> {
        if self.eat_word("create") {
            if self.eat_word("table") {
                self.create_table()
            } else if self.eat_word("index") {
                self.create_index()
            } else {
                Err(self.unexpected("TABLE or INDEX"))
            }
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
        let name = self.name()?;
        self.expect(Token::LParen, "(")?;
        let columns = self.comma_list(|p| {
            let name = p.name()?;
            let data_type = p.data_type()?;
            let not_null = p.eat_word("not");
            if not_null {
                p.expect_word("null")?;
            }
            Ok(Column {
                name,
                data_type,
                not_null,
            })
        })?;
        self.expect(Token::RParen, ")")?;
        Ok(Statement::CreateTable { name, columns })
    }

    fn create_index(&mut self) -> Result<Statement> {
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
            let row = p.comma_list(Self::or_expr)?;
            p.expect(Token::RParen, ")")?;
            Ok(row)
        })?;
        Ok(Statement::Insert {
            table,
            columns,
            rows,
        })
    }

    fn select(&mut self) -> Result<Select> {
        let columns = if self.eat(&Token::Star) {
            None
        } else {
            Some(self.comma_list(|p| {
                let expr = p.or_expr()?;
                let alias = if p.eat_word("as") {
                    Some(p.name()?)
                } else {
                    None
                };
                Ok(SelectItem { expr, alias })
            })?)
        };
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
        let left = self.sum()?;
        if self.eat_word("is") {
            let negated = self.eat_word("not");
            self.expect_word("null")?;
            return Ok(Expr::IsNull {
                expr: Box::new(left),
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
            _ => return Ok(left),
        };
        self.pos += 1;
        let right = self.sum()?;
        Ok(Expr::Compare(Box::new(left), op, Box::new(right)))
    }

    fn sum(&mut self) -> Result<Expr> {
        self.math(Self::product, |token| match token {
            Token::Plus => Some(MathOp::Add),
            Token::Minus => Some(MathOp::Subtract),
            _ => None,
        })
    }

    fn product(&mut self) -> Result<Expr> {
        self.math(Self::operand, |token| match token {
            Token::Star => Some(MathOp::Multiply),
            Token::Slash => Some(MathOp::Divide),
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
        if let Some(function) = self.function_name()? {
            return self.aggregate(function);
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

    /// Reads `name (`. The names are not reserved: without the parenthesis
    /// `count` is an ordinary column.
    fn function_name(&mut self) -> Result<Option<AggregateFunction>> {
        let (Some(Token::Word(word)), Some(Token::LParen)) =
            (self.peek(), self.tokens.get(self.pos + 1))
        else {
            return Ok(None);
        };
        let function = match word.to_lowercase().as_str() {
            "count" => AggregateFunction::Count,
            "sum" => AggregateFunction::Sum,
            "avg" => AggregateFunction::Avg,
            "min" => AggregateFunction::Min,
            "max" => AggregateFunction::Max,
            _ if is_reserved(word) => return Ok(None),
            _ => return Err(Error::Syntax(format!("no function \"{word}\""))),
        };
        self.pos += 2;
        Ok(Some(function))
    }

    fn aggregate(&mut self, function: AggregateFunction) -> Result<Expr> {
        let argument = if function == AggregateFunction::Count && self.eat(&Token::Star) {
            None
        } else {
            Some(Box::new(self.nested(Self::or_expr)?))
        };
        self.expect(Token::RParen, ")")?;
        Ok(Expr::Aggregate(function, argument))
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

    fn data_type(&mut self) -> Result<DataType> {
        let data_type = match self.peek() {
            Some(Token::Word(w)) => match w.to_lowercase().as_str() {
                "int" | "integer" => DataType::Int,
                "float" => DataType::Float,
                "text" => DataType::Text,
                "bool" | "boolean" => DataType::Bool,
                _ => return Err(self.unexpected("a type (INT, FLOAT, TEXT or BOOL)")),
            },
            _ => return Err(self.unexpected("a type (INT, FLOAT, TEXT or BOOL)")),
        };
        self.pos += 1;
        Ok(data_type)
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

    fn eat_word(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Some(Token::Word(w)) if w.eq_ignore_ascii_case(word));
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

fn number(text: &str) -> Result<Value> {
    let out_of_range = || Error::Syntax(format!("number {text} is out of range"));
    if text.contains(['.', 'e', 'E']) {
        let n: f64 = text.parse().map_err(|_| out_of_range())?;
        if n.is_finite() {
            Ok(Value::Float(n))
        } else {
            Err(out_of_range())
        }
    } else {
        text.parse().map(Value::Int).map_err(|_| out_of_range())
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
        assert!(parse("SELECT * FROM t WHERE a = 9223372036854775808").is_err());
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
            "DROP TABLE t",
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
            "SELECT LENGTH(a) FROM a",
            "SELECT a FROM a GROUP a",
            "CREATE TABLE t ()",
            "CREATE TABLE t (a DATE)",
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
        // A long flat expression is not nested, so it is fine.
        let sql = format!("SELECT * FROM t WHERE a {} = 1", "+ a".repeat(100_000));
        assert!(parse(&sql).is_ok());
    }
}
