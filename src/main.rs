//! The `gzsql` terminal program.

use std::io::{self, BufRead, IsTerminal, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::ops::ControlFlow;
use std::process::ExitCode;

use gzsql::ast::Statement;
use gzsql::client::{Client, Done};
use gzsql::engine::{Collected, Database, Output, Receiver};
use gzsql::error::{Error, Result};
use gzsql::lexer::split_statements;
use gzsql::pager::PAGE_SIZE;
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
  BLOB, JSON, SERIAL. docs/SQL.md lists the functions.

  EXPLAIN SELECT ...;   show how a query would run

  BEGIN;     start a transaction: nothing is saved until COMMIT
  COMMIT;    save everything since BEGIN
  ROLLBACK;  undo everything since BEGIN

  CREATE USER admin PASSWORD 'secret' SUPERUSER;   who uses a server must log
                                     in once there are users
  CREATE USER aysel PASSWORD 'secret';
  ALTER USER aysel PASSWORD 'new';   also SUPERUSER, NOSUPERUSER
  GRANT SELECT, INSERT ON orders TO aysel;
  REVOKE ALL ON orders FROM aysel;   rights: SELECT, INSERT, UPDATE, DELETE, ALL
  DROP USER aysel;

  BACKUP TO 'copy.gzsql';   write a copy to a new file; others can go on working
  KEEP HISTORY FOR 7 DAYS;  from now on; also FOREVER, and KEEP NO HISTORY
  SELECT * FROM users AS OF '2026-12-16 10:30';   the rows of that time (UTC)
  SHOW HISTORY;
  VACUUM;                   make the file as small as possible

  .tables   list the tables with their columns and indexes, and the views
  .users    list the users and their rights
  .help     show this text
  .exit     quit";

/// Not 5432, where PostgreSQL itself usually is.
const DEFAULT_PORT: u16 = 5433;

const USAGE: &str = "\
usage: gzsql [database file]                open it here (default: gzsql.db)
       gzsql serve <database file> [port]   let programs on this computer
                                            connect to it (default: 5433)
       gzsql connect [[user@]host[:port]]   connect to a server (default: your
                                            name at 127.0.0.1:5433)
       gzsql check <database file>          look for damage
       gzsql restore <backup> <new file>    check a backup and make a database
                                            of it

A backup is made with the statement BACKUP TO 'new file', also on a server.
`connect` asks for the password, or takes it from GZSQL_PASSWORD.";

/// Without all that they need, these are mistakes and not names of files.
const COMMANDS: [&str; 3] = ["serve", "check", "restore"];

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
        ["connect"] => ("connect", connect("")),
        ["connect", target] => (target, connect(target)),
        ["check", path] => (path, check(path)),
        ["restore", backup, path] => (backup, restore(backup, path)),
        ["--version" | "-V"] => {
            println!("gzSQL {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        [] => ("gzsql.db", open("gzsql.db")),
        [path] if !COMMANDS.contains(&path) && !path.starts_with('-') => (path, open(path)),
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
    println!("Listening on 127.0.0.1:{port}. Connect with one of:");
    println!("  gzsql connect 127.0.0.1:{port}");
    println!("  psql -h 127.0.0.1 -p {port}");
    if db.users().is_empty() {
        println!("There is no password: every program on this computer can connect.");
        println!("CREATE USER name PASSWORD '...' SUPERUSER changes that.");
    }
    println!("Press Ctrl-C to stop. Saved data is safe at any moment.");
    server::serve(db, listener)?;
    Ok(true)
}

fn check(path: &str) -> Result<bool> {
    let mut db = Database::open_read_only(path)?;
    let (pages, free) = db.check()?;
    let size = |pages: u32| f64::from(pages) * PAGE_SIZE as f64 / f64::from(1 << 20);
    println!(
        "{path}: no damage found. {:.1} MB, of which {:.1} MB are free.",
        size(pages),
        size(free)
    );
    Ok(true)
}

fn restore(backup: &str, path: &str) -> Result<bool> {
    let mut db = Database::open_read_only(backup)?;
    db.check()?;
    db.run(Statement::Backup(path.into()))?;
    println!("{path}: restored from {backup}.");
    Ok(true)
}

/// Where statements run.
enum Place {
    File(Box<Database>),
    Server(Client),
}

fn open(path: &str) -> Result<bool> {
    let db = Database::open(path)?;
    let title = format!("gzSQL {} - {path}", env!("CARGO_PKG_VERSION"));
    run(Place::File(Box::new(db)), &title)
}

/// `target` is `user@host:port`, and each part may be missing.
fn connect(target: &str) -> Result<bool> {
    let (user, address) = match target.rsplit_once('@') {
        Some((user, address)) => (user.to_string(), address),
        None => {
            let names = ["USER", "USERNAME"].into_iter();
            let name = names.filter_map(|name| std::env::var(name).ok()).next();
            (name.unwrap_or_default(), target)
        }
    };
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().map_err(|_| bad_port(port))?),
        None => (address, DEFAULT_PORT),
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let client = Client::connect((host, port), &user, || {
        std::env::var("GZSQL_PASSWORD").or_else(|_| Ok(ask_password(&user)?))
    })?;
    let title = format!("gzSQL {} - {user}@{host}:{port}", client.version());
    run(Place::Server(client), &title)
}

fn bad_port(port: &str) -> Error {
    Error::Query(format!("\"{port}\" is no port number"))
}

/// Asks at the terminal, even if the statements come from a file.
#[cfg(unix)]
fn ask_password(user: &str) -> io::Result<String> {
    use std::io::Read;
    use std::process::Command;
    let terminal = std::fs::File::options()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|_| io::Error::other("no terminal to ask for the password; set GZSQL_PASSWORD"))?;
    // The standard library cannot hide what is typed, but this program can.
    let stty = |args: &[&str]| {
        let mut stty = Command::new("stty");
        let output = stty.args(args).stdin(terminal.try_clone()?).output()?;
        if output.status.success() {
            return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
        }
        Err(io::Error::other("the terminal cannot hide the password"))
    };
    let usual = stty(&["-g"])?;
    write!(&terminal, "Password for {user}: ")?;
    // Ctrl-C arrives as a byte, or it would leave the terminal as it is now.
    stty(&["-echo", "-icanon", "-isig", "min", "1", "time", "0"])?;
    let bytes = io::BufReader::new(&terminal).bytes();
    let password = read_hidden(bytes, |byte| byte & 0xc0 == 0x80);
    stty(&[&usual])?;
    writeln!(&terminal)?;
    let Some(password) = password? else {
        std::process::exit(130);
    };
    String::from_utf8(password).map_err(|_| io::Error::other("the password is not in UTF-8"))
}

/// Reads a line, key by key, in UTF-8 or UTF-16. `is_rest` tells whether
/// something belongs to the character before it. `None` means Ctrl-C.
#[cfg(any(unix, windows))]
fn read_hidden<T: Copy + Into<u32>>(
    keys: impl Iterator<Item = io::Result<T>>,
    is_rest: fn(u32) -> bool,
) -> io::Result<Option<Vec<T>>> {
    let mut line = Vec::new();
    for key in keys {
        let key = key?;
        match key.into() {
            10 | 13 | 4 => break, // Enter or Ctrl-D
            3 => return Ok(None),
            21 => line.clear(), // Ctrl-U
            // Backspace takes a whole character.
            8 | 127 => while line.pop().is_some_and(|part: T| is_rest(part.into())) {},
            _ => line.push(key),
        }
    }
    Ok(Some(line))
}

#[cfg(windows)]
fn ask_password(user: &str) -> io::Result<String> {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    // The standard library cannot hide what is typed, but the system's library,
    // which it uses itself, can.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetConsoleMode(console: *mut c_void, mode: *mut u32) -> i32;
        fn SetConsoleMode(console: *mut c_void, mode: u32) -> i32;
        fn ReadConsoleW(
            console: *mut c_void,
            buffer: *mut u16,
            length: u32,
            read: *mut u32,
            control: *mut c_void,
        ) -> i32;
    }
    // Ctrl-C arrives as a key, or it would leave the console as it is now.
    const CTRL_C_LINES_AND_ECHO: u32 = 1 | 2 | 4;

    let open = |name: &str| {
        let file = std::fs::File::options().read(true).write(true).open(name);
        file.map_err(|_| io::Error::other("no console to ask for the password; set GZSQL_PASSWORD"))
    };
    let (input, mut output) = (open("CONIN$")?, open("CONOUT$")?);
    let console = input.as_raw_handle();
    let check = |result: i32| match result {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    };
    let mut usual = 0;
    // SAFETY: this and the calls below are declared as in the system's
    // documentation. The handle is open as long as `input`, and the pointers
    // are to variables that live longer than the call.
    check(unsafe { GetConsoleMode(console, &mut usual) })?;
    write!(output, "Password for {user}: ")?;
    check(unsafe { SetConsoleMode(console, usual & !CTRL_C_LINES_AND_ECHO) })?;
    let keys = std::iter::from_fn(|| {
        let (mut key, mut read) = (0_u16, 0);
        let nothing = std::ptr::null_mut();
        let result = check(unsafe { ReadConsoleW(console, &mut key, 1, &mut read, nothing) });
        match result {
            Ok(()) if read == 0 => None,
            result => Some(result.map(|()| key)),
        }
    });
    let password = read_hidden(keys, |part| (0xdc00..0xe000).contains(&part));
    check(unsafe { SetConsoleMode(console, usual) })?;
    writeln!(output)?;
    let Some(password) = password? else {
        std::process::exit(130);
    };
    String::from_utf16(&password).map_err(|_| io::Error::other("the password is not in UTF-16"))
}

#[cfg(not(any(unix, windows)))]
fn ask_password(_: &str) -> io::Result<String> {
    Err(io::Error::other("set GZSQL_PASSWORD to the password"))
}

/// Returns false if a statement failed while input came from a file or pipe.
fn run(mut place: Place, title: &str) -> Result<bool> {
    let mut stdin = io::stdin().lock();
    let mut out = io::stdout().lock();
    let interactive = io::stdin().is_terminal();
    if interactive {
        writeln!(out, "{title}")?;
        writeln!(out, "Type .help for help, .exit to quit.")?;
    }

    let mut ok = true;
    let mut buffer = String::new();
    loop {
        if interactive {
            let waiting = !buffer.trim().is_empty();
            let prompt = match (waiting, place.in_transaction()) {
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
                ".tables" => ok &= print_tables(&mut out, &mut place)?,
                ".users" => ok &= run_statement(&mut out, &mut place, "SHOW USERS")?,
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
            ok &= run_statement(&mut out, &mut place, sql)?;
        }
        buffer = rest.to_string();
    }

    // The last statement of a file may lack its ';'.
    if !interactive {
        ok &= run_statement(&mut out, &mut place, &buffer)?;
    }
    if place.in_transaction() {
        ok = false;
        eprintln!("there was no COMMIT, so the open transaction was undone");
    }
    Ok(ok || interactive)
}

impl Place {
    fn in_transaction(&self) -> bool {
        match self {
            Place::File(db) => db.in_transaction(),
            Place::Server(client) => client.in_transaction(),
        }
    }

    fn run(&mut self, sql: &str, receiver: &mut dyn Receiver) -> Result<Done> {
        let db = match self {
            Place::File(db) => db,
            Place::Server(client) => return interrupt::watch(client, sql, receiver),
        };
        let Some(statement) = parse(sql)? else {
            return Ok(Done {
                what: String::new(),
                rows: None,
            });
        };
        let output = if statement.is_query() {
            db.query(&statement, receiver)?;
            return Ok(Done {
                what: "SELECT".into(),
                rows: None,
            });
        } else {
            db.run(statement)?
        };
        let (what, count) = output.summary();
        if let Output::Rows { columns, rows } = output {
            // Nobody looks at the types.
            let columns = columns.into_iter().map(|name| (name, DataType::Text));
            let _ = receiver.columns(columns.collect());
            let _ = rows.into_iter().try_for_each(|row| receiver.row(row));
        }
        Ok(Done {
            what: what.into(),
            rows: count,
        })
    }
}

/// Lets Ctrl-C stop a statement on the server instead of this program.
mod interrupt {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::thread;
    use std::time::Duration;

    use gzsql::client::{Client, Done};
    use gzsql::engine::Receiver;
    use gzsql::error::Result;

    static PRESSED: AtomicBool = AtomicBool::new(false);

    pub fn watch(client: &mut Client, sql: &str, receiver: &mut dyn Receiver) -> Result<Done> {
        let canceller = client.canceller();
        let (done, is_done) = channel::<()>();
        PRESSED.store(false, Ordering::Relaxed);
        listen(true);
        let result = thread::scope(|scope| {
            scope.spawn(move || {
                // Ends when `done` is dropped.
                let pause = Duration::from_millis(50);
                let mut times = 0;
                while is_done.recv_timeout(pause) == Err(RecvTimeoutError::Timeout) {
                    if PRESSED.swap(false, Ordering::Relaxed) {
                        times += 1;
                        if times > 1 {
                            // The server does not answer any more.
                            std::process::exit(130);
                        }
                        let _ = canceller.cancel();
                    }
                }
            });
            let result = client.query(sql, &[], receiver);
            drop(done);
            result
        });
        listen(false);
        result
    }

    /// Between statements Ctrl-C ends the program, as usual.
    #[cfg(unix)]
    fn listen(is_on: bool) {
        // The standard library has no signals, but the system's library, which
        // it uses itself, does. The number is the same on all systems.
        unsafe extern "C" {
            fn signal(number: i32, handler: usize) -> usize;
        }
        extern "C" fn note(_: i32) {
            PRESSED.store(true, Ordering::Relaxed);
        }
        const CTRL_C: i32 = 2;
        const AS_USUAL: usize = 0;
        let handler = if is_on {
            note as extern "C" fn(i32) as usize
        } else {
            AS_USUAL
        };
        // SAFETY: this is how C declares the function, and the handler only
        // sets a flag, which is allowed at any moment.
        unsafe {
            signal(CTRL_C, handler);
        }
    }

    #[cfg(windows)]
    fn listen(is_on: bool) {
        type Handler = extern "system" fn(u32) -> i32;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCtrlHandler(handler: Handler, add: i32) -> i32;
        }
        /// Says whether nothing more is to be done.
        extern "system" fn note(event: u32) -> i32 {
            const CTRL_C: u32 = 0;
            if event == CTRL_C {
                PRESSED.store(true, Ordering::Relaxed);
            }
            i32::from(event == CTRL_C)
        }
        // SAFETY: this is how the system declares the function, and the handler
        // only sets a flag.
        unsafe {
            SetConsoleCtrlHandler(note, i32::from(is_on));
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn listen(_: bool) {}
}

/// Returns false if the statement failed. An error means that no other can run.
fn run_statement(out: &mut impl Write, place: &mut Place, sql: &str) -> Result<bool> {
    let mut printer = Printer::new(out);
    let result = place.run(sql, &mut printer);
    printer.finish(result.is_ok())?;
    let done = match result {
        Ok(done) => done,
        Err(e) if matches!(place, Place::Server(client) if client.is_lost()) => return Err(e),
        Err(e) => {
            eprintln!("{e}");
            return Ok(false);
        }
    };
    let rows = || count_rows(done.rows.unwrap_or(0));
    let text = match done.what.as_str() {
        "CREATE TABLE" => "Table created.",
        "CREATE INDEX" => "Index created.",
        "CREATE VIEW" => "View created.",
        "CREATE USER" => "User created.",
        "DROP TABLE" => "Table dropped.",
        "DROP INDEX" => "Index dropped.",
        "DROP VIEW" => "View dropped.",
        "DROP USER" => "User dropped.",
        "ALTER TABLE" => "Table changed.",
        "ALTER USER" => "User changed.",
        "GRANT" => "Rights given.",
        "REVOKE" => "Rights taken.",
        "BACKUP" => "Backup written.",
        "KEEP HISTORY" => "Saved how long history is kept.",
        "VACUUM" => "Free space given back.",
        "BEGIN" => "Transaction started.",
        "COMMIT" => "Transaction saved.",
        "ROLLBACK" => "Transaction undone.",
        "SKIPPED" => "Nothing to do.",
        "INSERT" => &format!("{} inserted.", rows()),
        "UPDATE" => &format!("{} updated.", rows()),
        "DELETE" => &format!("{} deleted.", rows()),
        _ => return Ok(true), // the rows are the answer
    };
    writeln!(out, "{text}")?;
    Ok(true)
}

fn print_tables(out: &mut impl Write, place: &mut Place) -> Result<bool> {
    let mut found = Collected::default();
    if let Err(e) = place.run("SHOW TABLES", &mut found) {
        eprintln!("{e}");
        return Ok(false);
    }
    if found.rows.is_empty() {
        writeln!(out, "No tables yet.")?;
    }
    for line in found.rows.iter().flatten() {
        writeln!(out, "{line}")?;
    }
    Ok(true)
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
    /// Whether there is anything to print, even if there are no rows.
    has_columns: bool,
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
            has_columns: false,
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
        if !self.has_columns {
            return Ok(());
        }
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
        self.has_columns = true;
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
