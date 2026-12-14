//! Talks to the server as a PostgreSQL client would, byte by byte.

mod common;

use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};

use gzsql::engine::Database;
use gzsql::server;

use common::MemoryDisk;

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

/// Dates, decimals and the like, in both formats of the protocol.
#[test]
fn passes_values_of_all_types() {
    let mut c = Client::new(start());
    c.query("CREATE TABLE t (n DECIMAL, d DATE, t TIMESTAMP, b BLOB, j JSON)");
    let insert = "INSERT INTO t VALUES ($1, $2, $3, $4, $5)";
    let row = [
        Some("-12345.6780"),
        Some("2000-01-03"),
        Some("2026-12-14T10:00:00.5+04:00"),
        Some("\\x00ff"),
        Some("{\"a\": [1, 2]}"),
    ];
    assert_eq!(c.query_with(insert, &row), ["1", "2", "INSERT 0 1", "I"]);
    let text = "-12345.6780|2000-01-03|2026-12-14 06:00:00.5|\\x00ff|{\"a\":[1,2]}";
    assert_eq!(c.query("SELECT * FROM t"), [text, "SELECT 1", "I"]);
    for (condition, value) in [
        ("n = $1", "-12345.678"),
        ("d + $1 = '2000-01-05'", "2"),
        ("$1 + d = '2000-01-05'", "2"),
        ("$1 > t", "2026-12-14 06:00:01"),
        ("DATE_TRUNC('day', t) = $1", "2026-12-14"),
        ("b = $1", "\\x00FF"),
        ("j = $1", "{\"a\":[1,2]}"),
        ("j->$1 IS NOT NULL", "a"),
        ("$1::INT = 5", "5"),
        ("LENGTH($1) = 3", "abc"),
        ("COALESCE($1, n) = n", "-12345.678"),
    ] {
        let sql = format!("SELECT COUNT(*) FROM t WHERE {condition}");
        let wanted = ["1", "2", "1", "SELECT 1", "I"];
        assert_eq!(c.query_with(&sql, &[Some(value)]), wanted, "{sql}");
    }
    let wrong = c.query_with("SELECT * FROM t WHERE d = $1", &[Some("soon")]);
    assert_eq!(wrong, ["1", "42000", "I"]);

    // As PostgreSQL sends them: days and microseconds since 2000, and groups
    // of four digits.
    c.send('P', b"\0SELECT d, t, n, b FROM t\0\0\0");
    c.bind(&[], 1);
    c.send('E', b"\0\0\0\0\0");
    c.send('S', b"");
    let mut rows = Vec::new();
    loop {
        match c.receive() {
            ('D', content) => rows.push(content),
            ('Z', _) => break,
            _ => {}
        }
    }
    let mut wanted = vec![0, 4, 0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 8];
    let seconds = 9844 * 86_400 + 6 * 3600; // 2000-01-01 to 2026-12-14 06:00
    wanted.extend((seconds * 1_000_000 + 500_000_i64).to_be_bytes());
    let numeric: [u16; 7] = [3, 1, 0x4000, 4, 1, 2345, 6780];
    wanted.extend([0, 0, 0, 14]);
    wanted.extend(numeric.iter().flat_map(|n| n.to_be_bytes()));
    wanted.extend([0, 0, 0, 2, 0, 255]);
    assert_eq!(rows, [wanted]);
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
/// Takes many minutes, unless it is cancelled.
const ENDLESS: &str = "SELECT COUNT(*) FROM t a JOIN t b ON TRUE JOIN t c ON TRUE JOIN t d ON TRUE WHERE a.n + b.n + c.n + d.n < 0";

fn start_with_numbers() -> u16 {
    let port = start();
    let mut c = Client::new(port);
    c.query("CREATE TABLE t (n INT)");
    let rows: Vec<String> = (0..1000).map(|n| format!("({n})")).collect();
    c.query(&format!("INSERT INTO t VALUES {}", rows.join(",")));
    port
}

#[test]
fn a_long_query_keeps_nobody_waiting() {
    let port = start_with_numbers();
    let mut slow: Vec<Client> = (0..3).map(|_| Client::new(port)).collect();
    for client in &mut slow {
        client.send('Q', format!("{ENDLESS}\0").as_bytes());
    }
    thread::sleep(Duration::from_millis(100));
    let mut c = Client::new(port);
    // Reading, writing, changing tables that are being read.
    for n in 1..50 {
        assert_eq!(c.query("INSERT INTO t VALUES (-1)"), ["INSERT 0 1", "I"]);
        let wanted = [(1000 + n).to_string(), "SELECT 1".into(), "I".into()];
        assert_eq!(c.query("SELECT COUNT(*) FROM t"), wanted);
    }
    assert_eq!(c.query("DROP TABLE t"), ["DROP TABLE", "I"]);
    assert_eq!(c.query("SELECT * FROM t"), ["42000", "I"]);
    // Each is stopped alone.
    slow[1].cancel();
    assert_eq!(slow[1].answer(), ["57014", "I"]);
    assert_eq!(slow[1].query("SELECT 1"), ["1", "SELECT 1", "I"]);
    for i in [0, 2] {
        slow[i].stream.set_nonblocking(true).unwrap();
        let error = slow[i].stream.read(&mut [0]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        slow[i].stream.set_nonblocking(false).unwrap();
        slow[i].cancel();
        assert_eq!(slow[i].answer(), ["57014", "I"]);
    }
}

#[test]
fn rows_arrive_while_the_query_runs() {
    let port = start_with_numbers();
    let mut c = Client::new(port);
    // A hundred million rows would never fit, but the first ones are there at once.
    c.send(
        'Q',
        b"SELECT a.n, 'some text' FROM t a JOIN t b ON TRUE JOIN t c ON TRUE\0",
    );
    assert_eq!(c.receive().0, 'T');
    for _ in 0..10_000 {
        assert_eq!(c.receive().0, 'D');
    }
    // It reads what was there when it began.
    let mut other = Client::new(port);
    assert_eq!(other.query("DELETE FROM t"), ["DELETE 1000", "I"]);
    for _ in 0..10_000 {
        assert_eq!(c.receive().0, 'D');
    }
    c.cancel();
    let rest = c.answer();
    assert_eq!(rest[rest.len() - 2..], ["57014", "I"]);
    // An error in the middle comes after the rows before it.
    other.query("INSERT INTO t VALUES (2), (1), (0), (5)");
    let wanted = ["5", "10", "42000", "I"];
    assert_eq!(c.query("SELECT 10 / n FROM t"), wanted);
    // Whoever leaves in the middle does no harm.
    other.query("INSERT INTO t SELECT a.n FROM t a JOIN t b ON TRUE JOIN t c ON TRUE JOIN t d ON TRUE JOIN t e ON TRUE");
    for _ in 0..70 {
        let mut gone = Client::new(port);
        gone.send(
            'Q',
            b"SELECT * FROM t a JOIN t b ON TRUE JOIN t c ON TRUE\0",
        );
        assert_eq!(gone.receive().0, 'T');
    }
    assert_eq!(c.query("SELECT MAX(n) FROM t"), ["5", "SELECT 1", "I"]);
}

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
fn queries_inside_queries_have_types_and_parameters() {
    let mut c = Client::new(start());
    assert_eq!(
        c.query("CREATE TABLE p (id INT PRIMARY KEY, s TEXT)"),
        ["CREATE TABLE", "I"]
    );
    c.query("CREATE TABLE c (id INT, p INT REFERENCES p ON DELETE CASCADE)");
    c.query("INSERT INTO p VALUES (1, 'a'), (2, 'b')");
    assert_eq!(
        c.query("CREATE VIEW v AS SELECT id, s FROM p"),
        ["CREATE VIEW", "I"]
    );
    let insert = "INSERT INTO c SELECT $1, id FROM v WHERE s = $2";
    let wanted = ["1", "2", "INSERT 0 1", "I"];
    assert_eq!(c.query_with(insert, &[Some("5"), Some("b")]), wanted);
    assert_eq!(c.query("INSERT INTO c VALUES (6, 9)"), ["23503", "I"]);
    for (sql, value, found) in [
        ("SELECT (SELECT s FROM p WHERE id = $1)", "2", "b"),
        (
            "SELECT s FROM p WHERE id IN (SELECT p FROM c WHERE id = $1)",
            "5",
            "b",
        ),
        (
            "SELECT s FROM v WHERE EXISTS (SELECT 1 FROM c WHERE p = v.id AND id = $1)",
            "5",
            "b",
        ),
        (
            "SELECT id FROM p WHERE s = $1 UNION SELECT id FROM c WHERE p > 5",
            "a",
            "1",
        ),
        (
            "WITH w AS (SELECT id + $1 AS n FROM p) SELECT MAX(n) FROM w",
            "10",
            "12",
        ),
        ("SELECT id + SUM(id) OVER () FROM p LIMIT $1", "1", "4"),
    ] {
        let wanted = ["1", "2", found, "SELECT 1", "I"];
        assert_eq!(c.query_with(sql, &[Some(value)]), wanted, "{sql}");
    }
    assert_eq!(c.query("DELETE FROM p"), ["DELETE 2", "I"]);
    assert_eq!(c.query("SELECT * FROM c"), ["SELECT 0", "I"]);
    assert_eq!(c.query("DROP VIEW v"), ["DROP VIEW", "I"]);
}

#[test]
fn deeply_nested_statements_do_not_overflow_the_stack() {
    let mut c = Client::new(start());
    for (start, end) in [
        ("UPPER(", ")"),
        ("CASE WHEN true THEN ", " END"),
        ("CAST(", " AS TEXT)"),
        ("COALESCE(NULL, ", ")"),
        ("(", " || '')"),
    ] {
        let sql = format!("SELECT {}'Q'{}", start.repeat(199), end.repeat(199));
        assert_eq!(c.query(&sql), ["Q", "SELECT 1", "I"], "{start}");
        let sql = format!("SELECT {}'Q'{}", start.repeat(5000), end.repeat(5000));
        assert_eq!(c.query(&sql), ["42601", "I"], "{start}");
    }
    for (start, end) in [
        ("(SELECT ", ")"),
        ("(SELECT * FROM (SELECT ", " AS a) x)"),
        ("(WITH w AS (SELECT ", " AS a) SELECT a FROM w)"),
    ] {
        // Each of the last two holds two queries.
        let depth = if start.len() > 10 { 24 } else { 49 };
        let sql = format!("SELECT {}'Q'{}", start.repeat(depth), end.repeat(depth));
        assert_eq!(c.query(&sql), ["Q", "SELECT 1", "I"], "{start}");
        let sql = format!("SELECT {}'Q'{}", start.repeat(60), end.repeat(60));
        assert_eq!(c.query(&sql), ["42601", "I"], "{start}");
    }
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
