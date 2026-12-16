//! Talks to one client in version 3 of the PostgreSQL protocol, so that `psql`
//! and the usual PostgreSQL libraries can connect.
//!
//! A message is a letter, a length (i32, counting itself), and the content. All
//! numbers are big-endian. See "Frontend/Backend Protocol" in the PostgreSQL
//! manual. A client sends either a simple query ('Q': text in, rows out) or, to
//! pass parameters, a series: Parse, Bind, Describe, Execute, Sync.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::ops::ControlFlow;
use std::time::Duration;

use crate::ast::Statement;
use crate::datetime::{self, MICROS_PER_DAY};
use crate::decimal::Decimal;
use crate::describe::Description;
use crate::engine::{Collected, Output, Receiver};
use crate::error::{Error, Result};
use crate::lexer::split_statements;
use crate::login::{self, Verifier, from_base64, to_base64};
use crate::native;
use crate::parser::{parse, parse_with};
use crate::server::{Finished, Link, Login};
use crate::value::{DataType, Value};
use crate::wire::{self, MAX_MESSAGE, MAX_STARTUP, bad_message, message, read_content, send};

const PROTOCOL_3: u32 = 3 << 16;
const CANCEL: u32 = 80_877_102;
const SSL: u32 = 80_877_103;
const GSS: u32 = 80_877_104;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

pub fn run(stream: TcpStream, link: Link) {
    // An error here means that the client is gone or does not speak the
    // protocol. Either way there is nobody to tell.
    let _ = serve(stream, link);
}

fn serve(stream: TcpStream, link: Link) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(STARTUP_TIMEOUT))?;
    let mut input = BufReader::new(stream.try_clone()?);
    let output = BufWriter::new(stream);
    if input.fill_buf()?.first() == wire::HELLO.first() {
        return native::run(input, output, link);
    }
    match Connection::start(input, output, link)? {
        Some(mut connection) => connection.serve(),
        None => Ok(()),
    }
}

/// Tells a client that there are too many connections.
pub fn refuse(mut stream: TcpStream) {
    let mut out = Vec::new();
    error_message(&mut out, "FATAL", "53300", "too many connections");
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = stream.write_all(&out);
}

struct Connection {
    link: Link,
    input: BufReader<TcpStream>,
    output: BufWriter<TcpStream>,
    in_transaction: bool,
    statements: HashMap<String, Prepared>,
    portals: HashMap<String, Portal>,
}

/// A statement from Parse, waiting for its parameters.
struct Prepared {
    sql: String,
    /// Type numbers given by the client; 0 where it left the choice to us.
    declared: Vec<u32>,
    description: Description,
}

/// A statement with its parameters, from Bind.
struct Portal {
    /// `None` if it is empty or was already run.
    statement: Option<Statement>,
    is_empty: bool,
    columns: Option<Vec<(String, DataType)>>,
    /// For each column, whether the client wants it in binary.
    binary: Vec<bool>,
    /// Rows that the client has not asked for yet.
    rows: VecDeque<Vec<Value>>,
    tag: String,
}

impl Connection {
    /// Greets the client. `None` if it only came to cancel a statement.
    fn start(
        mut input: BufReader<TcpStream>,
        mut output: BufWriter<TcpStream>,
        mut link: Link,
    ) -> io::Result<Option<Connection>> {
        let (version, user) = loop {
            let content = read_content(&mut input, MAX_STARTUP)?;
            let mut content = Reader { rest: &content };
            match content.u32()? {
                // No encryption; the client goes on without it.
                SSL | GSS => {
                    output.write_all(b"N")?;
                    output.flush()?;
                }
                CANCEL => {
                    link.cancel(content.u32()?, content.u32()?);
                    return Ok(None);
                }
                version if version >> 16 == 3 => break (version, startup_user(&mut content)?),
                _ => return Err(bad_message()),
            }
        };

        let mut out = Vec::new();
        if version > PROTOCOL_3 {
            // The client knows a newer 3.x: ask it to use 3.0.
            message(&mut out, b'v', |m| {
                m.extend(PROTOCOL_3.to_be_bytes());
                m.extend(0_u32.to_be_bytes());
            });
        }
        output.write_all(&out)?;
        if let Some(login) = link.begin_login(&user)
            && let Err(e) = log_in(&mut input, &mut output, &mut link, login)?
        {
            let mut out = Vec::new();
            error_message(&mut out, "FATAL", e.code(), &e.message());
            output.write_all(&out)?;
            output.flush()?;
            return Ok(None);
        }
        input.get_ref().set_read_timeout(None)?;

        let mut out = Vec::new();
        message(&mut out, b'R', |m| m.extend(WELCOME.to_be_bytes()));
        for (name, value) in [
            ("server_version", "16.0"), // libraries only look at the number
            ("server_encoding", "UTF8"),
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO, MDY"),
            ("TimeZone", "UTC"),
            ("integer_datetimes", "on"),
            ("standard_conforming_strings", "on"),
        ] {
            message(&mut out, b'S', |m| {
                put_text(m, name);
                put_text(m, value);
            });
        }
        message(&mut out, b'K', |m| {
            m.extend(link.id.to_be_bytes());
            m.extend(link.secret.to_be_bytes());
        });
        output.write_all(&out)?;

        let mut connection = Connection {
            link,
            input,
            output,
            in_transaction: false,
            statements: HashMap::new(),
            portals: HashMap::new(),
        };
        connection.ready()?;
        Ok(Some(connection))
    }

    fn serve(&mut self) -> io::Result<()> {
        // After an error in a series of messages, the rest is skipped.
        let mut skip_to_sync = false;
        loop {
            let mut kind = [0];
            if self.input.read(&mut kind)? == 0 {
                return Ok(());
            }
            let content = read_content(&mut self.input, MAX_MESSAGE)?;
            let mut content = Reader { rest: &content };
            let result = match kind[0] {
                b'X' => return Ok(()),
                b'S' => {
                    skip_to_sync = false;
                    self.ready()?;
                    continue;
                }
                b'H' => {
                    self.output.flush()?;
                    continue;
                }
                _ if skip_to_sync => continue,
                b'Q' => {
                    let result = self.simple_query(&mut content);
                    if let Err(Failure::Statement(e)) = &result {
                        self.error(e)?;
                    }
                    if let Err(Failure::Connection(e)) = result {
                        return Err(e);
                    }
                    self.ready()?;
                    continue;
                }
                b'P' => self.parse(&mut content),
                b'B' => self.bind(&mut content),
                b'D' => self.describe(&mut content),
                b'E' => self.execute(&mut content),
                b'C' => self.close(&mut content),
                _ => Err(Error::Query("this kind of message is not supported".into()).into()),
            };
            match result {
                Ok(()) => {}
                Err(Failure::Statement(e)) => {
                    self.error(&e)?;
                    skip_to_sync = true;
                }
                Err(Failure::Connection(e)) => return Err(e),
            }
        }
    }

    // ---- simple query ----

    /// Runs one or more statements. Several in one message are one
    /// transaction, unless they manage transactions themselves.
    fn simple_query(&mut self, content: &mut Reader) -> Done {
        let sql = content.text()?;
        let (parts, rest) = split_statements(sql);
        let mut statements = Vec::new();
        for part in parts.into_iter().chain([rest]) {
            statements.extend(parse(part)?);
        }
        if statements.is_empty() {
            return self.send(b'I', |_| {});
        }

        let manages_itself = statements.iter().any(|s| {
            matches!(
                s,
                Statement::Begin | Statement::Commit | Statement::Rollback
            )
        });
        let together = statements.len() > 1 && !self.in_transaction && !manages_itself;
        if together {
            self.run(Statement::Begin)?;
        }
        for statement in statements {
            if let Err(e) = self.run_and_send(statement) {
                if together {
                    self.run(Statement::Rollback)?;
                }
                return Err(e);
            }
        }
        if together {
            self.run(Statement::Commit)?;
        }
        Ok(())
    }

    fn run_and_send(&mut self, statement: Statement) -> Done {
        let rows_tag = rows_tag(&statement);
        if statement.is_query() && !self.in_transaction {
            let snapshot = self.link.snapshot();
            let mut sender = Sender::new(&mut self.output, None);
            let result = self.link.query(&snapshot, &statement, &mut sender);
            let count = sender.finish(result)?;
            let tag = query_tag(rows_tag, count);
            return self.send(b'C', |m| put_text(m, &tag));
        }
        let (output, columns) = self.run(statement)?;
        let tag = tag(&output, rows_tag);
        if let (Output::Rows { rows, .. }, Some(columns)) = (output, columns) {
            let binary = vec![false; columns.len()];
            send_columns(&mut self.output, &columns, &binary)?;
            for row in rows {
                send_row(&mut self.output, &row, &binary)?;
            }
        }
        self.send(b'C', |m| put_text(m, &tag))
    }

    fn run(&mut self, statement: Statement) -> Result<(Output, Columns)> {
        if let Statement::Deallocate(name) = &statement {
            match name {
                None => self.statements.clear(),
                Some(name) if self.statements.remove(name).is_some() => {}
                Some(name) => return Err(not_found("prepared statement", name)),
            }
            return Ok((Output::Deallocated, None));
        }
        let Finished {
            result,
            columns,
            in_transaction,
        } = self.link.execute(self.in_transaction, statement)?;
        self.in_transaction = in_transaction;
        Ok((result?, columns))
    }

    // ---- query with parameters ----

    fn parse(&mut self, content: &mut Reader) -> Done {
        let name = content.text()?.to_string();
        let sql = content.text()?.to_string();
        let count = content.u16()?;
        let declared = (0..count)
            .map(|_| content.u32())
            .collect::<io::Result<Vec<_>>>()?;

        let description = match parse_with(&sql, None)? {
            Some(statement) => {
                let types = declared.iter().map(|id| type_of_id(*id)).collect();
                self.link.describe(self.in_transaction, statement, types)?
            }
            None => Description {
                parameters: Vec::new(),
                columns: None,
            },
        };
        let prepared = Prepared {
            sql,
            declared,
            description,
        };
        self.statements.insert(name, prepared);
        self.send(b'1', |_| {})
    }

    fn bind(&mut self, content: &mut Reader) -> Done {
        let portal_name = content.text()?.to_string();
        let prepared = find(&self.statements, content.text()?, "prepared statement")?;
        let formats = content.formats()?;
        let count = usize::from(content.u16()?);
        let wanted = &prepared.description.parameters;
        if count != wanted.len() {
            return Err(Error::Query(format!(
                "the statement has {} parameters, got {count}",
                wanted.len()
            ))
            .into());
        }
        let mut values = Vec::new();
        for (i, data_type) in wanted.iter().enumerate() {
            let length = content.u32()?;
            if length == u32::MAX {
                values.push(Value::Null); // written as -1
                continue;
            }
            let bytes = content.take(length as usize)?;
            let declared = prepared.declared.get(i).copied().unwrap_or(0);
            let value = if format_of(&formats, i)? {
                from_binary(bytes, declared, *data_type)
            } else {
                from_text(bytes, *data_type)
            };
            let value = value.ok_or_else(|| {
                Error::Query(format!("the value of parameter ${} is not valid", i + 1))
            })?;
            values.push(value);
        }

        let formats = content.formats()?;
        let columns = prepared.description.columns.clone();
        let binary = (0..columns.as_ref().map_or(0, Vec::len))
            .map(|i| format_of(&formats, i))
            .collect::<io::Result<_>>()?;
        let statement = parse_with(&prepared.sql, Some(&values))?;
        let portal = Portal {
            is_empty: statement.is_none(),
            statement,
            columns,
            binary,
            rows: VecDeque::new(),
            tag: String::new(),
        };
        self.portals.insert(portal_name, portal);
        self.send(b'2', |_| {})
    }

    fn describe(&mut self, content: &mut Reader) -> Done {
        let kind = content.byte()?;
        let name = content.text()?;
        let (columns, binary) = if kind == b'S' {
            let prepared = find(&self.statements, name, "prepared statement")?;
            let declared = prepared.declared.iter().copied();
            let types = prepared.description.parameters.iter();
            let ids: Vec<u32> = types
                .zip(declared.chain(std::iter::repeat(0)))
                .map(|(data_type, declared)| match declared {
                    0 | UNKNOWN_ID => type_id(data_type.unwrap_or(DataType::Text)),
                    declared => declared,
                })
                .collect();
            let columns = prepared.description.columns.clone();
            self.send(b't', |m| {
                m.extend((ids.len() as u16).to_be_bytes()); // counted in 16 bits on arrival
                ids.iter().for_each(|id| m.extend(id.to_be_bytes()));
            })?;
            // The client has not chosen the formats yet.
            let binary = vec![false; columns.as_ref().map_or(0, Vec::len)];
            (columns, binary)
        } else {
            let portal = find(&self.portals, name, "portal")?;
            (portal.columns.clone(), portal.binary.clone())
        };
        match columns {
            Some(columns) => send_columns(&mut self.output, &columns, &binary),
            None => self.send(b'n', |_| {}),
        }
    }

    fn execute(&mut self, content: &mut Reader) -> Done {
        let name = content.text()?;
        let max_rows = content.u32()? as usize;
        let Some(mut portal) = self.portals.remove(name) else {
            return Err(not_found("portal", name).into());
        };
        if portal.is_empty {
            self.portals.insert(name.to_string(), portal);
            return self.send(b'I', |_| {});
        }
        if let Some(statement) = portal.statement.take() {
            let rows_tag = rows_tag(&statement);
            let output = if statement.is_query() && !self.in_transaction {
                let snapshot = self.link.snapshot();
                if max_rows == 0 {
                    let expected = (portal.columns.as_deref(), &portal.binary[..]);
                    let mut sender = Sender::new(&mut self.output, Some(expected));
                    let result = self.link.query(&snapshot, &statement, &mut sender);
                    let count = sender.finish(result)?;
                    portal.tag = query_tag(rows_tag, count);
                    self.send(b'C', |m| put_text(m, &portal.tag))?;
                    self.portals.insert(name.to_string(), portal);
                    return Ok(());
                }
                let mut found = Collected::default();
                self.link.query(&snapshot, &statement, &mut found)?;
                let columns = found.columns.into_iter();
                Output::Rows {
                    columns: columns.map(|(name, _)| name).collect(),
                    rows: found.rows,
                }
            } else {
                self.run(statement)?.0
            };
            if !fits(&output, portal.columns.as_deref()) {
                return Err(table_changed().into());
            }
            portal.tag = tag(&output, rows_tag);
            if let Output::Rows { rows, .. } = output {
                portal.rows = rows.into();
            }
        }
        // 0 means all.
        let count = if max_rows == 0 { usize::MAX } else { max_rows };
        for _ in 0..count {
            let Some(row) = portal.rows.pop_front() else {
                break;
            };
            send_row(&mut self.output, &row, &portal.binary)?;
        }
        if portal.rows.is_empty() {
            self.send(b'C', |m| put_text(m, &portal.tag))?;
        } else {
            self.send(b's', |_| {})?; // there is more
        }
        self.portals.insert(name.to_string(), portal);
        Ok(())
    }

    fn close(&mut self, content: &mut Reader) -> Done {
        let kind = content.byte()?;
        let name = content.text()?;
        if kind == b'S' {
            self.statements.remove(name);
        } else {
            self.portals.remove(name);
        }
        self.send(b'3', |_| {})
    }

    // ---- sending ----

    fn send(&mut self, kind: u8, content: impl FnOnce(&mut Vec<u8>)) -> Done {
        Ok(send(&mut self.output, kind, content)?)
    }

    /// Tells the client that it may go on.
    fn ready(&mut self) -> io::Result<()> {
        let status = if self.in_transaction { b'T' } else { b'I' };
        let mut out = Vec::new();
        message(&mut out, b'Z', |m| m.push(status));
        self.output.write_all(&out)?;
        self.output.flush()
    }

    fn error(&mut self, error: &Error) -> io::Result<()> {
        let text = match error {
            Error::Syntax(_) | Error::Corrupt(_) | Error::Io(_) => error.to_string(),
            // Clients add "ERROR:" themselves.
            _ => error.message(),
        };
        let mut out = Vec::new();
        error_message(&mut out, "ERROR", error.code(), &text);
        self.output.write_all(&out)
    }
}

// ---- login ----

/// What the number in an 'R' message means.
const WELCOME: u32 = 0;
const SASL: u32 = 10;
const SASL_CONTINUE: u32 = 11;
const SASL_FINAL: u32 = 12;
/// The only way to log in. Libraries know it since PostgreSQL 10.
const SCRAM: &str = "SCRAM-SHA-256";

/// The first message has names with values, up to an empty name. There is only
/// one database, so only the user matters.
fn startup_user(content: &mut Reader) -> io::Result<String> {
    let mut user = String::new();
    loop {
        match content.text()? {
            "" => return Ok(user),
            "user" => user = content.text()?.to_string(),
            _ => drop(content.text()?),
        }
    }
}

/// Checks the password as in RFC 7677. The messages are texts such as
/// `r=nonce,s=salt,i=50000`.
fn log_in(
    input: &mut BufReader<TcpStream>,
    output: &mut BufWriter<TcpStream>,
    link: &mut Link,
    login: Login,
) -> io::Result<Result<()>> {
    let mut ask = |number: u32, text: &[u8]| {
        wire::send(output, b'R', |m| {
            m.extend(number.to_be_bytes());
            m.extend(text);
        })?;
        output.flush()
    };
    ask(SASL, format!("{SCRAM}\0\0").as_bytes())?;
    let content = sasl_answer(input)?;
    let mut content = Reader { rest: &content };
    if content.text()? != SCRAM {
        return Err(bad_message());
    }
    let length = content.u32()? as usize;
    let first = as_text(content.take(length)?)?;
    // It begins with `n,,`: no channel binding, which needs encryption. Or with
    // `y,,`: the client could do it but thinks that the server cannot.
    let (header, first) = first.split_at_checked(3).ok_or_else(bad_message)?;
    if !matches!(header, "n,," | "y,,") {
        return Err(bad_message());
    }
    let nonce = first.split(',').find_map(|part| part.strip_prefix("r="));
    let nonce = nonce.ok_or_else(bad_message)?;
    let nonce = format!("{nonce}{}", to_base64(&login::random::<18>()?));
    let Verifier {
        salt, iterations, ..
    } = &login.verifier;
    let challenge = format!("r={nonce},s={},i={iterations}", to_base64(salt));
    ask(SASL_CONTINUE, challenge.as_bytes())?;

    let content = sasl_answer(input)?;
    let (last, proof) = as_text(&content)?
        .rsplit_once(",p=")
        .ok_or_else(bad_message)?;
    if last != format!("c={},r={nonce}", to_base64(header.as_bytes())) {
        return Err(bad_message());
    }
    let proof = from_base64(proof).ok_or_else(bad_message)?;
    let conversation = format!("{first},{challenge},{last}");
    match link.finish_login(login, conversation.as_bytes(), &proof) {
        Ok(answer) => {
            ask(SASL_FINAL, format!("v={}", to_base64(&answer)).as_bytes())?;
            Ok(Ok(()))
        }
        Err(e) => Ok(Err(e)),
    }
}

fn sasl_answer(input: &mut BufReader<TcpStream>) -> io::Result<Vec<u8>> {
    match wire::receive(input, MAX_STARTUP)? {
        Some((b'p', content)) => Ok(content),
        _ => Err(bad_message()),
    }
}

fn as_text(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| bad_message())
}

/// The columns that a client was told about, and which of them it wants in
/// binary.
type Expected<'a> = (Option<&'a [(String, DataType)]>, &'a [bool]);

/// Sends the rows of a query to the client while they are found.
struct Sender<'a, W: Write> {
    output: &'a mut W,
    /// Without this the columns are sent too.
    expected: Option<Expected<'a>>,
    /// Columns that are still to be sent. They wait until the first row is
    /// there, because the query may fail before.
    columns: Option<Vec<(String, DataType)>>,
    binary: Vec<bool>,
    count: usize,
    failure: Option<Failure>,
}

impl<'a, W: Write> Sender<'a, W> {
    fn new(output: &'a mut W, expected: Option<Expected<'a>>) -> Sender<'a, W> {
        Sender {
            output,
            expected,
            columns: None,
            binary: Vec::new(),
            count: 0,
            failure: None,
        }
    }

    fn send_columns(&mut self) -> Done {
        match self.columns.take() {
            Some(columns) => send_columns(self.output, &columns, &self.binary),
            None => Ok(()),
        }
    }

    /// Gives the number of rows, once the query has ended with `result`.
    fn finish(mut self, result: Result<()>) -> std::result::Result<usize, Failure> {
        if let Some(failure) = self.failure {
            return Err(failure);
        }
        result?;
        self.send_columns()?;
        Ok(self.count)
    }

    fn note(&mut self, result: Done) -> ControlFlow<()> {
        match result {
            Ok(()) => ControlFlow::Continue(()),
            Err(failure) => {
                self.failure = Some(failure);
                ControlFlow::Break(())
            }
        }
    }
}

impl<W: Write> Receiver for Sender<'_, W> {
    fn columns(&mut self, columns: Vec<(String, DataType)>) -> ControlFlow<()> {
        match self.expected {
            None => {
                self.binary = vec![false; columns.len()];
                self.columns = Some(columns);
            }
            Some((expected, binary)) => {
                let names = |columns: &[(String, DataType)]| {
                    let names = columns.iter().map(|(name, _)| name.clone());
                    names.collect::<Vec<_>>()
                };
                if expected.map(names) != Some(names(&columns)) {
                    return self.note(Err(table_changed().into()));
                }
                self.binary = binary.to_vec();
            }
        }
        ControlFlow::Continue(())
    }

    fn row(&mut self, row: Vec<Value>) -> ControlFlow<()> {
        self.count += 1;
        if let Some((Some(expected), _)) = self.expected
            && !row_fits(&row, expected)
        {
            return self.note(Err(table_changed().into()));
        }
        let sent = self.send_columns();
        let sent = sent.and_then(|()| Ok(send_row(self.output, &row, &self.binary)?));
        self.note(sent)
    }
}

fn table_changed() -> Error {
    Error::Query("the table changed since the statement was prepared; prepare it again".into())
}

type Columns = Option<Vec<(String, DataType)>>;
type Done = std::result::Result<(), Failure>;

enum Failure {
    /// The client gets to know it, and the connection goes on.
    Statement(Error),
    /// The connection cannot be used any more.
    Connection(io::Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Failure {
        Failure::Statement(e)
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Failure {
        Failure::Connection(e)
    }
}

fn find<'m, T>(map: &'m HashMap<String, T>, name: &str, kind: &str) -> Result<&'m T> {
    map.get(name).ok_or_else(|| not_found(kind, name))
}

fn not_found(kind: &str, name: &str) -> Error {
    Error::Query(format!("no {kind} \"{name}\""))
}

/// Whether a result is what the client was told to expect.
fn fits(output: &Output, expected: Option<&[(String, DataType)]>) -> bool {
    let (Output::Rows { columns, rows }, Some(expected)) = (output, expected) else {
        return !matches!(output, Output::Rows { .. }) && expected.is_none();
    };
    columns.iter().eq(expected.iter().map(|(name, _)| name))
        && rows.iter().all(|row| row_fits(row, expected))
}

fn row_fits(row: &[Value], expected: &[(String, DataType)]) -> bool {
    let mut cells = row.iter().zip(expected);
    cells.all(|(value, (_, t))| value.data_type().is_none_or(|actual| actual == *t))
}

/// What the tag of a statement that returns rows begins with.
fn rows_tag(statement: &Statement) -> &'static str {
    match statement {
        Statement::Insert { .. } => "INSERT 0", // the 0 is historical
        Statement::Explain(_) => "EXPLAIN",
        Statement::Show(_) => "SHOW",
        _ => "SELECT",
    }
}

/// What the client shows after a statement, such as "INSERT 0 5".
fn tag(output: &Output, rows_tag: &str) -> String {
    match output.summary() {
        _ if let Output::Skipped(what) = output => (*what).into(),
        _ if let Output::Rows { rows, .. } = output => query_tag(rows_tag, rows.len()),
        ("INSERT", Some(n)) => format!("INSERT 0 {n}"),
        (what, Some(n)) => format!("{what} {n}"),
        (what, None) => what.into(),
    }
}

fn query_tag(rows_tag: &str, count: usize) -> String {
    if matches!(rows_tag, "EXPLAIN" | "SHOW") {
        rows_tag.into()
    } else {
        format!("{rows_tag} {count}")
    }
}

// ---- types ----

/// "unknown": the client leaves the type to us, as with 0.
const UNKNOWN_ID: u32 = 705;

/// The numbers that PostgreSQL gave to its types.
fn type_id(data_type: DataType) -> u32 {
    match data_type {
        DataType::Bool => 16,
        DataType::Int => 20,
        DataType::Text => 25,
        DataType::Float => 701,
        DataType::Decimal => 1700,
        DataType::Date => 1082,
        DataType::Timestamp => 1114,
        DataType::Blob => 17,
        DataType::Json => 114,
    }
}

/// Our type for a parameter that the client declared. Types that we do not
/// have, such as a time without a date, are kept as text.
fn type_of_id(id: u32) -> Option<DataType> {
    match id {
        0 | UNKNOWN_ID => None,
        16 => Some(DataType::Bool),
        20 | 21 | 23 => Some(DataType::Int),
        700 | 701 => Some(DataType::Float),
        1700 => Some(DataType::Decimal),
        1082 => Some(DataType::Date),
        // The second one has a time zone.
        1114 | 1184 => Some(DataType::Timestamp),
        17 => Some(DataType::Blob),
        114 | 3802 => Some(DataType::Json),
        _ => Some(DataType::Text),
    }
}

fn from_text(bytes: &[u8], data_type: Option<DataType>) -> Option<Value> {
    let text = std::str::from_utf8(bytes).ok()?;
    Value::parse(text, data_type.unwrap_or(DataType::Text))
}

fn from_binary(bytes: &[u8], declared: u32, data_type: Option<DataType>) -> Option<Value> {
    let data_type = data_type.unwrap_or(DataType::Text);
    let id = match declared {
        0 | UNKNOWN_ID => type_id(data_type),
        id => id,
    };
    match id {
        16 => Some(Value::Bool(bytes.first().is_some_and(|b| *b != 0))),
        20 => Some(Value::Int(i64::from_be_bytes(bytes.try_into().ok()?))),
        21 => Some(Value::Int(
            i16::from_be_bytes(bytes.try_into().ok()?).into(),
        )),
        23 => Some(Value::Int(
            i32::from_be_bytes(bytes.try_into().ok()?).into(),
        )),
        700 => finite(f32::from_be_bytes(bytes.try_into().ok()?).into()),
        701 => finite(f64::from_be_bytes(bytes.try_into().ok()?)),
        1082 => {
            let days = i32::from_be_bytes(bytes.try_into().ok()?);
            datetime::valid_date(i64::from(days) + DAYS_TO_2000).map(Value::Date)
        }
        1114 | 1184 => {
            let micros = i64::from_be_bytes(bytes.try_into().ok()?);
            let micros = micros.checked_add(DAYS_TO_2000 * MICROS_PER_DAY)?;
            datetime::valid_timestamp(micros).map(Value::Timestamp)
        }
        1700 => read_numeric(bytes).map(Value::Decimal),
        17 => Some(Value::Blob(bytes.into())),
        114 => from_text(bytes, Some(DataType::Json)),
        // This kind of JSON begins with the number of its version.
        3802 if bytes.first() == Some(&1) => from_text(&bytes[1..], Some(DataType::Json)),
        // text, varchar, char, name
        25 | 1043 | 1042 | 19 => from_text(bytes, Some(DataType::Text)),
        _ => None, // we do not know this encoding
    }
}

/// PostgreSQL counts days and microseconds from 2000-01-01.
const DAYS_TO_2000: i64 = 10_957;

// The binary form of a DECIMAL has groups of four digits:
// number of groups | power of 10000 of the first one | sign | digits after the
// point | the groups, all of 16 bits

const NEGATIVE: u16 = 0x4000;

fn put_numeric(out: &mut Vec<u8>, n: Decimal) {
    let text = n.abs().to_string();
    let (whole, fraction) = text.split_once('.').unwrap_or((&text, ""));
    let whole = format!("{}{whole}", "0".repeat(whole.len().wrapping_neg() % 4));
    let fraction = format!(
        "{fraction}{}",
        "0".repeat(fraction.len().wrapping_neg() % 4)
    );
    let digits = format!("{whole}{fraction}");
    let groups: Vec<u16> = digits
        .as_bytes()
        .chunks(4)
        .map(|group| {
            group
                .iter()
                .fold(0, |sum, b| sum * 10 + u16::from(b - b'0'))
        })
        .collect();
    out.extend((groups.len() as u16).to_be_bytes()); // at most 20
    out.extend((whole.len() as u16 / 4 - 1).to_be_bytes());
    let sign = if n.units() < 0 { NEGATIVE } else { 0 };
    out.extend(sign.to_be_bytes());
    out.extend(u16::from(n.scale()).to_be_bytes());
    for group in groups {
        out.extend(group.to_be_bytes());
    }
}

fn read_numeric(bytes: &[u8]) -> Option<Decimal> {
    let mut reader = Reader { rest: bytes };
    let mut next = || reader.u16().ok();
    let (count, weight, sign, scale) = (next()?, next()? as i16, next()?, next()?);
    let sign = match sign {
        0 => "",
        NEGATIVE => "-",
        _ => return None, // NaN or infinity
    };
    let mut digits = String::new();
    for _ in 0..count {
        digits.push_str(&format!("{:04}", next().filter(|group| *group < 10_000)?));
    }
    // The point comes after the group with power 0.
    let exponent = (i32::from(weight) + 1 - i32::from(count)) * 4;
    let digits = digits.trim_start_matches('0');
    // Zeros at the end only fill the last group.
    let kept = digits.trim_end_matches('0');
    let exponent = exponent + (digits.len() - kept.len()) as i32;
    if kept.is_empty() {
        return Decimal::new(0, u8::try_from(scale).ok()?);
    }
    let n = Decimal::parse(&format!("{sign}{kept}e{exponent}"))?;
    n.rescale(u8::try_from(scale).ok()?.max(n.scale()))
        .or(Some(n))
}

/// The database has no infinity and no NaN.
fn finite(n: f64) -> Option<Value> {
    n.is_finite().then_some(Value::Float(n))
}

// ---- messages ----

fn send_columns(out: &mut impl Write, columns: &[(String, DataType)], binary: &[bool]) -> Done {
    let Ok(count) = i16::try_from(columns.len()) else {
        return Err(Error::Query("too many columns".into()).into());
    };
    let sent = send(out, b'T', |m| {
        m.extend(count.to_be_bytes());
        for ((name, data_type), binary) in columns.iter().zip(binary) {
            put_text(m, name);
            m.extend([0; 6]); // which table and column it is: not told
            m.extend(type_id(*data_type).to_be_bytes());
            let size: i16 = match data_type {
                DataType::Int | DataType::Float | DataType::Timestamp => 8,
                DataType::Date => 4,
                DataType::Bool => 1,
                DataType::Text | DataType::Decimal | DataType::Blob | DataType::Json => -1,
            };
            m.extend(size.to_be_bytes());
            m.extend((-1_i32).to_be_bytes());
            m.extend(u16::from(*binary).to_be_bytes());
        }
    });
    Ok(sent?)
}

fn send_row(out: &mut impl Write, row: &[Value], binary: &[bool]) -> io::Result<()> {
    send(out, b'D', |m| {
        m.extend((row.len() as u16).to_be_bytes()); // checked in `send_columns`
        for (value, binary) in row.iter().zip(binary) {
            if *value == Value::Null {
                m.extend((-1_i32).to_be_bytes());
                continue;
            }
            let start = m.len();
            m.extend([0; 4]);
            match value {
                Value::Int(n) if *binary => m.extend(n.to_be_bytes()),
                Value::Float(n) if *binary => m.extend(n.to_be_bytes()),
                Value::Bool(b) if *binary => m.push(u8::from(*b)),
                Value::Decimal(n) if *binary => put_numeric(m, *n),
                Value::Date(days) if *binary => {
                    let days = i64::from(*days) - DAYS_TO_2000;
                    m.extend((days as i32).to_be_bytes()); // dates are far from the limit
                }
                Value::Timestamp(micros) if *binary => {
                    let micros = micros - DAYS_TO_2000 * MICROS_PER_DAY;
                    m.extend(micros.to_be_bytes());
                }
                Value::Blob(bytes) if *binary => m.extend(bytes),
                Value::Bool(b) => m.push(if *b { b't' } else { b'f' }),
                Value::Text(s) => m.extend(s.as_bytes()),
                other => m.extend(other.to_string().as_bytes()),
            }
            let length = (m.len() - start - 4) as u32;
            m[start..start + 4].copy_from_slice(&length.to_be_bytes());
        }
    })
}

fn error_message(out: &mut Vec<u8>, severity: &str, code: &str, text: &str) {
    message(out, b'E', |m| {
        for (field, value) in [
            (b'S', severity),
            (b'V', severity),
            (b'C', code),
            (b'M', text),
        ] {
            m.push(field);
            put_text(m, value);
        }
        m.push(0);
    });
}

/// Text in messages ends with a zero byte, so it cannot contain one.
fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend(text.bytes().filter(|b| *b != 0));
    out.push(0);
}

/// Whether value `i` is binary. One format may stand for all values, and none
/// means text.
fn format_of(formats: &[u16], i: usize) -> io::Result<bool> {
    let format = match formats {
        [] => 0,
        [all] => *all,
        list => *list.get(i).ok_or_else(bad_message)?,
    };
    match format {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(bad_message()),
    }
}

struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(n).ok_or_else(bad_message)?;
        self.rest = tail;
        Ok(head)
    }

    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> io::Result<u16> {
        let bytes = self.take(2)?;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> io::Result<u32> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn text(&mut self) -> io::Result<&'a str> {
        let end = self.rest.iter().position(|b| *b == 0);
        let bytes = self.take(end.ok_or_else(bad_message)?)?;
        self.take(1)?;
        std::str::from_utf8(bytes).map_err(|_| bad_message())
    }

    fn formats(&mut self) -> io::Result<Vec<u16>> {
        let count = self.u16()?;
        (0..count).map(|_| self.u16()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals_survive_the_binary_form() {
        for text in [
            "0",
            "0.00",
            "1",
            "-1.5",
            "10000",
            "9999.9999",
            "0.0001",
            "0.00001",
            "-120000000",
            "12345678.90120",
            "99999999999999999999999999999999999999",
            "0.00000000000000000000000000000000000001",
        ] {
            let mut bytes = Vec::new();
            put_numeric(&mut bytes, Decimal::parse(text).unwrap());
            assert_eq!(read_numeric(&bytes).unwrap().to_string(), text);
        }
        // PostgreSQL leaves out groups of zeros at the end: 20000 and 0.
        assert_eq!(
            read_numeric(&[0, 1, 0, 1, 0, 0, 0, 0, 0, 2])
                .unwrap()
                .to_string(),
            "20000"
        );
        assert_eq!(read_numeric(&[0; 8]).unwrap().to_string(), "0");
        let nan = [0, 0, 0, 0, 0xC0, 0, 0, 0];
        for bad in [&nan[..], &[0, 1], &[0, 1, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF]] {
            assert!(read_numeric(bad).is_none());
        }
    }
}
