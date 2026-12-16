//! What `site/worker.js` calls. It writes SQL to the place that `input` gives, calls
//! `run`, and reads the answer, which is JSON, from `output`.

use std::cell::RefCell;
use std::fmt::Write;
use std::io;
use std::ops::ControlFlow;
use std::sync::{Mutex, MutexGuard, PoisonError};

use gzsql::ast::Statement;
use gzsql::disk::Disk;
use gzsql::engine::{Database, Receiver};
use gzsql::error::Result;
use gzsql::lexer::split_statements;
use gzsql::parser::parse;
use gzsql::value::{DataType, Value};

/// More rows than this are counted but not shown.
const SHOWN_ROWS: usize = 500;
/// 32 MB of pages.
const CACHE_PAGES: usize = 8192;

thread_local! {
    static INPUT: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    static OUTPUT: RefCell<String> = const { RefCell::new(String::new()) };
    static DATABASE: RefCell<Option<Database>> = const { RefCell::new(None) };
}

/// Makes room for `len` bytes of SQL and tells where it is.
#[unsafe(no_mangle)]
pub extern "C" fn input(len: usize) -> *mut u8 {
    INPUT.with_borrow_mut(|input| {
        input.clear();
        input.resize(len, 0);
        input.as_mut_ptr()
    })
}

/// Where the last answer is.
#[unsafe(no_mangle)]
pub extern "C" fn output() -> *const u8 {
    OUTPUT.with_borrow(|output| output.as_ptr())
}

/// Runs the statements up to the first error, and gives the length of the answer.
#[unsafe(no_mangle)]
pub extern "C" fn run() -> usize {
    let sql = INPUT.with_borrow(|input| String::from_utf8_lossy(input).into_owned());
    let answer = DATABASE.with_borrow_mut(|db| answer(db, &sql));
    OUTPUT.with_borrow_mut(|output| {
        *output = answer;
        output.len()
    })
}

/// A list with an object for each statement.
fn answer(db: &mut Option<Database>, sql: &str) -> String {
    let (statements, rest) = split_statements(sql);
    let mut answers = Vec::new();
    for sql in statements.into_iter().chain([rest]) {
        match run_statement(db, sql) {
            Ok(None) => {}
            Ok(Some(answer)) => answers.push(answer),
            Err(e) => {
                answers.push(format!("{{\"error\":{}}}", quoted(&e.to_string())));
                break;
            }
        }
    }
    format!("[{}]", answers.join(","))
}

fn run_statement(db: &mut Option<Database>, sql: &str) -> Result<Option<String>> {
    let Some(statement) = parse(sql)? else {
        return Ok(None);
    };
    let db = match db {
        Some(db) => db,
        None => {
            let disk = Box::new(MemoryDisk::default());
            let new = Database::with_disk(disk, CACHE_PAGES)?;
            new.set_sort_memory(usize::MAX); // there are no files to sort with
            db.insert(new)
        }
    };
    if let Statement::Select(_) | Statement::Explain(_) | Statement::Show(_) = statement {
        let mut rows = Rows::default();
        db.query(&statement, &mut rows)?;
        let Rows {
            columns,
            rows,
            count,
        } = rows;
        return Ok(Some(format!(
            "{{\"columns\":[{columns}],\"rows\":[{rows}],\"count\":{count}}}"
        )));
    }
    let output = db.run(statement)?;
    if let gzsql::engine::Output::Rows { columns, rows } = output {
        // Those of RETURNING.
        let mut all = Rows::default();
        for name in columns {
            all.add_column(&name, None);
        }
        for row in rows {
            let _ = all.row(row);
        }
        return Ok(Some(format!(
            "{{\"columns\":[{}],\"rows\":[{}],\"count\":{}}}",
            all.columns, all.rows, all.count
        )));
    }
    let (what, rows) = output.summary();
    let rows = rows.map_or("null".into(), |n| n.to_string());
    Ok(Some(format!(
        "{{\"done\":{},\"changed\":{rows}}}",
        quoted(what)
    )))
}

/// Writes a result as JSON while it comes.
#[derive(Default)]
struct Rows {
    columns: String,
    rows: String,
    count: usize,
}

impl Rows {
    fn add_column(&mut self, name: &str, data_type: Option<DataType>) {
        let is_number = matches!(
            data_type,
            Some(DataType::Int | DataType::Float | DataType::Decimal)
        );
        let comma = if self.columns.is_empty() { "" } else { "," };
        let name = quoted(name);
        let _ = write!(
            self.columns,
            "{comma}{{\"name\":{name},\"number\":{is_number}}}"
        );
    }
}

impl Receiver for Rows {
    fn columns(&mut self, columns: Vec<(String, DataType)>) -> ControlFlow<()> {
        for (name, data_type) in columns {
            self.add_column(&name, Some(data_type));
        }
        ControlFlow::Continue(())
    }

    fn row(&mut self, row: Vec<Value>) -> ControlFlow<()> {
        self.count += 1;
        if self.count <= SHOWN_ROWS {
            let cells = row.iter().map(|value| match value {
                Value::Null => "null".into(),
                value => quoted(&value.to_string()),
            });
            let comma = if self.count == 1 { "" } else { "," };
            let cells = cells.collect::<Vec<_>>().join(",");
            let _ = write!(self.rows, "{comma}[{cells}]");
        }
        ControlFlow::Continue(())
    }
}

fn quoted(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", u32::from(c)); // all are below 0xA0
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The file. It is gone with the page.
#[derive(Default)]
struct MemoryDisk(Mutex<Vec<u8>>);

impl MemoryDisk {
    fn bytes(&self) -> MutexGuard<'_, Vec<u8>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Disk for MemoryDisk {
    fn len(&self) -> io::Result<u64> {
        Ok(self.bytes().len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let bytes = self.bytes();
        let part = bytes
            .get(offset as usize..)
            .and_then(|b| b.get(..buf.len()));
        buf.copy_from_slice(part.ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut bytes = self.bytes();
        let at = offset as usize;
        let len = bytes.len().max(at + data.len());
        bytes.resize(len, 0);
        bytes[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.bytes().resize(len as usize, 0);
        Ok(())
    }
}
