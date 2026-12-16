//! Talks to one client in gzSQL's own protocol (see `wire`).

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::TcpStream;
use std::ops::ControlFlow;
use std::time::Duration;

use crate::codec::{put_text, put_value};
use crate::engine::{Output, Receiver};
use crate::error::{Error, Result};
use crate::login;
use crate::parser::parse_with;
use crate::server::{Finished, Link};
use crate::value::{DataType, Value};
use crate::wire::{self, MAX_MESSAGE, MAX_STARTUP, NONCE_LEN};

/// Rows are sent when there are about this many bytes of them.
const BATCH: usize = 32 << 10;

/// Somebody may have to type the password.
const PASSWORD_TIMEOUT: Duration = Duration::from_secs(60);

type Input = BufReader<TcpStream>;

/// `input` is at the first byte, and may not take forever until the login.
pub fn run(mut input: Input, mut output: BufWriter<TcpStream>, mut link: Link) -> io::Result<()> {
    let mut hello = [0; wire::HELLO.len()];
    input.read_exact(&mut hello)?;
    if hello != *wire::HELLO {
        let version = wire::HELLO[wire::HELLO.len() - 1];
        let error = Error::Query(format!(
            "this server speaks version {version} of the protocol"
        ));
        return send_error(&mut output, &error, false);
    }
    let (kind, content) = next(&mut input)?;
    match kind {
        wire::CANCEL => {
            let (id, secret) = wire::read(&content, |r| Ok((r.u32()?, r.u32()?)))?;
            link.cancel(id, secret);
            return Ok(());
        }
        wire::LOGIN => {}
        _ => return Err(wire::bad_message()),
    }
    let proof = match log_in(&mut input, &mut output, &mut link, content)? {
        Ok(proof) => proof,
        Err(error) => return send_error(&mut output, &error, false),
    };
    input.get_ref().set_read_timeout(None)?;
    wire::send(&mut output, wire::WELCOME, |m| {
        m.push(u8::from(proof.is_some()));
        m.extend(proof.unwrap_or_default());
        m.extend(link.id.to_le_bytes());
        m.extend(link.secret.to_le_bytes());
        put_text(m, env!("CARGO_PKG_VERSION"));
    })?;
    output.flush()?;

    let mut in_transaction = false;
    while let Some((kind, content)) = wire::receive(&mut input, MAX_MESSAGE)? {
        if kind != wire::QUERY {
            return Err(wire::bad_message());
        }
        let (sql, values) = wire::read(&content, |r| Ok((r.text()?, r.list(|r| r.value())?)))?;
        match run_statement(&link, &mut output, &sql, values, &mut in_transaction)? {
            Ok((what, count)) => wire::send(&mut output, wire::DONE, |m| {
                put_text(m, what);
                let count = count.map_or(Value::Null, |n| Value::Int(n as i64));
                put_value(m, &count);
                m.push(u8::from(in_transaction));
            })?,
            Err(error) => send_error(&mut output, &error, in_transaction)?,
        }
        output.flush()?;
    }
    Ok(())
}

fn next(input: &mut Input) -> io::Result<(u8, Vec<u8>)> {
    let message = wire::receive(input, MAX_STARTUP)?;
    message.ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
}

fn send_error(output: &mut impl Write, error: &Error, in_transaction: bool) -> io::Result<()> {
    wire::send(output, wire::ERROR, |m| {
        wire::put_error(m, error, in_transaction);
    })?;
    output.flush()
}

/// Gives the proof that the server knows the user, if there was a password.
/// `conversation` is what the client has said so far.
fn log_in(
    input: &mut Input,
    output: &mut impl Write,
    link: &mut Link,
    mut conversation: Vec<u8>,
) -> io::Result<Result<Option<[u8; 32]>>> {
    let user = wire::read(&conversation, |r| {
        let user = r.text()?;
        r.array::<NONCE_LEN>()?;
        Ok(user)
    })?;
    let Some(login) = link.begin_login(&user) else {
        return Ok(Ok(None));
    };
    let mut challenge = login.verifier.salt.to_vec();
    challenge.extend(login.verifier.iterations.to_le_bytes());
    challenge.extend(login::random::<NONCE_LEN>()?);
    wire::send(output, wire::CHALLENGE, |m| m.extend(&challenge))?;
    output.flush()?;
    conversation.extend(challenge);
    input.get_ref().set_read_timeout(Some(PASSWORD_TIMEOUT))?;
    match next(input)? {
        (wire::PROOF, proof) => Ok(link.finish_login(login, &conversation, &proof).map(Some)),
        _ => Err(wire::bad_message()),
    }
}

/// The outer error means that the connection is lost.
type Done = io::Result<Result<(&'static str, Option<usize>)>>;

/// Sends what the statement returns, and gives what was done.
fn run_statement(
    link: &Link,
    output: &mut impl Write,
    sql: &str,
    values: Vec<Value>,
    in_transaction: &mut bool,
) -> Done {
    let checked = values.into_iter().zip(1..).map(|(value, n)| {
        let wrong = || Error::Query(format!("the value of ${n} is not possible"));
        value.checked().ok_or_else(wrong)
    });
    let values: Vec<Value> = match checked.collect() {
        Ok(values) => values,
        Err(error) => return Ok(Err(error)),
    };
    let statement = match parse_with(sql, Some(&values)) {
        Ok(Some(statement)) => statement,
        Ok(None) => return Ok(Ok(("", None))),
        Err(error) => return Ok(Err(error)),
    };
    let mut sender = Sender {
        output,
        rows: Vec::new(),
        count: 0,
        result: Ok(()),
    };
    if statement.is_query() && !*in_transaction {
        let result = link.query(&link.snapshot(), &statement, &mut sender);
        sender.result?;
        sender.result = Ok(());
        if let Err(error) = result {
            return Ok(Err(error));
        }
        sender.flush()?;
        return Ok(Ok(("SELECT", Some(sender.count))));
    }
    let finished = match link.execute(*in_transaction, statement) {
        Ok(finished) => finished,
        Err(error) => return Ok(Err(error)),
    };
    let Finished {
        result, columns, ..
    } = finished;
    *in_transaction = finished.in_transaction;
    let done = match result {
        Ok(done) => done,
        Err(error) => return Ok(Err(error)),
    };
    let summary = done.summary();
    if let (Output::Rows { rows, .. }, Some(columns)) = (done, columns) {
        let _ = sender.columns(columns);
        let _ = rows.into_iter().try_for_each(|row| sender.row(row));
        sender.flush()?;
    }
    Ok(Ok(summary))
}

/// Sends the rows of a query while they are found.
struct Sender<'a, W: Write> {
    output: &'a mut W,
    rows: Vec<u8>,
    count: usize,
    result: io::Result<()>,
}

impl<W: Write> Sender<'_, W> {
    fn flush(&mut self) -> io::Result<()> {
        std::mem::replace(&mut self.result, Ok(()))?;
        let rows = std::mem::take(&mut self.rows);
        if rows.is_empty() {
            return Ok(());
        }
        wire::send(self.output, wire::ROWS, |m| m.extend(rows))
    }

    fn note(&mut self, result: io::Result<()>) -> ControlFlow<()> {
        self.result = result;
        if self.result.is_ok() {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        }
    }
}

impl<W: Write> Receiver for Sender<'_, W> {
    fn columns(&mut self, columns: Vec<(String, DataType)>) -> ControlFlow<()> {
        let sent = wire::send(self.output, wire::COLUMNS, |m| {
            wire::put_columns(m, &columns);
        });
        self.note(sent)
    }

    fn row(&mut self, row: Vec<Value>) -> ControlFlow<()> {
        self.count += 1;
        row.iter()
            .for_each(|value| put_value(&mut self.rows, value));
        if self.rows.len() < BATCH {
            return ControlFlow::Continue(());
        }
        let sent = self.flush();
        self.note(sent)
    }
}
