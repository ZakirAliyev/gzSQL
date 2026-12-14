//! The `gzsql` terminal program.

use std::io::{self, BufRead, IsTerminal, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::ops::ControlFlow;
use std::process::ExitCode;

use gzsql::ast::{Column, Default, IndexKind, OnDelete, Statement};
use gzsql::catalog::{Index, Table};
use gzsql::engine::{Database, Output, Receiver};
use gzsql::error::Result;
use gzsql::lexer::split_statements;
use gzsql::parser::parse;
use gzsql::server;
use gzsql::value::{DataType, Value};

const HELP: &str = "\
End every SQL statement with ';'. It may span several lines.

  CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL,
    email TEXT UNIQUE, score FLOAT DEFAULT 0, active BOOL);
  INSERT INTO users (name, active) VALUES ('Aysel', true) RETURNING id;
  SELECT name FROM users WHERE score > 5 AND active = true;
  SELECT DISTINCT name FROM users WHERE name LIKE 'A%' OR id IN (1, 2);
  SELECT name, CASE WHEN score >= 5 THEN 'pass' ELSE 'fail' END FROM users;
  SELECT u.name, o.total FROM users u JOIN orders o ON o.user_id = u.id
    ORDER BY o.total DESC LIMIT 10;
  SELECT user_id, COUNT(*), SUM(total) AS sum FROM orders
    GROUP BY user_id HAVING COUNT(*) > 1 ORDER BY sum DESC;
  UPDATE users SET score = score + 1 WHERE id = 1;
  DELETE FROM users WHERE active = false;
  CREATE INDEX users_name ON users (name);   also (name, score)
  ALTER TABLE users ADD city TEXT;   also DROP city, RENAME city TO town,
                                     RENAME TO people
  DROP INDEX users_name;
  DROP TABLE IF EXISTS users;

  CREATE TABLE bills (id SERIAL PRIMARY KEY, total DECIMAL(10, 2),
    made TIMESTAMP DEFAULT NOW(), due DATE, data JSON);
  SELECT ROUND(total * 1.18, 2), UPPER(data ->> 'city') FROM bills
    WHERE due < CURRENT_DATE AND EXTRACT(YEAR FROM made) = 2026;

  CREATE TABLE orders (id SERIAL PRIMARY KEY,
    user_id INT REFERENCES users (id) ON DELETE CASCADE, total DECIMAL(10, 2));
  SELECT name FROM users WHERE id IN (SELECT user_id FROM orders);
  SELECT name, (SELECT COUNT(*) FROM orders o WHERE o.user_id = u.id) AS orders
    FROM users u;
  WITH sums AS (SELECT user_id, SUM(total) AS sum FROM orders GROUP BY user_id)
    SELECT u.name, s.sum FROM users u JOIN sums s ON s.user_id = u.id;
  SELECT name FROM users UNION SELECT city FROM places;
                                     also UNION ALL, INTERSECT, EXCEPT
  SELECT *, RANK() OVER (PARTITION BY user_id ORDER BY total DESC) FROM orders;
  CREATE VIEW big AS SELECT * FROM orders WHERE total > 100;
  DROP VIEW big;

  Types: INT, FLOAT, DECIMAL(digits, after point), TEXT, BOOL, DATE, TIMESTAMP,
  BLOB, JSON, SERIAL. The README lists the functions.

  EXPLAIN SELECT ...;   show how a query would run

  BEGIN;     start a transaction: nothing is saved until COMMIT
  COMMIT;    save everything since BEGIN
  ROLLBACK;  undo everything since BEGIN

  .tables   list the tables with their columns and indexes, and the views
  .help     show this text
  .exit     quit";

/// Not 5432, where PostgreSQL itself usually is.
const DEFAULT_PORT: u16 = 5433;

const USAGE: &str = "\
usage: gzsql [database file]                open it here (default: gzsql.db)
       gzsql serve <database file> [port]   let PostgreSQL clients on this
                                            computer connect (default: 5433)";

fn main() -> ExitCode {
    let builder = std::thread::Builder::new().stack_size(server::STACK_SIZE);
    let result = builder.spawn(start).map(|thread| thread.join());
    match result {
        Ok(Ok(code)) => code,
        // A panic has been reported already.
        Ok(Err(_)) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn start() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let port = |text: &str| text.parse::<u16>().ok();
    let (path, result) = match args[..] {
        ["serve", path] => (path, serve(path, DEFAULT_PORT)),
        ["serve", path, text] if let Some(port) = port(text) => (path, serve(path, port)),
        [] => ("gzsql.db", run("gzsql.db")),
        [path] if path != "serve" && !path.starts_with('-') => (path, run(path)),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("{path}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn serve(path: &str, port: u16) -> Result<bool> {
    let db = Database::open(path)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let port = listener.local_addr()?.port();
    println!("gzSQL {} - {path}", env!("CARGO_PKG_VERSION"));
    println!("Listening on 127.0.0.1:{port}. Connect with: psql -h 127.0.0.1 -p {port}");
    println!("There is no password: every program on this computer can connect.");
    println!("Press Ctrl-C to stop. Saved data is safe at any moment.");
    server::serve(db, listener)?;
    Ok(true)
}

/// Returns false if a statement failed while input came from a file or pipe.
fn run(path: &str) -> Result<bool> {
    let mut db = Database::open(path)?;
    let mut stdin = io::stdin().lock();
    let mut out = io::stdout().lock();
    let interactive = io::stdin().is_terminal();
    if interactive {
        writeln!(out, "gzSQL {} - {path}", env!("CARGO_PKG_VERSION"))?;
        writeln!(out, "Type .help for help, .exit to quit.")?;
    }

    let mut ok = true;
    let mut buffer = String::new();
    loop {
        if interactive {
            let waiting = !buffer.trim().is_empty();
            let prompt = match (waiting, db.in_transaction()) {
                (true, _) => "  ...> ",
                (false, true) => "gzsql*> ",
                (false, false) => "gzsql> ",
            };
            write!(out, "{prompt}")?;
            out.flush()?;
        }
        let mut line = String::new();
        if stdin.read_line(&mut line)? == 0 {
            if interactive {
                writeln!(out)?; // Ctrl-D leaves the cursor after the prompt
            }
            break;
        }

        if buffer.trim().is_empty() && line.trim_start().starts_with('.') {
            match line.trim() {
                ".exit" | ".quit" => {
                    buffer.clear();
                    break;
                }
                ".help" => writeln!(out, "{HELP}")?,
                ".tables" => print_tables(&mut out, &db)?,
                other => {
                    ok = false;
                    eprintln!("unknown command {other}; try .help");
                }
            }
            continue;
        }

        buffer.push_str(&line);
        let (statements, rest) = split_statements(&buffer);
        for sql in statements {
            ok &= run_statement(&mut out, &mut db, sql)?;
        }
        buffer = rest.to_string();
    }

    // The last statement of a file may lack its ';'.
    if !interactive {
        ok &= run_statement(&mut out, &mut db, &buffer)?;
    }
    if db.in_transaction() {
        ok = false;
        eprintln!("there was no COMMIT, so the open transaction was undone");
    }
    Ok(ok || interactive)
}

fn run_statement(out: &mut impl Write, db: &mut Database, sql: &str) -> Result<bool> {
    let output = match parse(sql) {
        Ok(None) => Ok(Output::Nothing),
        Ok(Some(statement @ (Statement::Select(_) | Statement::Explain(_)))) => {
            let mut printer = Printer::new(out);
            let result = db.query(&statement, &mut printer);
            printer.finish(result.is_ok())?;
            result.map(|()| Output::Nothing)
        }
        Ok(Some(statement)) => db.run(statement),
        Err(e) => Err(e),
    };
    match output {
        Ok(Output::Nothing) => {}
        Ok(Output::TableCreated) => writeln!(out, "Table created.")?,
        Ok(Output::IndexCreated) => writeln!(out, "Index created.")?,
        Ok(Output::ViewCreated) => writeln!(out, "View created.")?,
        Ok(Output::TableDropped) => writeln!(out, "Table dropped.")?,
        Ok(Output::IndexDropped) => writeln!(out, "Index dropped.")?,
        Ok(Output::ViewDropped) => writeln!(out, "View dropped.")?,
        Ok(Output::TableAltered) => writeln!(out, "Table changed.")?,
        Ok(Output::Skipped(_)) => writeln!(out, "Nothing to do.")?,
        Ok(Output::Inserted(n)) => writeln!(out, "{} inserted.", count_rows(n))?,
        Ok(Output::Updated(n)) => writeln!(out, "{} updated.", count_rows(n))?,
        Ok(Output::Deleted(n)) => writeln!(out, "{} deleted.", count_rows(n))?,
        Ok(Output::Begun) => writeln!(out, "Transaction started.")?,
        Ok(Output::Committed) => writeln!(out, "Transaction saved.")?,
        Ok(Output::RolledBack) => writeln!(out, "Transaction undone.")?,
        Ok(Output::Rows { columns, rows }) => {
            let mut printer = Printer::new(out);
            printer.names = columns;
            let _ = rows.into_iter().try_for_each(|row| printer.row(row));
            printer.finish(true)?;
        }
        Err(e) => {
            eprintln!("{e}");
            return Ok(false);
        }
    }
    Ok(true)
}

fn print_tables(out: &mut impl Write, db: &Database) -> io::Result<()> {
    if db.tables().is_empty() && db.views().is_empty() {
        writeln!(out, "No tables yet.")?;
    }
    for (name, table) in db.tables() {
        let columns: Vec<String> = table
            .columns
            .iter()
            .enumerate()
            .map(|(i, column)| {
                let is_primary = |x: &Index| x.columns == [i] && x.kind == IndexKind::Primary;
                let mut text = describe_column(column, table.indexes.iter().any(is_primary));
                text.push_str(&describe_references(db, table, i));
                text
            })
            .collect();
        writeln!(out, "{name} ({})", columns.join(", "))?;
        for index in &table.indexes {
            let columns = index
                .columns
                .iter()
                .map(|i| table.columns[*i].name.as_str());
            let columns: Vec<&str> = columns.collect();
            let kind = match index.kind {
                IndexKind::Plain => "",
                IndexKind::Unique => "unique ",
                IndexKind::Primary if columns.len() > 1 => "primary key ",
                IndexKind::Primary => "unique ",
            };
            writeln!(out, "  {kind}index {} ({})", index.name, columns.join(", "))?;
        }
    }
    for (name, view) in db.views() {
        let columns = view.columns.as_ref();
        let columns = columns.map_or(String::new(), |c| format!(" ({})", c.join(", ")));
        writeln!(out, "view {name}{columns} AS {}", view.sql)?;
    }
    Ok(())
}

fn describe_references(db: &Database, table: &Table, column: usize) -> String {
    let mut text = String::new();
    for key in table.foreign_keys.iter().filter(|key| key.column == column) {
        if let Some((name, parent)) = db.table_by_id(key.parent) {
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

/// Prints rows as a table while they come.
struct Printer<'a, W: Write> {
    out: &'a mut W,
    names: Vec<String>,
    /// The first rows wait, to see how wide the columns must be.
    waiting: Vec<Vec<String>>,
    /// Known once these rows are printed.
    widths: Option<Vec<usize>>,
    count: usize,
    result: io::Result<()>,
}

/// Later rows may be wider than these, which moves their columns.
const MEASURED_ROWS: usize = 10_000;

impl<'a, W: Write> Printer<'a, W> {
    fn new(out: &'a mut W) -> Printer<'a, W> {
        Printer {
            out,
            names: Vec::new(),
            waiting: Vec::new(),
            widths: None,
            count: 0,
            result: Ok(()),
        }
    }

    fn print_waiting(&mut self) -> io::Result<()> {
        let names = self.names.iter().enumerate();
        let widths = names.map(|(i, name)| {
            let longest = self.waiting.iter().map(|row| row[i].chars().count()).max();
            longest.unwrap_or(0).max(name.chars().count())
        });
        let widths: Vec<usize> = widths.collect();
        print_line(self.out, &self.names, &widths)?;
        let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
        writeln!(self.out, "-{}-", rule.join("-+-"))?;
        for row in self.waiting.drain(..) {
            print_line(self.out, &row, &widths)?;
        }
        self.widths = Some(widths);
        Ok(())
    }

    fn add(&mut self, row: &[Value]) -> io::Result<()> {
        self.count += 1;
        let cells: Vec<String> = row.iter().map(cell).collect();
        if let Some(widths) = &self.widths {
            return print_line(self.out, &cells, widths);
        }
        self.waiting.push(cells);
        if self.waiting.len() == MEASURED_ROWS {
            self.print_waiting()?;
        }
        Ok(())
    }

    fn finish(mut self, is_complete: bool) -> io::Result<()> {
        self.result?;
        self.result = Ok(());
        if is_complete && self.widths.is_none() {
            self.print_waiting()?;
        }
        if is_complete {
            writeln!(self.out, "({})", count_rows(self.count))?;
        }
        Ok(())
    }
}

impl<W: Write> Receiver for Printer<'_, W> {
    fn columns(&mut self, columns: Vec<(String, DataType)>) -> ControlFlow<()> {
        self.names = columns.into_iter().map(|(name, _)| name).collect();
        ControlFlow::Continue(())
    }

    fn row(&mut self, row: Vec<Value>) -> ControlFlow<()> {
        self.result = self.add(&row);
        if self.result.is_ok() {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }
}

fn print_line(out: &mut impl Write, cells: &[String], widths: &[usize]) -> io::Result<()> {
    let padded: Vec<String> = cells
        .iter()
        .zip(widths)
        .map(|(cell, width)| format!("{cell:<width$}"))
        .collect();
    writeln!(out, " {}", padded.join(" | ").trim_end())
}

/// Control characters such as a newline would break the table, so escape them.
fn cell(value: &Value) -> String {
    let mut text = String::new();
    for c in value.to_string().chars() {
        if c.is_control() {
            text.extend(c.escape_default());
        } else {
            text.push(c);
        }
    }
    text
}

fn count_rows(n: usize) -> String {
    format!("{n} row{}", if n == 1 { "" } else { "s" })
}
