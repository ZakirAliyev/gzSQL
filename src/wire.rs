//! gzSQL's own protocol, as both sides see it. `docs/PROTOCOL.md` describes it
//! for those who want to write a client. The server's side is in `native`, the
//! client's in `client`.
//!
//! A message is a letter, a length (u32, counting itself, big-endian), and the
//! content, as in the PostgreSQL protocol. In the content, numbers are
//! little-endian and values have the same form as in the database file.

use std::io::{self, Read, Write};

use crate::codec::{Reader, put_text, type_number, type_of_number};
use crate::error::{Error, Result};
use crate::value::DataType;

/// What a client sends first, with the version of the protocol. A PostgreSQL
/// client begins with a zero byte, so one port can serve both.
pub const HELLO: &[u8; 6] = b"gzSQL\x01";

/// Limits on what the other side can make us keep in memory.
pub const MAX_STARTUP: usize = 10_000;
pub const MAX_MESSAGE: usize = 256 << 20;

pub const NONCE_LEN: usize = 32;

/// Messages of the client.
pub const LOGIN: u8 = b'L';
pub const PROOF: u8 = b'P';
pub const QUERY: u8 = b'Q';
pub const CANCEL: u8 = b'X';

/// Messages of the server.
pub const CHALLENGE: u8 = b'A';
pub const WELCOME: u8 = b'W';
pub const COLUMNS: u8 = b'C';
pub const ROWS: u8 = b'R';
pub const DONE: u8 = b'D';
pub const ERROR: u8 = b'E';

pub fn message(out: &mut Vec<u8>, kind: u8, content: impl FnOnce(&mut Vec<u8>)) {
    out.push(kind);
    let start = out.len();
    out.extend([0; 4]);
    content(out);
    let length = (out.len() - start) as u32;
    out[start..start + 4].copy_from_slice(&length.to_be_bytes());
}

pub fn send(out: &mut impl Write, kind: u8, content: impl FnOnce(&mut Vec<u8>)) -> io::Result<()> {
    let mut bytes = Vec::new();
    message(&mut bytes, kind, content);
    out.write_all(&bytes)
}

/// Reads a whole message. `None` if the other side has closed the connection.
pub fn receive(input: &mut impl Read, max: usize) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut kind = [0];
    if input.read(&mut kind)? == 0 {
        return Ok(None);
    }
    Ok(Some((kind[0], read_content(input, max)?)))
}

pub fn read_content(input: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = (u32::from_be_bytes(length) as usize)
        .checked_sub(4)
        .filter(|n| *n <= max)
        .ok_or_else(bad_message)?;
    // Memory grows with what really arrives, not with what was announced.
    let mut content = Vec::new();
    input.take(length as u64).read_to_end(&mut content)?;
    if content.len() == length {
        Ok(content)
    } else {
        Err(io::ErrorKind::UnexpectedEof.into())
    }
}

pub fn bad_message() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "bad message")
}

/// Takes a message apart. All of it must be used.
pub fn read<'a, T>(
    content: &'a [u8],
    read: impl FnOnce(&mut Reader<'a>) -> Result<T>,
) -> io::Result<T> {
    let mut reader = Reader { rest: content };
    let read = read(&mut reader).and_then(|value| reader.finish().map(|()| value));
    read.map_err(|_| bad_message())
}

pub fn put_columns(out: &mut Vec<u8>, columns: &[(String, DataType)]) {
    out.extend((columns.len() as u32).to_le_bytes());
    for (name, data_type) in columns {
        put_text(out, name);
        out.push(type_number(*data_type));
    }
}

pub fn read_columns(reader: &mut Reader) -> Result<Vec<(String, DataType)>> {
    reader.list(|r| Ok((r.text()?, type_of_number(r.byte()?)?)))
}

pub fn put_error(out: &mut Vec<u8>, error: &Error, in_transaction: bool) {
    put_text(out, error.code());
    put_text(out, &error.message());
    out.push(u8::from(in_transaction));
}

pub fn read_error(reader: &mut Reader) -> Result<(Error, bool)> {
    let code = reader.text()?;
    let message = reader.text()?;
    Ok((Error::from_code(&code, message), reader.byte()? != 0))
}
