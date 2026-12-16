//! Recursive descent parser: one function per grammar rule, and operator
//! precedence comes from which function calls which (OR -> AND -> NOT -> compare -> + - -> * /).

use crate::ast::{
    AggregateFunction, ColumnDef, ColumnName, CompareOp, DefaultDef, Edge, Expr, Frame, From,
    IndexKind, Join, KeyDef, MathOp, NewRows, OnDelete, OrderBy, Query, QueryBody, Reference,
    Select, SelectItem, SetOp, Show, Statement, Suffix, TableChange, TableName, Window,
    WindowFunction, With,
};
use crate::datetime::{Part, Unit};
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::functions::Function;
use crate::history;
use crate::lexer::{Token, tokenize};
use crate::users::Right;
use crate::value::{DataType, DecimalSize, Value};

/// Deeper nesting is refused, since each level uses call stack.
const MAX_DEPTH: usize = 200;
/// The same for queries inside queries, which use more of it.
pub const MAX_QUERIES: usize = 50;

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
    "except",
    "group",
    "having",
    "inner",
    "intersect",
    "join",
    "left",
    "limit",
    "on",
    "order",
    "union",
];

/// Parses one statement. `None` when the text is only spaces or comments.
pub fn parse(sql: &str) -> Result<Option<Statement>> {
    parse_with(sql, None)
}

/// The same for a statement with `$1`, `$2` and so on. With `None` they stay
/// parameters, which is enough to check and describe the statement.
pub fn parse_with(sql: &str, parameters: Option<&[Value]>) -> Result<Option<Statement>> {
    let mut parser = Parser::new(sql, parameters)?;
    if matches!(parser.peek(), None | Some(Token::Semicolon)) && parser.tokens.len() <= 1 {
        return Ok(None);
    }
    let statement = parser.statement()?;
    parser.end()?;
    Ok(Some(statement))
}

/// Parses the stored query of a view.
pub fn parse_query(sql: &str) -> Result<Query> {
    let mut parser = Parser::new(sql, None)?;
    let query = parser.query()?;
    parser.end()?;
    Ok(query)
}

struct Parser<'a> {
    sql: &'a str,
    tokens: Vec<Token>,
    /// At which character each token begins.
    starts: Vec<usize>,
    parameters: Option<&'a [Value]>,
    in_default: bool,
    pos: usize,
    depth: usize,
    /// How many queries are open around this place.
    queries: usize,
}

impl<'a> Parser<'a> {
    fn new(sql: &'a str, parameters: Option<&'a [Value]>) -> Result<Parser<'a>> {
        let (tokens, starts) = tokenize(sql)?;
        Ok(Parser {
            sql,
            tokens,
            starts,
            parameters,
            in_default: false,
            pos: 0,
            depth: 0,
            queries: 0,
        })
    }

    fn end(&mut self) -> Result<()> {
        self.eat(&Token::Semicolon);
        match self.peek() {
            None => Ok(()),
            Some(_) => Err(self.unexpected("end of statement")),
        }
    }

    fn statement(&mut self) -> Result<Statement> {
        if self.eat_word("create") {
            if self.eat_word("table") {
                self.create_table()
            } else if self.eat_word("unique") {
                self.expect_word("index")?;
                self.create_index(true)
            } else if self.eat_word("index") {
                self.create_index(false)
            } else if self.eat_word("view") {
                self.create_view()
            } else if self.eat_word("user") {
                self.create_user()
            } else {
                Err(self.unexpected("TABLE, INDEX, VIEW or USER"))
            }
        } else if self.eat_word("drop") {
            self.drop()
        } else if self.eat_word("alter") {
            if self.eat_word("user") {
                self.alter_user()
            } else {
                self.alter_table()
            }
        } else if self.eat_word("grant") {
            self.grant(false)
        } else if self.eat_word("revoke") {
            self.grant(true)
        } else if self.eat_word("show") {
            if self.eat_word("tables") {
                Ok(Statement::Show(Show::Tables))
            } else if self.eat_word("users") {
                Ok(Statement::Show(Show::Users))
            } else if self.eat_word("history") {
                Ok(Statement::Show(Show::History))
            } else {
                Err(self.unexpected("TABLES, USERS or HISTORY"))
            }
        } else if self.eat_word("deallocate") {
            self.eat_word("prepare");
            let is_all = self.eat_word("all");
            let name = if is_all { None } else { Some(self.name()?) };
            Ok(Statement::Deallocate(name))
        } else if self.eat_word("backup") {
            self.expect_word("to")?;
            let Some(Token::String(path)) = self.peek() else {
                return Err(self.unexpected("the name of a new file in quotes"));
            };
            let path = path.clone();
            self.pos += 1;
            Ok(Statement::Backup(path))
        } else if self.eat_word("keep") {
            self.keep_history()
        } else if self.eat_word("vacuum") {
            Ok(Statement::Vacuum)
        } else if self.eat_word("insert") {
            self.insert()
        } else if self.peek_word(0, "select")
            || self.peek_word(0, "with")
            || self.peek() == Some(&Token::LParen)
        {
            self.query().map(Statement::Select)
        } else if self.eat_word("explain") {
            self.query().map(Statement::Explain)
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
        let mut columns: Vec<ColumnDef> = Vec::new();
        let mut keys = Vec::new();
        loop {
            // PRIMARY KEY and UNIQUE may stand on their own for several columns.
            let is_primary = self.peek_word(0, "primary") && self.peek_word(1, "key");
            let is_unique = self.peek_word(0, "unique")
                && self.tokens.get(self.pos + 1) == Some(&Token::LParen);
            if is_primary || is_unique {
                self.pos += if is_primary { 2 } else { 1 };
                let kind = if is_primary {
                    IndexKind::Primary
                } else {
                    IndexKind::Unique
                };
                self.expect(Token::LParen, "(")?;
                let columns = self.comma_list(Self::name)?;
                self.expect(Token::RParen, ")")?;
                keys.push(KeyDef { kind, columns });
                if !self.eat(&Token::Comma) {
                    break;
                }
                continue;
            }
            // FOREIGN KEY may stand on its own, after its column.
            if self.peek_word(0, "foreign") && self.peek_word(1, "key") {
                self.pos += 2;
                self.expect(Token::LParen, "(")?;
                let name = self.name()?;
                self.expect(Token::RParen, ")")?;
                self.expect_word("references")?;
                let reference = self.reference()?;
                let column = columns.iter_mut().find(|c| c.name == name);
                let column = column.ok_or_else(|| {
                    Error::Syntax(format!("no column \"{name}\" before its FOREIGN KEY"))
                })?;
                if column.references.replace(reference).is_some() {
                    return Err(Error::Syntax(format!(
                        "column \"{name}\" has two foreign keys"
                    )));
                }
            } else {
                columns.push(self.column_def()?);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(Token::RParen, ")")?;
        if columns.is_empty() {
            return Err(Error::Syntax("a table needs a column".into()));
        }
        Ok(Statement::CreateTable {
            name,
            columns,
            keys,
            if_not_exists,
        })
    }

    /// Reads what follows KEEP: `NO HISTORY`, `HISTORY FOREVER` or
    /// `HISTORY FOR 7 DAYS`.
    fn keep_history(&mut self) -> Result<Statement> {
        let is_none = self.eat_word("no");
        self.expect_word("history")?;
        if is_none {
            return Ok(Statement::KeepHistory(0));
        }
        if self.eat_word("forever") {
            return Ok(Statement::KeepHistory(history::FOREVER));
        }
        self.expect_word("for")?;
        let count = match self.peek() {
            Some(Token::Number(digits)) => digits.parse::<i64>().ok().filter(|n| *n > 0),
            _ => None,
        };
        let count = count.ok_or_else(|| self.unexpected("a whole number above 0"))?;
        self.pos += 1;
        let unit = match self.peek() {
            Some(Token::Word(word)) => {
                let word = word.to_lowercase();
                Unit::parse(word.strip_suffix('s').unwrap_or(&word)).and_then(Unit::micros)
            }
            _ => None,
        };
        let unit = unit.ok_or_else(|| self.unexpected("SECONDS, MINUTES, HOURS, DAYS or WEEKS"))?;
        self.pos += 1;
        let keep = count.checked_mul(unit).filter(|n| *n < history::FOREVER);
        let keep = keep.ok_or_else(|| Error::Syntax("so long is FOREVER".into()))?;
        Ok(Statement::KeepHistory(keep))
    }

    fn create_view(&mut self) -> Result<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.name()?;
        let columns = self.column_names()?;
        self.expect_word("as")?;
        let start = self.pos;
        self.query()?;
        let uses_parameter = |t: &Token| matches!(t, Token::Parameter(_));
        if self.tokens[start..self.pos].iter().any(uses_parameter) {
            return Err(Error::Syntax("a view cannot have parameters".into()));
        }
        let skipped = self.sql.chars().skip(self.starts[start]);
        let sql: String = match self.starts.get(self.pos) {
            None => skipped.collect(),
            Some(end) => skipped.take(end - self.starts[start]).collect(),
        };
        Ok(Statement::CreateView {
            name,
            columns,
            sql: sql.trim_end().to_string(),
            if_not_exists,
        })
    }

    /// Reads `(a, b)`, if it is there.
    fn column_names(&mut self) -> Result<Option<Vec<String>>> {
        if !self.eat(&Token::LParen) {
            return Ok(None);
        }
        let names = self.comma_list(Self::name)?;
        self.expect(Token::RParen, ")")?;
        Ok(Some(names))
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
            references: None,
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
            } else if column.references.is_none() && self.eat_word("references") {
                column.references = Some(self.reference()?);
            } else {
                return Ok(column);
            }
        }
    }

    /// Reads the rest of `REFERENCES table [(column)] [ON DELETE ...]`.
    fn reference(&mut self) -> Result<Reference> {
        let table = self.name()?;
        let column = if self.eat(&Token::LParen) {
            let name = self.name()?;
            self.expect(Token::RParen, ")")?;
            Some(name)
        } else {
            None
        };
        let mut on_delete = OnDelete::Refuse;
        while self.eat_word("on") {
            let is_delete = self.eat_word("delete");
            if !is_delete {
                self.expect_word("update")?;
            }
            let action = if self.eat_word("cascade") {
                OnDelete::Cascade
            } else if self.eat_word("set") {
                self.expect_word("null")?;
                OnDelete::SetNull
            } else if self.eat_word("restrict") {
                OnDelete::Refuse
            } else if self.eat_word("no") {
                self.expect_word("action")?;
                OnDelete::Refuse
            } else {
                return Err(self.unexpected("CASCADE, SET NULL, RESTRICT or NO ACTION"));
            };
            if is_delete {
                on_delete = action;
            } else if action != OnDelete::Refuse {
                return Err(Error::Syntax(
                    "ON UPDATE can only be RESTRICT or NO ACTION".into(),
                ));
            }
        }
        Ok(Reference {
            table,
            column,
            on_delete,
        })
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
    fn now(&mut self) -> Result<Option<Expr>> {
        let is_now = self.peek_word(0, "now")
            && self.tokens.get(self.pos + 1) == Some(&Token::LParen)
            && self.tokens.get(self.pos + 2) == Some(&Token::RParen);
        let value = if is_now {
            self.pos += 2;
            Expr::Now
        } else if self.peek_word(0, "current_timestamp") {
            Expr::Now
        } else if self.peek_word(0, "current_date") {
            Expr::Today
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
        } else if self.eat_word("view") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            Ok(Statement::DropView { name, if_exists })
        } else if self.eat_word("user") {
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            Ok(Statement::DropUser { name, if_exists })
        } else {
            Err(self.unexpected("TABLE, INDEX, VIEW or USER"))
        }
    }

    fn create_user(&mut self) -> Result<Statement> {
        let if_not_exists = self.if_not_exists()?;
        let name = self.name()?;
        let (password, superuser) = self.user_options()?;
        let password = password.ok_or_else(|| self.unexpected("PASSWORD"))?;
        Ok(Statement::CreateUser {
            name,
            password,
            superuser: superuser.unwrap_or(false),
            if_not_exists,
        })
    }

    fn alter_user(&mut self) -> Result<Statement> {
        let name = self.name()?;
        let (password, superuser) = self.user_options()?;
        if password.is_none() && superuser.is_none() {
            return Err(self.unexpected("PASSWORD, SUPERUSER or NOSUPERUSER"));
        }
        Ok(Statement::AlterUser {
            name,
            password,
            superuser,
        })
    }

    /// Reads `[WITH] [PASSWORD 'x'] [SUPERUSER | NOSUPERUSER]`.
    fn user_options(&mut self) -> Result<(Option<String>, Option<bool>)> {
        self.eat_word("with");
        let (mut password, mut superuser) = (None, None);
        loop {
            if password.is_none() && self.eat_word("password") {
                let Some(Token::String(text)) = self.peek() else {
                    return Err(self.unexpected("the password in quotes"));
                };
                password = Some(text.clone());
                self.pos += 1;
            } else if superuser.is_none() && self.eat_word("superuser") {
                superuser = Some(true);
            } else if superuser.is_none() && self.eat_word("nosuperuser") {
                superuser = Some(false);
            } else {
                return Ok((password, superuser));
            }
        }
    }

    /// Reads the rest of `GRANT SELECT, INSERT ON t TO u` or
    /// `REVOKE ALL ON t FROM u`.
    fn grant(&mut self, takes: bool) -> Result<Statement> {
        let rights = if self.eat_word("all") {
            self.eat_word("privileges");
            Right::ALL.to_vec()
        } else {
            self.comma_list(|p| {
                let right = Right::ALL.into_iter().find(|r| p.eat_word(r.name()));
                right.ok_or_else(|| p.unexpected("SELECT, INSERT, UPDATE, DELETE or ALL"))
            })?
        };
        self.expect_word("on")?;
        // TABLE is reserved, so it cannot be the name.
        self.eat_word("table");
        let on = self.comma_list(Self::name)?;
        self.expect_word(if takes { "from" } else { "to" })?;
        let users = self.comma_list(Self::name)?;
        Ok(Statement::Grant {
            takes,
            rights,
            on,
            users,
        })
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
        let columns = self.comma_list(Self::name)?;
        self.expect(Token::RParen, ")")?;
        Ok(Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_not_exists,
        })
    }

    fn insert(&mut self) -> Result<Statement> {
        self.expect_word("into")?;
        let table = self.name()?;
        // `INSERT INTO t (SELECT ...)` has no list of columns.
        let columns = if self.is_query(1) {
            None
        } else {
            self.column_names()?
        };
        let rows = if self.eat_word("values") {
            NewRows::Values(self.comma_list(|p| {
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
            })?)
        } else if self.is_query(0) || self.is_query(1) {
            NewRows::Query(self.query()?)
        } else {
            return Err(self.unexpected("VALUES or SELECT"));
        };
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

    fn select_list(&mut self) -> Result<Vec<SelectItem>> {
        self.comma_list(|p| {
            if p.eat(&Token::Star) {
                return Ok(SelectItem::All(None));
            }
            let after = (p.tokens.get(p.pos + 1), p.tokens.get(p.pos + 2));
            if after == (Some(&Token::Dot), Some(&Token::Star)) {
                let table = p.name()?;
                p.pos += 2;
                return Ok(SelectItem::All(Some(table)));
            }
            let expr = p.or_expr()?;
            let alias = if p.eat_word("as") {
                Some(p.name()?)
            } else {
                None
            };
            Ok(SelectItem::Expr { expr, alias })
        })
    }

    // ---- queries ----

    /// Whether a query begins `ahead` tokens after the next one.
    fn is_query(&self, ahead: usize) -> bool {
        // A column may be called `with`, but then no name and AS follow.
        self.peek_word(ahead, "select")
            || (self.peek_word(ahead, "with")
                && (self.peek_word(ahead + 2, "as")
                    || self.tokens.get(self.pos + ahead + 2) == Some(&Token::LParen)))
    }

    fn query(&mut self) -> Result<Query> {
        if self.queries == MAX_QUERIES {
            return Err(Error::Syntax("queries are nested too deeply".into()));
        }
        self.queries += 1;
        let mut with = Vec::new();
        if self.eat_word("with") {
            if self.peek_word(0, "recursive") && !self.peek_word(1, "as") {
                return Err(Error::Syntax("WITH RECURSIVE is not supported".into()));
            }
            with = self.comma_list(|p| {
                let name = p.name()?;
                let columns = p.column_names()?;
                p.expect_word("as")?;
                let query = p.query_in_parentheses()?;
                Ok(With {
                    name,
                    columns,
                    query,
                })
            })?;
        }
        let body = self.set_operations(Self::intersection, |p| {
            if p.eat_word("union") {
                let all = p.eat_word("all");
                let _ = all || p.eat_word("distinct"); // the usual case
                Some(if all { SetOp::UnionAll } else { SetOp::Union })
            } else {
                p.eat_word("except").then_some(SetOp::Except)
            }
        })?;
        let mut order_by = Vec::new();
        if self.eat_word("order") {
            order_by = self.order_by()?;
        }
        let mut limit = None;
        let mut offset = None;
        if self.eat_word("limit") {
            limit = Some(self.row_count()?);
            if self.eat_word("offset") {
                offset = Some(self.row_count()?);
            }
        }
        self.queries -= 1;
        Ok(Query {
            with,
            body,
            order_by,
            limit,
            offset,
        })
    }

    fn query_in_parentheses(&mut self) -> Result<Query> {
        self.expect(Token::LParen, "(")?;
        let query = self.query()?;
        self.expect(Token::RParen, ")")?;
        Ok(query)
    }

    /// INTERSECT binds tighter than UNION and EXCEPT.
    fn intersection(&mut self) -> Result<QueryBody> {
        self.set_operations(Self::query_part, |p| {
            p.eat_word("intersect").then_some(SetOp::Intersect)
        })
    }

    /// Reads `part (operator part)*`.
    fn set_operations(
        &mut self,
        part: fn(&mut Self) -> Result<QueryBody>,
        operator: fn(&mut Self) -> Option<SetOp>,
    ) -> Result<QueryBody> {
        let first = part(self)?;
        let mut rest = Vec::new();
        while let Some(op) = operator(self) {
            if op != SetOp::UnionAll && self.eat_word("all") {
                return Err(Error::Syntax(format!("{} ALL is not supported", op.name())));
            }
            rest.push((op, part(self)?));
        }
        Ok(if rest.is_empty() {
            first
        } else {
            QueryBody::Combined(Box::new(first), rest)
        })
    }

    fn query_part(&mut self) -> Result<QueryBody> {
        if self.peek() == Some(&Token::LParen) {
            let query = self.query_in_parentheses()?;
            let is_plain =
                query.with.is_empty() && query.order_by.is_empty() && query.limit.is_none();
            return Ok(if is_plain {
                query.body
            } else {
                QueryBody::Query(Box::new(query))
            });
        }
        self.expect_word("select")?;
        Ok(QueryBody::Select(Box::new(self.select()?)))
    }

    fn select(&mut self) -> Result<Select> {
        let distinct = self.eat_word("distinct");
        let columns = self.select_list()?;
        // Programs send `SELECT 1` to see if the database answers.
        let from = if self.eat_word("from") {
            Some(self.table_name()?)
        } else {
            None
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
        Ok(Select {
            distinct,
            columns,
            from,
            joins,
            filter,
            group_by,
            having,
        })
    }

    /// Reads the list after ORDER.
    fn order_by(&mut self) -> Result<Vec<OrderBy>> {
        self.expect_word("by")?;
        self.comma_list(|p| {
            let expr = p.or_expr()?;
            let descending = p.eat_word("desc");
            if !descending {
                p.eat_word("asc");
            }
            Ok(OrderBy { expr, descending })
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
        if self.peek() == Some(&Token::LParen) {
            let query = Box::new(self.query_in_parentheses()?);
            self.eat_word("as");
            let alias = self.name().map_err(|_| {
                Error::Syntax("a query in FROM needs a name: (SELECT ...) AS name".into())
            })?;
            let table = From::Query(query);
            return Ok(TableName {
                table,
                alias,
                as_of: None,
            });
        }
        let table = self.name()?;
        let mut as_of = None;
        if self.peek_word(0, "as") && self.peek_word(1, "of") {
            self.pos += 2;
            as_of = Some(self.or_expr()?);
        }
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
        let table = From::Name(table);
        Ok(TableName {
            table,
            alias,
            as_of,
        })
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
            if self.peek() == Some(&Token::LParen) && self.is_query(1) {
                let query = Box::new(self.query_in_parentheses()?);
                return Ok(Expr::InQuery {
                    expr,
                    query,
                    negated,
                });
            }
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
        if self.peek() == Some(&Token::LParen) && self.is_query(1) {
            return Ok(Expr::Query(Box::new(self.query_in_parentheses()?)));
        }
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
            return Ok(now);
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
        if let Some(function) = WindowFunction::parse(name) {
            let values = self.values()?;
            return self.window(function, values);
        }
        if name == "exists" && self.is_query(0) {
            let query = Box::new(self.query()?);
            self.expect(Token::RParen, ")")?;
            return Ok(Expr::Exists(query));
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
        Ok(Expr::Call(function, self.values()?))
    }

    /// Reads the values of a function and the `)` behind them.
    fn values(&mut self) -> Result<Vec<Expr>> {
        let values = if self.peek() == Some(&Token::RParen) {
            Vec::new()
        } else {
            self.comma_list(|p| p.nested(Self::or_expr))?
        };
        self.expect(Token::RParen, ")")?;
        Ok(values)
    }

    /// Reads `OVER (...)`.
    fn window(&mut self, function: WindowFunction, values: Vec<Expr>) -> Result<Expr> {
        self.expect_word("over")?;
        self.expect(Token::LParen, "(")?;
        let mut partition_by = Vec::new();
        if self.eat_word("partition") {
            self.expect_word("by")?;
            partition_by = self.comma_list(|p| p.nested(Self::or_expr))?;
        }
        let mut order_by = Vec::new();
        if self.eat_word("order") {
            order_by = self.nested(Self::order_by)?;
        }
        let frame = if self.eat_word("rows") {
            let frame = if self.eat_word("between") {
                let start = self.edge()?;
                self.expect_word("and")?;
                let end = self.edge()?;
                Frame { start, end }
            } else {
                let start = self.edge()?;
                let end = Edge::Row(0);
                Frame { start, end }
            };
            if frame.start == Edge::Last || frame.end == Edge::First {
                return Err(Error::Syntax("ROWS must begin before it ends".into()));
            }
            Some(frame)
        } else if self.peek_word(0, "range") || self.peek_word(0, "groups") {
            return Err(Error::Syntax("a window can only count ROWS".into()));
        } else {
            None
        };
        self.expect(Token::RParen, ")")?;
        Ok(Expr::Window(Box::new(Window {
            function,
            values,
            partition_by,
            order_by,
            frame,
        })))
    }

    /// Reads `UNBOUNDED PRECEDING`, `3 PRECEDING`, `CURRENT ROW` and so on.
    fn edge(&mut self) -> Result<Edge> {
        if self.eat_word("current") {
            self.expect_word("row")?;
            return Ok(Edge::Row(0));
        }
        let count = if self.eat_word("unbounded") {
            None
        } else {
            Some(self.small_number("a number of rows")?)
        };
        let before = self.eat_word("preceding");
        if !before {
            self.expect_word("following")?;
        }
        Ok(match count {
            None if before => Edge::First,
            None => Edge::Last,
            Some(n) if before => Edge::Row(-n),
            Some(n) => Edge::Row(n),
        })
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
        if self.peek_word(0, "over") {
            if distinct {
                return Err(Error::Syntax("DISTINCT cannot be used with OVER".into()));
            }
            let values = argument.into_iter().map(|value| *value).collect();
            return self.window(WindowFunction::Aggregate(function), values);
        }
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
        let precision = self.small_number("a number of digits")?;
        let scale = if self.eat(&Token::Comma) {
            self.small_number("a number of digits")?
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

    fn small_number(&mut self, what: &str) -> Result<i64> {
        let number = match self.peek() {
            Some(Token::Number(digits)) => digits.parse().ok(),
            _ => None,
        };
        let number = number.ok_or_else(|| self.unexpected(what))?;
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

    fn nested<T>(&mut self, rule: fn(&mut Self) -> Result<T>) -> Result<T> {
        if self.depth == MAX_DEPTH {
            return Err(Error::Syntax("the condition is nested too deeply".into()));
        }
        self.depth += 1;
        let result = rule(self);
        self.depth -= 1;
        result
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
            Ok(Some(Statement::Select(Query {
                body: QueryBody::Select(select),
                ..
            }))) => select.filter.unwrap(),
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
        parsed("SELECT with, union, exists, over, rows, view FROM rank WHERE partition = except");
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
            "CREATE INDEX i ON t (a, )",
            "CREATE INDEX i ON t ()",
            "CREATE TABLE t (PRIMARY KEY (a))",
            "CREATE TABLE t (a INT, PRIMARY KEY a)",
            "CREATE TABLE t (a INT, PRIMARY KEY ())",
            "CREATE TABLE t (a INT, UNIQUE (a, b)",
            "CREATE INDEX i (a)",
            "INSERT INTO t VALUES (1,)",
            "SELECT a b FROM t",
            "SELECT * FROM t WHERE",
            "SELECT * FROM t; SELECT * FROM t",
            "SELECT (SELECT 1",
            "SELECT a IN (SELECT 1, ) FROM t",
            "SELECT EXISTS (1)",
            "SELECT 1 UNION",
            "SELECT 1 UNION ALL ORDER BY 1",
            "SELECT 1 ORDER BY 1 UNION SELECT 2",
            "(SELECT 1",
            "WITH a SELECT 1",
            "WITH a AS SELECT 1 SELECT 1",
            "WITH a AS (DELETE FROM t) SELECT 1",
            "WITH a () AS (SELECT 1) SELECT 1",
            "CREATE VIEW v",
            "CREATE VIEW v AS DELETE FROM t",
            "CREATE UNIQUE VIEW v AS SELECT 1",
            "CREATE TABLE t (a INT REFERENCES)",
            "CREATE TABLE t (a INT REFERENCES b ON DELETE)",
            "CREATE TABLE t (a INT REFERENCES b ON DELETE SET DEFAULT)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a, a) REFERENCES b)",
            "CREATE TABLE t (a INT, FOREIGN KEY (a))",
            "SELECT SUM(a) OVER FROM t",
            "SELECT SUM(a) OVER (PARTITION a) FROM t",
            "SELECT SUM(a) OVER (ROWS BETWEEN 1 PRECEDING) FROM t",
            "SELECT SUM(a) OVER (ROWS UNBOUNDED FOLLOWING) FROM t",
            "SELECT SUM(a) OVER (ROWS -1 PRECEDING) FROM t",
            "SELECT UPPER(a) OVER () FROM t",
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
            "(SELECT ",
            "EXISTS (SELECT ",
            "a IN (SELECT ",
            "(SELECT 1 FROM (SELECT ",
            "(WITH a AS (SELECT ",
            "SUM(a) OVER (ORDER BY ",
        ] {
            let sql = format!("SELECT * FROM t WHERE {} a", part.repeat(100_000));
            assert!(parse(&sql).is_err());
        }
        assert!(parse(&"(".repeat(100_000)).is_err());
        // A long flat expression is not nested, so it is fine.
        for part in ["+ a", "|| a", "::int", "-> 1"] {
            let sql = format!("SELECT * FROM t WHERE a {} = 1", part.repeat(100_000));
            assert!(parse(&sql).is_ok());
        }
    }
}
