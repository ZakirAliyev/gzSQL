//! Talks to the server as a PostgreSQL client would, byte by byte.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use gzsql::disk::Disk;
use gzsql::engine::Database;
use gzsql::server;

#[derive(Default)]
struct MemoryDisk(Vec<u8>);

impl Disk for MemoryDisk {
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let at = offset as usize;
        buf.copy_from_slice(&self.0[at..at + buf.len()]);
        Ok(())
    }
    fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
        let at = offset as usize;
        self.0.resize(self.0.len().max(at + data.len()), 0);
        self.0[at..at + data.len()].copy_from_slice(data);
        Ok(())
    }
    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Starts a server with an empty database; returns its port.
fn start() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let db = Database::with_disk(Box::new(MemoryDisk::default()), 1000).unwrap();
        server::serve(db, listener).unwrap();
    });
    port
}

fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    stream
}

struct Client {
    stream: TcpStream,
    port: u16,
    /// Connection number and secret, as sent by the server.
    key: Vec<u8>,
}

impl Client {
    fn new(port: u16) -> Client {
        let mut stream = connect(port);
        let mut startup = 196_608_u32.to_be_bytes().to_vec();
        startup.extend(b"user\0x\0\0");
        let length = startup.len() as u32 + 4;
        stream.write_all(&length.to_be_bytes()).unwrap();
        stream.write_all(&startup).unwrap();
        let key = Vec::new();
        let mut client = Client { stream, port, key };
        loop {
            let (kind, content) = client.receive();
            match kind {
                'K' => client.key = content,
                'Z' => return client,
                _ => {}
            }
        }
    }

    fn send(&mut self, kind: char, content: &[u8]) {
        let mut message = vec![kind as u8];
        message.extend((content.len() as u32 + 4).to_be_bytes());
        message.extend(content);
        self.stream.write_all(&message).unwrap();
    }

    fn receive(&mut self) -> (char, Vec<u8>) {
        let mut head = [0; 5];
        self.stream.read_exact(&mut head).unwrap();
        let length = u32::from_be_bytes(head[1..].try_into().unwrap());
        let mut content = vec![0; length as usize - 4];
        self.stream.read_exact(&mut content).unwrap();
        (head[0] as char, content)
    }

    /// Reads the whole answer as text: rows as `a|b`, the end as its tag,
    /// errors as their code, and the rest as the letter of the message. The
    /// last item is the transaction status.
    fn answer(&mut self) -> Vec<String> {
        let mut list = Vec::new();
        loop {
            let (kind, content) = self.receive();
            list.push(match kind {
                'D' => cells(&content).join("|"),
                'C' => String::from_utf8_lossy(&content[..content.len() - 1]).into(),
                'E' => {
                    let mut fields = content.split(|b| *b == 0);
                    let code = fields.rfind(|f| f.starts_with(b"C")).unwrap();
                    String::from_utf8_lossy(code)[1..].into()
                }
                'Z' => {
                    list.push((content[0] as char).into());
                    return list;
                }
                'T' => continue,
                other => other.into(),
            });
        }
    }

    fn query(&mut self, sql: &str) -> Vec<String> {
        self.send('Q', format!("{sql}\0").as_bytes());
        self.answer()
    }

    /// Sends a statement with parameters in one go, as libraries do.
    fn query_with(&mut self, sql: &str, values: &[Option<&str>]) -> Vec<String> {
        self.send('P', format!("\0{sql}\0\0\0").as_bytes());
        self.bind(values, 0);
        self.send('E', b"\0\0\0\0\0");
        self.send('S', b"");
        self.answer()
    }

    fn bind(&mut self, values: &[Option<&str>], result_format: u8) {
        let mut bind = b"\0\0\0\0".to_vec();
        bind.extend((values.len() as u16).to_be_bytes());
        for value in values {
            match value {
                None => bind.extend((-1_i32).to_be_bytes()),
                Some(text) => {
                    bind.extend((text.len() as u32).to_be_bytes());
                    bind.extend(text.as_bytes());
                }
            }
        }
        bind.extend([0, 1, 0, result_format]);
        self.send('B', &bind);
    }

    fn cancel(&self) {
        let mut message = 16_u32.to_be_bytes().to_vec();
        message.extend(80_877_102_u32.to_be_bytes());
        message.extend(&self.key);
        connect(self.port).write_all(&message).unwrap();
    }
}

fn cells(row: &[u8]) -> Vec<String> {
    let mut rest = &row[2..];
    let mut cells = Vec::new();
    while !rest.is_empty() {
        let length = i32::from_be_bytes(rest[..4].try_into().unwrap());
        rest = &rest[4..];
        let length = usize::try_from(length).ok();
        let bytes = &rest[..length.unwrap_or(0)];
        cells.push(match length {
            None => "NULL".into(),
            Some(_) => match std::str::from_utf8(bytes) {
                Ok(text) if !text.contains('\0') => text.into(),
                _ => format!("{bytes:?}"),
            },
        });
        rest = &rest[bytes.len()..];
    }
    cells
}

#[test]
fn answers_simple_queries() {
    let mut c = Client::new(start());
    assert_eq!(
        c.query("CREATE TABLE t (a INT, s TEXT, b BOOL)"),
        ["CREATE TABLE", "I"]
    );
    assert_eq!(
        c.query("INSERT INTO t VALUES (1, 'ə;', true), (2, NULL, false);"),
        ["INSERT 0 2", "I"]
    );
    assert_eq!(
        c.query("SELECT * FROM t"),
        ["1|ə;|t", "2|NULL|f", "SELECT 2", "I"]
    );
    assert_eq!(c.query("SELECT 1"), ["1", "SELECT 1", "I"]);
    assert_eq!(c.query(" ; -- nothing"), ["I", "I"]);
    assert_eq!(c.query("SELEC"), ["42601", "I"]);
    assert_eq!(c.query("SELECT * FROM missing"), ["42000", "I"]);
    assert_eq!(c.query("BEGIN"), ["BEGIN", "T"]);
    assert_eq!(c.query("DELETE FROM t"), ["DELETE 2", "T"]);
    assert_eq!(c.query("SELEC"), ["42601", "T"]);
    assert_eq!(c.query("ROLLBACK"), ["ROLLBACK", "I"]);
    assert_eq!(c.query("UPDATE t SET a = a + 1"), ["UPDATE 2", "I"]);
}

#[test]
fn several_statements_in_one_message_are_one_transaction() {
    let mut c = Client::new(start());
    c.query("CREATE TABLE t (a INT)");
    let wanted = ["INSERT 0 1", "INSERT 0 1", "I"];
    assert_eq!(
        c.query("INSERT INTO t VALUES (1); INSERT INTO t VALUES (2)"),
        wanted
    );
    let wanted = ["DELETE 2", "42000", "I"];
    assert_eq!(c.query("DELETE FROM t; SELECT 1 / 0; SELECT 5"), wanted);
    assert_eq!(c.query("SELECT COUNT(*) FROM t"), ["2", "SELECT 1", "I"]);
}

#[test]
fn passes_parameters() {
    let mut c = Client::new(start());
    c.query("CREATE TABLE t (a INT, f FLOAT, s TEXT, b BOOL)");
    let insert = "INSERT INTO t VALUES ($1, $2, $3, $4)";
    let row = [
        Some("1"),
        Some("2"),
        Some("'; DELETE FROM t; --"),
        Some("true"),
    ];
    assert_eq!(c.query_with(insert, &row), ["1", "2", "INSERT 0 1", "I"]);
    c.query_with(insert, &[None; 4]);
    let found = "1|2.0|'; DELETE FROM t; --|t";
    for (condition, value) in [
        ("a = $1", "1"),
        ("f + $1 = 3", "1"),
        ("$1 = s", "'; DELETE FROM t; --"),
        ("$1 AND b", "t"),
        ("b = $1", "on"),
        ("a > 0 LIMIT $1", "1"),
    ] {
        let sql = format!("SELECT * FROM t WHERE {condition}");
        let wanted = ["1", "2", found, "SELECT 1", "I"];
        assert_eq!(c.query_with(&sql, &[Some(value)]), wanted, "{sql}");
    }
    // A NULL does not change the types that were announced.
    let wanted = ["1", "2", "NULL", "NULL", "SELECT 2", "I"];
    assert_eq!(c.query_with("SELECT a + $1 FROM t", &[None]), wanted);
    // Wrong values and a wrong number of them.
    let sql = "SELECT * FROM t WHERE a = $1";
    assert_eq!(c.query_with(sql, &[Some("x")]), ["1", "42000", "I"]);
    assert_eq!(c.query_with(sql, &[]), ["1", "42000", "I"]);
    assert_eq!(c.query_with("SELECT * FROM missing", &[]), ["42000", "I"]);
    assert_eq!(c.query_with("", &[]), ["1", "2", "I", "I"]);
}

#[test]
fn returns_new_rows_and_reports_broken_rules() {
    let mut c = Client::new(start());
    c.query("CREATE TABLE t (id SERIAL PRIMARY KEY, s TEXT NOT NULL, f FLOAT)");
    let insert = "INSERT INTO t (s, f) VALUES ($1, $2) RETURNING id, s";
    let wanted = ["1", "2", "1|a", "INSERT 0 1", "I"];
    assert_eq!(c.query_with(insert, &[Some("a"), Some("1")]), wanted);
    assert_eq!(
        c.query("INSERT INTO t (s) VALUES ('b'), ('c') RETURNING id"),
        ["2", "3", "INSERT 0 2", "I"]
    );
    assert_eq!(c.query("INSERT INTO t VALUES (1, 'x', 0)"), ["23505", "I"]);
    assert_eq!(
        c.query_with(insert, &[None, None]),
        ["1", "2", "23502", "I"]
    );

    // Parameters get their types from what they are compared with.
    for (condition, values, count) in [
        ("id IN ($1, $2)", &["1", "3"][..], "2"),
        ("id BETWEEN $1 AND $2", &["2", "3"], "2"),
        ("s LIKE $1", &["_"], "3"),
        ("f = CASE WHEN id = $1 THEN $2 ELSE 5 END", &["1", "1"], "1"),
    ] {
        let sql = format!("SELECT COUNT(*) FROM t WHERE {condition}");
        let values: Vec<_> = values.iter().map(|v| Some(*v)).collect();
        assert_eq!(
            c.query_with(&sql, &values),
            ["1", "2", count, "SELECT 1", "I"],
            "{sql}"
        );
    }

    assert_eq!(
        c.query("ALTER TABLE t ADD n INT DEFAULT 4"),
        ["ALTER TABLE", "I"]
    );
    assert_eq!(
        c.query("CREATE UNIQUE INDEX i ON t (s)"),
        ["CREATE INDEX", "I"]
    );
    assert_eq!(
        c.query("CREATE INDEX IF NOT EXISTS i ON t (s)"),
        ["CREATE INDEX", "I"]
    );
    assert_eq!(c.query("DROP INDEX i"), ["DROP INDEX", "I"]);

    // Another connection sees the old table until the change is saved.
    let mut other = Client::new(c.port);
    c.query("BEGIN");
    assert_eq!(c.query("ALTER TABLE t DROP f"), ["ALTER TABLE", "T"]);
    assert_eq!(c.query("DROP TABLE t"), ["DROP TABLE", "T"]);
    let sql = "SELECT * FROM t WHERE id = 1";
    assert_eq!(other.query(sql), ["1|a|1.0|4", "SELECT 1", "I"]);
    c.query("COMMIT");
    assert_eq!(other.query(sql), ["42000", "I"]);
    assert_eq!(c.query("DROP TABLE IF EXISTS t"), ["DROP TABLE", "I"]);
}

#[test]
fn sends_binary_values_and_rows_in_parts() {
    let mut c = Client::new(start());
    c.query("CREATE TABLE t (a INT, f FLOAT, b BOOL)");
    c.query("INSERT INTO t VALUES (258, 1, true), (2, 1, true), (3, 1, true)");
    c.send('P', b"\0SELECT a, f, b FROM t\0\0\0");
    c.bind(&[], 1);
    c.send('E', b"\0\0\0\0\x02"); // two rows, then the rest
    c.send('E', b"\0\0\0\0\0");
    c.send('S', b"");
    let answer = c.answer();
    assert_eq!(
        answer[2],
        "[0, 0, 0, 0, 0, 0, 1, 2]|[63, 240, 0, 0, 0, 0, 0, 0]|\u{1}"
    );
    assert_eq!(answer.len(), 8, "{answer:?}");
    assert_eq!(answer[4], "s");
    assert_eq!(answer[6..], ["SELECT 3", "I"]);
}

#[test]
fn others_read_the_last_commit_during_a_transaction() {
    let port = start();
    let (mut a, mut b) = (Client::new(port), Client::new(port));
    a.query("CREATE TABLE t (n INT)");
    a.query("INSERT INTO t VALUES (1), (2)");
    a.query("BEGIN");
    a.query("UPDATE t SET n = n + 10");
    a.query("CREATE TABLE new (n INT)");
    assert_eq!(a.query("SELECT * FROM t"), ["11", "12", "SELECT 2", "T"]);
    assert_eq!(b.query("SELECT * FROM t"), ["1", "2", "SELECT 2", "I"]);
    assert_eq!(b.query("SELECT * FROM new"), ["42000", "I"]);
    // B cannot end the transaction of A.
    assert_eq!(b.query("COMMIT"), ["42000", "I"]);
    assert_eq!(b.query("ROLLBACK"), ["42000", "I"]);
    a.query("COMMIT");
    assert_eq!(b.query("SELECT * FROM t"), ["11", "12", "SELECT 2", "I"]);
}

#[test]
fn writes_wait_for_the_transaction_of_another_connection() {
    let port = start();
    let (mut a, mut b) = (Client::new(port), Client::new(port));
    a.query("CREATE TABLE t (n INT)");
    a.query("BEGIN");
    a.query("INSERT INTO t VALUES (1)");
    let (done, finished) = channel();
    let waiting = thread::spawn(move || {
        let answer = b.query("UPDATE t SET n = n + 1");
        done.send(()).unwrap();
        (b, answer)
    });
    assert!(finished.recv_timeout(Duration::from_millis(300)).is_err());
    a.query("COMMIT");
    let (mut b, answer) = waiting.join().unwrap();
    assert_eq!(answer, ["UPDATE 1", "I"]);

    // Nobody waits forever.
    a.query("BEGIN");
    let start = Instant::now();
    assert_eq!(b.query("DELETE FROM t"), ["55P03", "I"]);
    assert!(start.elapsed() > Duration::from_secs(9));

    // A client that disappears does not keep the others out.
    a.query("DELETE FROM t");
    drop(a);
    assert_eq!(b.query("UPDATE t SET n = 5"), ["UPDATE 1", "I"]);
}

#[test]
fn a_statement_can_be_cancelled() {
    let port = start();
    let (mut a, mut b) = (Client::new(port), Client::new(port));
    a.query("CREATE TABLE t (n INT)");
    a.query(&format!(
        "INSERT INTO t VALUES {}",
        vec!["(1)"; 3000].join(",")
    ));
    // 27 billion combinations.
    a.send(
        'Q',
        b"SELECT COUNT(*) FROM t a JOIN t b ON a.n <= b.n JOIN t c ON b.n <= c.n\0",
    );
    thread::sleep(Duration::from_millis(300));
    let start = Instant::now();
    b.cancel(); // the wrong connection: nothing happens
    thread::sleep(Duration::from_millis(300));
    a.stream.set_nonblocking(true).unwrap();
    assert!(a.stream.peek(&mut [0]).is_err());
    a.stream.set_nonblocking(false).unwrap();
    a.cancel();
    assert_eq!(a.answer(), ["57014", "I"]);
    assert!(start.elapsed() < Duration::from_secs(5));
    assert_eq!(a.query("SELECT COUNT(*) FROM t"), ["3000", "SELECT 1", "I"]);
    assert_eq!(b.query("SELECT 1"), ["1", "SELECT 1", "I"]);
}

/// Money moves between accounts from many connections at once; the total must
/// be right at every moment and at the end.
#[test]
fn concurrent_transactions_stay_correct() {
    let port = start();
    let mut c = Client::new(port);
    c.query("CREATE TABLE t (id INT, n INT)");
    c.query("INSERT INTO t VALUES (0, 100), (1, 100), (2, 100), (3, 100)");
    let threads: Vec<_> = (0..8)
        .map(|t| {
            thread::spawn(move || {
                let mut c = Client::new(port);
                for i in 0..50 {
                    let (from, to) = ((t + i) % 4, (t + i * 3 + 1) % 4);
                    assert_eq!(c.query("BEGIN"), ["BEGIN", "T"]);
                    c.query(&format!("UPDATE t SET n = n - 1 WHERE id = {from}"));
                    c.query(&format!("UPDATE t SET n = n + 1 WHERE id = {to}"));
                    c.query(if i % 5 == 0 { "ROLLBACK" } else { "COMMIT" });
                    assert_eq!(c.query("SELECT SUM(n) FROM t")[0], "400");
                    c.query("INSERT INTO t VALUES (9, 0)");
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(c.query("SELECT SUM(n), COUNT(*) FROM t")[0], "400|404");
}

#[test]
fn bad_clients_do_not_disturb_others() {
    let port = start();
    let mut good = Client::new(port);
    for bytes in [
        &b"GET / HTTP/1.1\r\n\r\n"[..],
        &[0, 0, 0, 0],
        &[255; 100],
        &[0, 0, 0, 8, 0, 2, 0, 0], // protocol 2
        &[],
    ] {
        let mut stream = connect(port);
        stream.write_all(bytes).unwrap();
    }
    // A broken message after a correct start.
    for (kind, content) in [
        ('B', &b"x"[..]),
        ('P', b"no end"),
        ('Q', b"\xff\xfe\0"),
        ('?', b""),
    ] {
        let mut client = Client::new(port);
        client.send(kind, content);
    }
    // A huge length, with nothing behind it.
    let mut client = Client::new(port);
    client
        .stream
        .write_all(&[b'Q', 255, 255, 255, 255])
        .unwrap();
    assert_eq!(good.query("SELECT 1"), ["1", "SELECT 1", "I"]);

    // Encryption is declined, and the client may go on without it.
    let mut stream = connect(port);
    stream.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).unwrap();
    let mut answer = [0];
    stream.read_exact(&mut answer).unwrap();
    assert_eq!(answer, *b"N");
}

#[test]
fn connections_are_limited_and_places_are_freed() {
    let port = start();
    let mut clients: Vec<Client> = (0..server::MAX_CONNECTIONS)
        .map(|_| Client::new(port))
        .collect();
    let mut answer = Vec::new();
    connect(port).read_to_end(&mut answer).unwrap();
    assert!(answer.starts_with(b"E"));
    clients.truncate(1);
    thread::sleep(Duration::from_millis(300));
    Client::new(port);
}

#[test]
fn only_listens_on_this_computer() {
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
    let db = Database::with_disk(Box::new(MemoryDisk::default()), 10).unwrap();
    assert!(server::serve(db, listener).is_err());
}
