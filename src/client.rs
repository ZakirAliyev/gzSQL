//! Connects to a gzSQL server in its own protocol (see `wire`).
//!
//! ```no_run
//! use gzsql::client::Client;
//! use gzsql::engine::Collected;
//! use gzsql::value::Value;
//!
//! # fn main() -> gzsql::error::Result<()> {
//! let mut client = Client::connect("127.0.0.1:5433", "aysel", || Ok("secret".into()))?;
//! let mut found = Collected::default();
//! client.query("SELECT * FROM users WHERE id = $1", &[Value::Int(7)], &mut found)?;
//! println!("{:?}", found.rows);
//! # Ok(())
//! # }
//! ```

use std::io::{self, BufReader, BufWriter, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};

use crate::codec::{put_text, put_value};
use crate::engine::Receiver;
use crate::error::{Error, Result};
use crate::login::{self, SALT_LEN};
use crate::value::Value;
use crate::wire::{self, MAX_MESSAGE, NONCE_LEN};

/// Fewer would make it easy for a false server to find out the password, and
/// more would keep the client busy for ever.
const ITERATIONS: std::ops::RangeInclusive<u32> = 4096..=10_000_000;

pub struct Client {
    input: BufReader<TcpStream>,
    output: BufWriter<TcpStream>,
    canceller: Canceller,
    version: String,
    in_transaction: bool,
    is_lost: bool,
}

/// Stops the running statement of a client, from any thread.
#[derive(Clone)]
pub struct Canceller {
    address: SocketAddr,
    id: u32,
    secret: u32,
}

/// What a statement did, such as "INSERT", and to how many rows.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub what: String,
    pub rows: Option<usize>,
}

impl Client {
    /// `password` is only asked for if the server wants one. It is not sent.
    pub fn connect(
        address: impl ToSocketAddrs,
        user: &str,
        password: impl FnOnce() -> Result<String>,
    ) -> Result<Client> {
        let stream = TcpStream::connect(address)?;
        stream.set_nodelay(true)?;
        let canceller = Canceller {
            address: stream.peer_addr()?,
            id: 0,
            secret: 0,
        };
        let mut client = Client {
            input: BufReader::new(stream.try_clone()?),
            output: BufWriter::new(stream),
            canceller,
            version: String::new(),
            in_transaction: false,
            is_lost: false,
        };
        client.log_in(user, password)?;
        Ok(client)
    }

    fn log_in(&mut self, user: &str, password: impl FnOnce() -> Result<String>) -> Result<()> {
        let mut conversation = Vec::new();
        put_text(&mut conversation, user);
        conversation.extend(login::random::<NONCE_LEN>()?);
        self.output.write_all(wire::HELLO)?;
        self.send(wire::LOGIN, &conversation)?;

        let (mut kind, mut content) = self.receive_first()?;
        let mut expected = None;
        if kind == wire::CHALLENGE {
            let (salt, iterations) = wire::read(&content, |r| {
                let challenge = (r.array::<SALT_LEN>()?, r.u32()?);
                r.array::<NONCE_LEN>()?;
                Ok(challenge)
            })?;
            if !ITERATIONS.contains(&iterations) {
                return Err(Error::Login("the server asks for an unsafe login".into()));
            }
            conversation.extend(&content);
            let (proof, answer) = login::prove(&password()?, &salt, iterations, &conversation);
            expected = Some(answer);
            self.send(wire::PROOF, &proof)?;
            (kind, content) = self.receive_first()?;
        }
        if kind != wire::WELCOME {
            return Err(wire::bad_message().into());
        }
        let (has_proof, proof, id, secret, version) = wire::read(&content, |r| {
            let proof = (r.byte()? != 0, r.array::<32>()?);
            Ok((proof.0, proof.1, r.u32()?, r.u32()?, r.text()?))
        })?;
        if expected != has_proof.then_some(proof) {
            return Err(Error::Login(
                "this is not the right server: it does not know the password".into(),
            ));
        }
        self.canceller.id = id;
        self.canceller.secret = secret;
        self.version = version;
        Ok(())
    }

    /// The version of the server.
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    /// Whether the connection broke, so that nothing more can be done with it.
    pub fn is_lost(&self) -> bool {
        self.is_lost
    }

    pub fn canceller(&self) -> Canceller {
        self.canceller.clone()
    }

    /// Runs one statement. `values` are those of `$1`, `$2` and so on.
    pub fn query(
        &mut self,
        sql: &str,
        values: &[Value],
        receiver: &mut dyn Receiver,
    ) -> Result<Done> {
        // Until it is clear that all went well.
        self.is_lost = true;
        let mut content = Vec::new();
        put_text(&mut content, sql);
        content.extend((values.len() as u32).to_le_bytes());
        values
            .iter()
            .for_each(|value| put_value(&mut content, value));
        self.send(wire::QUERY, &content)?;

        let mut width = 0;
        let mut is_wanted = true;
        loop {
            let (kind, content) = self.receive()?;
            match kind {
                wire::COLUMNS => {
                    let columns = wire::read(&content, wire::read_columns)?;
                    width = columns.len();
                    is_wanted = receiver.columns(columns).is_continue();
                }
                wire::ROWS if width > 0 => {
                    // The rest must be read even if nobody wants it.
                    if is_wanted {
                        wire::read(&content, |r| {
                            while is_wanted && !r.rest.is_empty() {
                                let row = (0..width).map(|_| r.value());
                                let row = row.collect::<Result<_>>()?;
                                is_wanted = receiver.row(row).is_continue();
                            }
                            r.rest = &[];
                            Ok(())
                        })?;
                    }
                }
                wire::DONE => {
                    let (what, rows, in_transaction) =
                        wire::read(&content, |r| Ok((r.text()?, r.value()?, r.byte()? != 0)))?;
                    let rows = match rows {
                        Value::Int(n) => usize::try_from(n).ok(),
                        _ => None,
                    };
                    self.in_transaction = in_transaction;
                    self.is_lost = false;
                    return Ok(Done { what, rows });
                }
                wire::ERROR => {
                    let (error, in_transaction) = wire::read(&content, wire::read_error)?;
                    self.in_transaction = in_transaction;
                    self.is_lost = false;
                    return Err(error);
                }
                _ => return Err(wire::bad_message().into()),
            }
        }
    }

    fn send(&mut self, kind: u8, content: &[u8]) -> io::Result<()> {
        wire::send(&mut self.output, kind, |m| m.extend(content))?;
        self.output.flush()
    }

    fn receive(&mut self) -> Result<(u8, Vec<u8>)> {
        let message = wire::receive(&mut self.input, MAX_MESSAGE)?;
        message.ok_or_else(|| io::Error::other("the server closed the connection").into())
    }

    /// During the login an error is the end.
    fn receive_first(&mut self) -> Result<(u8, Vec<u8>)> {
        let (kind, content) = self.receive()?;
        if kind != wire::ERROR {
            return Ok((kind, content));
        }
        // With too many connections the server does not wait to see which
        // protocol it is, and answers in that of PostgreSQL.
        Err(match wire::read(&content, wire::read_error) {
            Ok((error, _)) => error,
            Err(_) => Error::Query("the server has too many connections".into()),
        })
    }
}

impl Canceller {
    pub fn cancel(&self) -> io::Result<()> {
        let mut stream = TcpStream::connect(self.address)?;
        let mut bytes = wire::HELLO.to_vec();
        wire::message(&mut bytes, wire::CANCEL, |m| {
            m.extend(self.id.to_le_bytes());
            m.extend(self.secret.to_le_bytes());
        });
        stream.write_all(&bytes)
    }
}
