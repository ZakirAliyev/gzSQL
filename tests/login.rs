//! Logging in to the server in both protocols, and gzSQL's own one.

mod common;

use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::ops::ControlFlow;
use std::thread;
use std::time::{Duration, Instant};

use gzsql::client::{Client, Done};
use gzsql::engine::{Collected, Database, Receiver};
use gzsql::error::Result;
use gzsql::login::{from_base64, prove, to_base64};
use gzsql::server;
use gzsql::value::{DataType, Value};

use common::MemoryDisk;

fn start(statements: &[&str]) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut db = Database::with_disk(Box::new(MemoryDisk::default()), 1000).unwrap();
    for sql in statements {
        db.execute(sql).unwrap();
    }
    thread::spawn(move || server::serve(db, listener).unwrap());
    port
}

const USERS: [&str; 5] = [
    "CREATE TABLE t (id INT PRIMARY KEY, s TEXT)",
    "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
    "CREATE USER root PASSWORD 'boss' SUPERUSER",
    "CREATE USER \"Əli\" PASSWORD 'gizli söz, = ''1'''",
    "GRANT SELECT ON t TO \"Əli\"",
];
const PASSWORD: &str = "gizli söz, = '1'";

fn connect(port: u16, user: &str, password: &str) -> Result<Client> {
    Client::connect((Ipv4Addr::LOCALHOST, port), user, || Ok(password.into()))
}

/// The rows as text.
fn rows(client: &mut Client, sql: &str) -> Result<Vec<String>> {
    let mut found = Collected::default();
    client.query(sql, &[], &mut found)?;
    let rows = found.rows.iter().map(|row| {
        let cells: Vec<String> = row.iter().map(Value::to_string).collect();
        cells.join(" ")
    });
    Ok(rows.collect())
}

fn run(client: &mut Client, sql: &str) -> Result<Done> {
    client.query(sql, &[], &mut Collected::default())
}

#[track_caller]
fn assert_code<T: std::fmt::Debug>(result: Result<T>, code: &str) {
    assert_eq!(result.unwrap_err().code(), code);
}

// ---- the own protocol ----

#[test]
fn only_the_right_password_opens_the_door() {
    let port = start(&USERS);
    let mut ali = connect(port, "Əli", PASSWORD).unwrap();
    assert_eq!(rows(&mut ali, "SELECT * FROM t").unwrap(), ["1 a", "2 b"]);
    for (user, password) in [
        ("Əli", "gizli"),
        ("Əli", ""),
        ("Əli", "boss"),
        ("əli", PASSWORD),
        ("", ""),
        ("nobody", "boss"),
    ] {
        let start = Instant::now();
        let error = connect(port, user, password).err().unwrap();
        // Nothing tells whether there is such a user.
        assert_eq!(error.to_string(), "error: wrong user name or password");
        assert!(start.elapsed() > Duration::from_millis(400));
    }
    assert!(connect(port, "root", "boss").is_ok());
}

#[test]
fn rights_count_at_once() {
    let port = start(&USERS);
    let mut root = connect(port, "root", "boss").unwrap();
    let mut ali = connect(port, "Əli", PASSWORD).unwrap();
    assert_code(run(&mut ali, "DELETE FROM t"), "42501");
    run(&mut root, "GRANT DELETE ON t TO \"Əli\"").unwrap();
    assert_eq!(run(&mut ali, "DELETE FROM t").unwrap().rows, Some(2));
    run(&mut root, "REVOKE ALL ON t FROM \"Əli\"").unwrap();
    assert_code(run(&mut ali, "SELECT * FROM t"), "42501");
    // Inside a transaction another thread runs the queries.
    run(&mut ali, "BEGIN").unwrap();
    assert_code(run(&mut ali, "SELECT * FROM t"), "42501");
    assert_code(run(&mut ali, "INSERT INTO t VALUES (1, 'x')"), "42501");
    run(&mut ali, "ROLLBACK").unwrap();
    // The old password keeps working where it was used, the new one is needed
    // from now on.
    run(&mut ali, "ALTER USER \"Əli\" PASSWORD 'new'").unwrap();
    run(&mut ali, "SELECT 1").unwrap();
    assert_code(connect(port, "Əli", PASSWORD).map(drop), "28P01");
    let mut second = connect(port, "Əli", "new").unwrap();
    run(&mut root, "DROP USER \"Əli\"").unwrap();
    for client in [&mut ali, &mut second] {
        assert_code(run(client, "SELECT 1"), "42501");
    }
}

#[test]
fn without_users_nobody_is_asked() {
    let port = start(&["CREATE TABLE t (a INT)"]);
    let address = (Ipv4Addr::LOCALHOST, port);
    let open = || Client::connect(address, "root", || panic!("no password is needed"));
    let (mut first, mut second) = (open().unwrap(), open().unwrap());
    run(&mut first, "INSERT INTO t VALUES (1)").unwrap();
    run(&mut first, "CREATE USER root PASSWORD 'boss' SUPERUSER").unwrap();
    // Having used the name before does not count.
    for client in [&mut first, &mut second] {
        assert_code(run(client, "SELECT * FROM t"), "42501");
        assert_code(run(client, "BEGIN"), "42501");
    }
    let mut root = connect(port, "root", "boss").unwrap();
    assert_eq!(rows(&mut root, "SELECT * FROM t").unwrap(), ["1"]);
}

#[test]
fn values_and_errors_arrive_as_they_are() {
    let port = start(&USERS);
    let mut c = connect(port, "root", "boss").unwrap();
    assert_eq!(c.version(), env!("CARGO_PKG_VERSION"));
    run(
        &mut c,
        "CREATE TABLE v (i INT, f FLOAT, t TEXT, o BOOL, d DECIMAL(10, 3), a DATE,
            m TIMESTAMP, b BLOB, j JSON)",
    )
    .unwrap();
    let parse = |text: &str, data_type| Value::parse(text, data_type).unwrap();
    let full = vec![
        Value::Int(i64::MIN),
        Value::Float(-0.1),
        Value::Text("ə\0\n'$1".into()),
        Value::Bool(true),
        parse("-1234567.890", DataType::Decimal),
        parse("2026-12-14", DataType::Date),
        parse("1969-01-01 00:00:00.000001", DataType::Timestamp),
        Value::Blob(vec![0, 255]),
        parse("{\"a\":[1]}", DataType::Json),
    ];
    let insert = "INSERT INTO v VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING *";
    let empty = vec![Value::Null; 9];
    for row in [&full, &empty] {
        let mut found = Collected::default();
        let done = c.query(insert, row, &mut found).unwrap();
        assert_eq!(found.rows, std::slice::from_ref(row));
        assert_eq!(done.rows, Some(1));
    }
    let mut found = Collected::default();
    let done = c.query("SELECT * FROM v", &[], &mut found).unwrap();
    assert_eq!((done.what.as_str(), done.rows), ("SELECT", Some(2)));
    assert_eq!(found.rows, [full, empty]);
    let types: Vec<DataType> = found.columns.iter().map(|(_, t)| *t).collect();
    assert_eq!(
        types[0..3],
        [DataType::Int, DataType::Float, DataType::Text]
    );
    assert_eq!(found.columns[8], ("j".to_string(), DataType::Json));

    for (sql, wanted) in [
        ("SELEC", "syntax error: "),
        ("SELECT * FROM nothing", "error: no table \"nothing\""),
        ("INSERT INTO t VALUES (1, 'x')", "error: "),
        ("INSERT INTO t VALUES (NULL, 'x')", "error: "),
        ("SELECT $1", "error: "),
        ("SELECT 1; SELECT 2", "syntax error: "),
        ("DEALLOCATE x", "error: only"),
    ] {
        let error = run(&mut c, sql).unwrap_err().to_string();
        assert!(error.starts_with(wanted), "{sql}: {error}");
    }
    assert_code(run(&mut c, "INSERT INTO t VALUES (1, 'x')"), "23505");
    let nothing = run(&mut c, " -- only this").unwrap();
    assert_eq!((nothing.what.as_str(), nothing.rows), ("", None));

    // Transactions, also after an error in them.
    assert!(!c.in_transaction());
    run(&mut c, "BEGIN").unwrap();
    assert!(c.in_transaction());
    assert_eq!(run(&mut c, "DELETE FROM t").unwrap().rows, Some(2));
    assert_code(run(&mut c, "SELECT 1 / 0"), "42000");
    assert!(c.in_transaction());
    assert_eq!(rows(&mut c, "SELECT COUNT(*) FROM t").unwrap(), ["0"]);
    run(&mut c, "ROLLBACK").unwrap();
    assert!(!c.in_transaction());
    assert_eq!(rows(&mut c, "SELECT COUNT(*) FROM t").unwrap(), ["2"]);
    let tables = rows(&mut c, "SHOW TABLES").unwrap();
    assert_eq!(tables[0], "t (id INT PRIMARY KEY, s TEXT)");
}

#[test]
fn impossible_values_are_refused() {
    let mut c = connect(start(&[]), "x", "").unwrap();
    for value in [
        Value::Float(f64::NAN),
        Value::Float(f64::NEG_INFINITY),
        Value::Date(i32::MAX),
        Value::Timestamp(i64::MIN),
        Value::Json("{".into()),
    ] {
        let values = [Value::Null, value];
        let error = c.query("SELECT $1, $2", &values, &mut Collected::default());
        let text = error.unwrap_err().to_string();
        assert_eq!(text, "error: the value of $2 is not possible");
    }
    // JSON is brought into its normal form.
    let mut found = Collected::default();
    let json = Value::Json("{ \"b\": 1, \"a\": 2 }".into());
    c.query("SELECT $1", &[json], &mut found).unwrap();
    assert_eq!(found.rows[0][0].to_string(), "{\"a\":2,\"b\":1}");
}

/// Takes some rows and then no more.
struct FirstRows(usize, Vec<Vec<Value>>);

impl Receiver for FirstRows {
    fn columns(&mut self, _: Vec<(String, DataType)>) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
    fn row(&mut self, row: Vec<Value>) -> ControlFlow<()> {
        self.1.push(row);
        if self.1.len() == self.0 {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }
}

#[test]
fn long_results_and_long_queries() {
    let port = start(&["CREATE TABLE t (n INT)"]);
    let mut c = connect(port, "x", "").unwrap();
    let values: Vec<String> = (0..1000).map(|n| format!("({n})")).collect();
    run(
        &mut c,
        &format!("INSERT INTO t VALUES {}", values.join(",")),
    )
    .unwrap();
    let sql = "SELECT a.n, b.n FROM t a JOIN t b ON b.n < 100 ORDER BY a.n, b.n";
    let mut found = Collected::default();
    assert_eq!(c.query(sql, &[], &mut found).unwrap().rows, Some(100_000));
    let expected = (0..100_000).map(|i| vec![Value::Int(i / 100), Value::Int(i % 100)]);
    assert!(found.rows.into_iter().eq(expected));
    // Whoever wants no more rows can go on with the next statement.
    let mut some = FirstRows(3, Vec::new());
    c.query(sql, &[], &mut some).unwrap();
    assert_eq!(some.1.len(), 3);
    assert_eq!(rows(&mut c, "SELECT MAX(n) FROM t").unwrap(), ["999"]);

    let endless = "SELECT COUNT(*) FROM t a JOIN t b ON TRUE JOIN t c ON TRUE JOIN t d ON TRUE";
    for in_transaction in [false, true] {
        if in_transaction {
            run(&mut c, "BEGIN").unwrap();
        }
        let canceller = c.canceller();
        let helper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            canceller.cancel().unwrap();
        });
        assert_code(run(&mut c, endless), "57014");
        helper.join().unwrap();
        assert_eq!(rows(&mut c, "SELECT 1").unwrap(), ["1"]);
    }
}

#[test]
fn bad_messages_end_only_their_connection() {
    let port = start(&USERS);
    let mut root = connect(port, "root", "boss").unwrap();
    let login = |user: &[u8]| {
        let mut content = (user.len() as u32).to_le_bytes().to_vec();
        content.extend(user);
        content.extend([0; 32]);
        let mut message = b"gzSQL\x01L".to_vec();
        message.extend((content.len() as u32 + 4).to_be_bytes());
        message.extend(content);
        message
    };
    let query = b"Q\0\0\0\x14\x08\0\0\0SELECT 1\0\0\0\0";
    for bytes in [
        b"gzSQL\x02L\0\0\0\x04".to_vec(), // a version that does not exist
        b"gzipped".to_vec(),
        b"gzSQL\x01L\0\0\0\x00".to_vec(),
        b"gzSQL\x01L\xff\xff\xff\xff".to_vec(),
        b"gzSQL\x01L\0\0\0\x08\xff\xff\xff\xff".to_vec(),
        b"gzSQL\x01X\0\0\0\x0c\x01\0\0\0\x01\0\0\0".to_vec(),
        login(b"\xff\xfe"),
        // Without a proof, or with a wrong one, nothing is run.
        [b"gzSQL\x01".as_slice(), query].concat(),
        [login(b"root"), query.to_vec()].concat(),
        [login(b"root"), b"P\0\0\0\x05x".to_vec(), query.to_vec()].concat(),
    ] {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        stream.write_all(&bytes).unwrap();
        let mut answer = Vec::new();
        match stream.read_to_end(&mut answer) {
            Ok(_) => {}
            Err(e) => assert_eq!(e.kind(), ErrorKind::ConnectionReset, "{bytes:?}"),
        }
        for kind in *b"WRD" {
            assert_ne!(answer.first(), Some(&kind), "{bytes:?}");
        }
        assert!(!answer.windows(6).any(|w| w == b"SELECT"), "{bytes:?}");
    }
    run(&mut root, "SELECT 1").unwrap();
}

#[test]
fn too_many_connections_are_told() {
    let port = start(&[]);
    let mut clients = Vec::new();
    let error = loop {
        match connect(port, "x", "") {
            Ok(client) => clients.push(client),
            Err(error) => break error,
        }
    };
    assert_eq!(clients.len(), server::MAX_CONNECTIONS);
    let text = error.to_string();
    assert!(
        text.contains("too many connections") || error.code() == "58030",
        "{text}"
    );
}

/// A server that does not know the password cannot pretend to.
#[test]
fn false_servers_are_found_out() {
    let challenge = |iterations: u32| {
        let mut content = vec![7; 16];
        content.extend(iterations.to_le_bytes());
        content.extend([7; 32]);
        content
    };
    let welcome = |has_proof: u8| {
        let mut content = vec![has_proof];
        content.extend([7; 32]);
        content.extend([0; 12]);
        content
    };
    for (iterations, has_proof, wanted) in [
        (4096, 1, "not the right server"),
        (4096, 0, "not the right server"),
        (1, 1, "unsafe"),
        (u32::MAX, 1, "unsafe"),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut bytes = Vec::new();
        for (kind, content) in [(b'A', challenge(iterations)), (b'W', welcome(has_proof))] {
            bytes.push(kind);
            bytes.extend((content.len() as u32 + 4).to_be_bytes());
            bytes.extend(content);
        }
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(&bytes).unwrap();
            let _ = stream.read_to_end(&mut Vec::new());
        });
        let error = connect(port, "root", "boss").err().unwrap().to_string();
        assert!(error.contains(wanted), "{error}");
    }
}

// ---- the PostgreSQL protocol ----

struct Postgres(TcpStream);

impl Postgres {
    /// Sends the first message.
    fn new(port: u16, user: &str) -> Postgres {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let mut content = 196_608_u32.to_be_bytes().to_vec();
        content.extend(format!("database\0x\0user\0{user}\0\0").as_bytes());
        stream
            .write_all(&(content.len() as u32 + 4).to_be_bytes())
            .unwrap();
        stream.write_all(&content).unwrap();
        Postgres(stream)
    }

    fn send(&mut self, kind: u8, content: &[u8]) {
        let mut message = vec![kind];
        message.extend((content.len() as u32 + 4).to_be_bytes());
        message.extend(content);
        self.0.write_all(&message).unwrap();
    }

    /// The next message, or `None` at the end.
    fn receive(&mut self) -> Option<(char, Vec<u8>)> {
        let mut head = [0; 5];
        self.0.read_exact(&mut head).ok()?;
        let length = u32::from_be_bytes(head[1..].try_into().unwrap());
        let mut content = vec![0; length as usize - 4];
        self.0.read_exact(&mut content).ok()?;
        Some((head[0] as char, content))
    }

    /// Answers the question for the password. `change` can spoil messages.
    fn log_in(&mut self, password: &str, change: fn(usize, String) -> String) {
        let (kind, content) = self.receive().unwrap();
        assert_eq!(
            (kind, &content[..]),
            ('R', &b"\0\0\0\x0aSCRAM-SHA-256\0\0"[..])
        );
        let first = "n=,r=abc";
        let sent = change(0, format!("n,,{first}"));
        let mut message = b"SCRAM-SHA-256\0".to_vec();
        message.extend((sent.len() as u32).to_be_bytes());
        message.extend(sent.as_bytes());
        self.send(b'p', &message);

        let Some(('R', content)) = self.receive() else {
            return;
        };
        let challenge = std::str::from_utf8(&content[4..]).unwrap();
        let parts: Vec<&str> = challenge.split(',').map(|part| &part[2..]).collect();
        assert!(parts[0].starts_with("abc") && parts[0].len() > 20);
        let salt = from_base64(parts[1]).unwrap();
        let last = change(1, format!("c=biws,r={}", parts[0]));
        let conversation = format!("{first},{challenge},{last}");
        let (proof, answer) = prove(
            password,
            &salt,
            parts[2].parse().unwrap(),
            conversation.as_bytes(),
        );
        let proof = change(2, to_base64(&proof));
        self.send(b'p', format!("{last},p={proof}").as_bytes());
        if let Some(('R', content)) = self.receive() {
            assert_eq!(
                content[4..],
                *format!("v={}", to_base64(&answer)).as_bytes()
            );
            assert_eq!(self.receive().unwrap(), ('R', vec![0; 4]));
            while self.receive().unwrap().0 != 'Z' {}
        }
    }

    /// The kinds of the messages up to the next 'Z', with the code of errors.
    fn answer(&mut self) -> String {
        let mut kinds = String::new();
        loop {
            let (kind, content) = self.receive().unwrap();
            if kind == 'Z' {
                return kinds;
            }
            kinds.push(kind);
            if kind == 'E' {
                let mut fields = content.split(|b| *b == 0);
                let code = fields.find(|f| f.starts_with(b"C")).unwrap();
                kinds.push_str(std::str::from_utf8(&code[1..]).unwrap());
            }
        }
    }

    fn query(&mut self, sql: &str) -> String {
        self.send(b'Q', format!("{sql}\0").as_bytes());
        self.answer()
    }

    /// Whether the server has closed the connection without letting us in.
    fn is_refused(&mut self) -> bool {
        // The error itself may have been read during the login already.
        std::iter::from_fn(|| self.receive()).all(|(kind, _)| kind == 'E')
    }
}

#[test]
fn postgres_clients_log_in_with_scram() {
    let port = start(&USERS);
    let mut ali = Postgres::new(port, "Əli");
    ali.log_in(PASSWORD, |_, text| text);
    assert_eq!(ali.query("SELECT * FROM t"), "TDDC");
    assert_eq!(ali.query("SHOW TABLES"), "TDDC");
    assert_eq!(ali.query("DELETE FROM t"), "E42501");
    // In the long form too, where the statement is described first.
    ali.send(b'P', b"\0DELETE FROM t\0\0\0");
    ali.send(b'S', b"");
    assert_eq!(ali.answer(), "E42501");

    for user in ["Əli", "nobody", ""] {
        let mut client = Postgres::new(port, user);
        client.log_in("wrong", |_, text| text);
        assert!(client.is_refused(), "{user}");
    }
    let changes: [fn(usize, String) -> String; 7] = [
        |i, text| if i == 2 { "AAAA".into() } else { text },
        |i, text| if i == 2 { "*".into() } else { text },
        |i, text| if i == 1 { text + "x" } else { text },
        |i, text| {
            if i == 1 {
                text.replace("biws", "eSws")
            } else {
                text
            }
        },
        |i, text| {
            if i == 0 {
                text.replace("n,,", "p=tls-unique,,")
            } else {
                text
            }
        },
        |i, text| {
            if i == 0 {
                text.replace("r=", "x=")
            } else {
                text
            }
        },
        |i, text| if i == 0 { "ə".into() } else { text },
    ];
    for (i, change) in changes.into_iter().enumerate() {
        let mut client = Postgres::new(port, "Əli");
        client.log_in(PASSWORD, change);
        assert!(client.is_refused(), "{i}");
    }
    // A query instead of the password.
    let mut client = Postgres::new(port, "root");
    client.receive().unwrap();
    client.send(b'Q', b"SELECT 1\0");
    assert!(client.is_refused());
}

#[test]
fn prepared_statements_can_be_forgotten() {
    let mut c = Postgres::new(start(&[]), "x");
    while c.receive().unwrap().0 != 'Z' {}
    let prepare = |c: &mut Postgres| {
        for name in ["a", "b"] {
            c.send(b'P', format!("{name}\0SELECT 1\0\0\0").as_bytes());
        }
        c.send(b'S', b"");
        assert_eq!(c.answer(), "11");
    };
    let exists = |c: &mut Postgres, name: &str| {
        c.send(b'D', format!("S{name}\0").as_bytes());
        c.send(b'S', b"");
        !c.answer().contains('E')
    };
    prepare(&mut c);
    assert_eq!(c.query("DEALLOCATE a"), "C");
    assert!(!exists(&mut c, "a") && exists(&mut c, "b"));
    assert_eq!(c.query("DEALLOCATE a"), "E42000");
    prepare(&mut c);
    // As libraries do it.
    c.send(b'P', b"\0DEALLOCATE PREPARE b\0\0\0");
    c.send(b'B', &[0; 8]);
    c.send(b'E', b"\0\0\0\0\0");
    c.send(b'S', b"");
    assert_eq!(c.answer(), "12C");
    assert!(exists(&mut c, "a") && !exists(&mut c, "b"));
    assert_eq!(c.query("DEALLOCATE ALL"), "C");
    assert!(!exists(&mut c, "a"));
}
