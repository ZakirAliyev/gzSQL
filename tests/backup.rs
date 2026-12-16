//! BACKUP, restoring, and VACUUM, also while others use the database.

mod common;

use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;

use gzsql::client::Client;
use gzsql::disk::Disk;
use gzsql::engine::{Collected, Database};
use gzsql::error::{Error, Result};
use gzsql::server;

use common::{MemoryDisk, error, query};

/// A new directory that is gone after the test.
struct Directory(PathBuf);

impl Directory {
    fn new() -> Directory {
        static COUNT: AtomicU64 = AtomicU64::new(0);
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let name = format!("gzsql-test-{}-{n}", std::process::id());
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Directory(path)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }

    fn names(&self) -> Vec<String> {
        let files = fs::read_dir(&self.0).unwrap();
        let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<String> = names.collect();
        names.sort();
        names
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE t (id SERIAL PRIMARY KEY, name TEXT UNIQUE, n INT DEFAULT 5, long TEXT)",
    "CREATE INDEX by_n ON t (n, name)",
    "CREATE TABLE child (t_id INT REFERENCES t ON DELETE CASCADE)",
    "CREATE TABLE nothing (a INT UNIQUE)",
    "CREATE VIEW v AS SELECT COUNT(*) AS n FROM t",
    "CREATE USER root PASSWORD 'x' SUPERUSER",
    "CREATE USER ali PASSWORD 'x'",
    "GRANT SELECT, INSERT ON t, v TO ali",
];

fn fill(db: &mut Database, rows: usize) {
    db.execute("BEGIN").unwrap();
    for i in 0..rows {
        // Some values need pages of their own.
        let long = "x".repeat(if i % 50 == 0 { 9000 } else { i % 200 });
        let name = i * 7919 % 100_003;
        db.execute(&format!(
            "INSERT INTO t (name, n, long) VALUES ('name {name}', {}, '{long}')",
            i % 10
        ))
        .unwrap();
    }
    db.execute("INSERT INTO child SELECT id FROM t WHERE n = 3")
        .unwrap();
    db.execute("COMMIT").unwrap();
}

/// Everything that can be seen.
fn content(db: &mut Database) -> Vec<String> {
    db.check().unwrap();
    let mut lines = query(db, "SHOW TABLES");
    lines.extend(query(db, "SHOW USERS"));
    for table in ["t", "child", "nothing"] {
        lines.extend(query(db, &format!("SELECT * FROM {table}")));
    }
    lines
}

#[test]
fn a_backup_is_the_same_database() {
    let directory = Directory::new();
    let (path, copy) = (directory.file("my.db"), directory.file("copy's.gzsql"));
    let statement = format!("BACKUP TO '{}'", copy.replace('\'', "''"));
    let mut db = Database::open(&path).unwrap();
    for sql in SCHEMA {
        db.execute(sql).unwrap();
    }
    fill(&mut db, 3000);
    db.execute("DELETE FROM t WHERE id > 2000").unwrap();
    db.execute(&statement).unwrap();
    assert_eq!(directory.names(), ["copy's.gzsql", "my.db"]);
    let expected = content(&mut db);
    // It has no free space, and later changes do not reach it.
    db.execute("DELETE FROM t").unwrap();
    let mut read_only = Database::open_read_only(&copy).unwrap();
    assert_eq!(read_only.check().unwrap().1, 0);
    assert_eq!(content(&mut read_only), expected);
    assert!(matches!(
        read_only.execute("DELETE FROM t"),
        Err(Error::Io(_))
    ));
    drop(read_only);

    // It is a database like any other.
    let mut copy = Database::open(&copy).unwrap();
    assert_eq!(content(&mut copy), expected);
    copy.execute("INSERT INTO t (name) VALUES ('new')").unwrap();
    let last = query(
        &mut copy,
        "SELECT MAX(id), MAX(n) FROM t WHERE name = 'new'",
    );
    assert_eq!(last, ["3001 5"]);
    copy.check().unwrap();

    // Nothing is ever overwritten.
    let message = error(&mut db, &statement);
    assert!(message.starts_with("error: there is already a file"));
    assert_eq!(query(&mut copy, "SELECT COUNT(*) FROM t"), ["2001"]);
    assert!(db.execute("BACKUP TO '/no/such/place/x'").is_err());
    assert!(db.execute("BACKUP TO ''").is_err());
}

#[test]
fn an_empty_database_can_be_backed_up_too() {
    let directory = Directory::new();
    let copy = directory.file("copy");
    let mut db = common::database(&[]);
    db.execute("VACUUM").unwrap();
    db.execute(&format!("BACKUP TO '{copy}'")).unwrap();
    assert_eq!(query(&mut db, "SHOW TABLES"), [""; 0]);
    let mut copy = Database::open_read_only(&copy).unwrap();
    assert_eq!(query(&mut copy, "SHOW TABLES"), [""; 0]);
}

#[test]
fn reading_only_neither_creates_nor_changes_files() {
    let directory = Directory::new();
    let path = directory.file("x");
    assert!(Database::open_read_only(&path).is_err());
    assert_eq!(directory.names(), [""; 0]);
    // An empty file is no backup of an empty database.
    fs::write(&path, "").unwrap();
    assert!(matches!(
        Database::open_read_only(&path),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(fs::read(&path).unwrap(), b"");

    // Damage in one copy of the header is no problem, and stays.
    let mut db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE t (a INT)").unwrap();
    drop(db);
    let mut bytes = fs::read(&path).unwrap();
    bytes[9] ^= 1;
    fs::write(&path, &bytes).unwrap();
    let mut db = Database::open_read_only(&path).unwrap();
    db.check().unwrap();
    // Several may read at once, but nobody may write meanwhile.
    Database::open_read_only(&path).unwrap();
    assert!(matches!(Database::open(&path), Err(Error::Query(_))));
    drop(db);
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn a_damaged_database_gives_no_backup() {
    let directory = Directory::new();
    let path = directory.file("my.db");
    let mut db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE t (a TEXT)").unwrap();
    for _ in 0..10 {
        let text = "y".repeat(900);
        db.execute(&format!("INSERT INTO t VALUES ('{text}')"))
            .unwrap();
    }
    db.execute("VACUUM").unwrap();
    drop(db);
    let mut bytes = fs::read(&path).unwrap();
    let place = bytes.windows(9).rposition(|w| w == b"yyyyyyyyy").unwrap();
    bytes[place] ^= 1;
    fs::write(&path, bytes).unwrap();
    let mut db = Database::open(&path).unwrap();
    assert!(matches!(db.check(), Err(Error::Corrupt(_))));
    let copy = directory.file("copy");
    let result = db.execute(&format!("BACKUP TO '{copy}'"));
    assert!(matches!(result, Err(Error::Corrupt(_))));
    assert_eq!(directory.names(), ["my.db"]);
}

#[test]
fn vacuum_makes_the_file_small() {
    let disk = MemoryDisk::default();
    // A tiny cache, so pages are also written in the middle.
    let mut db = Database::with_disk(Box::new(disk.clone()), 8).unwrap();
    for sql in SCHEMA {
        db.execute(sql).unwrap();
    }
    fill(&mut db, 4000);
    let mut sizes = Vec::new();
    for kept in [4000, 3900, 2000, 100, 1, 0] {
        db.execute(&format!("DELETE FROM t WHERE id > {kept}"))
            .unwrap();
        let expected = content(&mut db);
        let (pages, free) = db.check().unwrap();
        db.execute("VACUUM").unwrap();
        assert_eq!(content(&mut db), expected);
        let (after, still_free) = db.check().unwrap();
        // Two pages for the list of free pages may remain.
        assert!(after <= pages - free + 3, "{pages} {free} {after}");
        assert!(still_free <= 2, "{still_free}");
        assert_eq!(disk.len().unwrap(), u64::from(after) * 4096);
        // The data can still be changed and opened again.
        db.execute("INSERT INTO t (name) VALUES ('new')").unwrap();
        db.execute("DELETE FROM t WHERE name = 'new'").unwrap();
        drop(db);
        db = Database::with_disk(Box::new(disk.clone()), 8).unwrap();
        assert_eq!(query(&mut db, "SELECT COUNT(*) FROM t"), [kept.to_string()]);
        sizes.push(after);
    }
    assert!(sizes.is_sorted_by(|a, b| a >= b), "{sizes:?}");
    assert!(sizes[5] < 20, "{sizes:?}");
}

#[test]
fn vacuum_and_backup_need_the_rights_and_no_transaction() {
    let mut db = common::database(&["CREATE TABLE t (a INT)", "BEGIN"]);
    for sql in ["VACUUM", "BACKUP TO 'never.gzsql'"] {
        let message = error(&mut db, sql);
        assert!(message.ends_with("cannot run inside a transaction"));
    }
    db.execute("ROLLBACK").unwrap();
    let snapshot = db.snapshot();
    db.execute("INSERT INTO t VALUES (1)").unwrap();
    let cancel = db.cancel_flag();
    cancel.store(true, Ordering::Relaxed);
    assert!(matches!(db.execute("VACUUM"), Err(Error::Cancelled)));
    cancel.store(false, Ordering::Relaxed);
    drop(snapshot);
    db.execute("VACUUM").unwrap();
    db.check().unwrap();

    let port = start(SCHEMA);
    let mut ali = connect(port, "ali");
    for sql in ["VACUUM", "BACKUP TO 'never.gzsql'"] {
        assert!(matches!(run(&mut ali, sql), Err(Error::Denied(_))));
    }
    assert!(!fs::exists("never.gzsql").unwrap());
}

// ---- on a server ----

fn start(statements: &'static [&str]) -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || server::serve(common::database(statements), listener).unwrap());
    port
}

fn connect(port: u16, user: &str) -> Client {
    Client::connect((Ipv4Addr::LOCALHOST, port), user, || Ok("x".into())).unwrap()
}

fn run(client: &mut Client, sql: &str) -> Result<Vec<String>> {
    let mut found = Collected::default();
    client.query(sql, &[], &mut found)?;
    let lines = found.rows.iter().map(|row| {
        let cells: Vec<String> = row.iter().map(|value| value.to_string()).collect();
        cells.join(" ")
    });
    Ok(lines.collect())
}

/// Ends the work of the other threads, also if this one fails.
struct Ends<'a>(&'a AtomicBool);

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Two accounts between which money moves all the time: every version of the
/// database has the same sum.
#[test]
fn others_go_on_working_meanwhile() {
    let port = start(&[
        "CREATE TABLE account (id INT PRIMARY KEY, money INT)",
        "INSERT INTO account VALUES (1, 1000), (2, 1000)",
        "CREATE TABLE ballast (id SERIAL PRIMARY KEY, t TEXT)",
    ]);
    let directory = Directory::new();
    let is_over = AtomicBool::new(false);
    let moves = AtomicU64::new(0);
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ends = Ends(&is_over);
            let mut client = connect(port, "x");
            while !is_over.load(Ordering::Relaxed) {
                let change = "UPDATE account SET money = money + CASE id WHEN 1 THEN 1 ELSE -1 END";
                run(&mut client, change).unwrap();
                let text = "z".repeat(3000);
                run(
                    &mut client,
                    &format!("INSERT INTO ballast (t) VALUES ('{text}')"),
                )
                .unwrap();
                run(&mut client, "DELETE FROM ballast WHERE id % 3 = 0").unwrap();
                moves.fetch_add(1, Ordering::Relaxed);
            }
        });
        for _ in 0..2 {
            scope.spawn(|| {
                let _ends = Ends(&is_over);
                let mut client = connect(port, "x");
                while !is_over.load(Ordering::Relaxed) {
                    let sum = run(&mut client, "SELECT SUM(money) FROM account").unwrap();
                    assert_eq!(sum, ["2000"]);
                    run(&mut client, "SELECT COUNT(*), MAX(t) FROM ballast").unwrap();
                }
            });
        }
        let _ends = Ends(&is_over);
        let mut client = connect(port, "x");
        for i in 0..15 {
            let before = moves.load(Ordering::Relaxed);
            while moves.load(Ordering::Relaxed) < before + 5 {
                assert!(!is_over.load(Ordering::Relaxed), "another thread failed");
                thread::yield_now();
            }
            run(&mut client, "VACUUM").unwrap();
            let copy = directory.file(&format!("{i}"));
            run(&mut client, &format!("BACKUP TO '{copy}'")).unwrap();
            let mut copy = Database::open_read_only(&copy).unwrap();
            copy.check().unwrap();
            assert_eq!(query(&mut copy, "SELECT SUM(money) FROM account"), ["2000"]);
        }
    });
}
