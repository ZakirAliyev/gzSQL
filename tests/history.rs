//! AS OF and how long history is kept.

mod common;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread::sleep;
use std::time::Duration;

use gzsql::engine::{Collected, Database};
use gzsql::parser::{parse, parse_with};
use gzsql::users::Role;
use gzsql::value::{DataType, Value};

use common::{MemoryDisk, database, error, query, random, role};

/// The time on the clock, between what was saved before and what comes after.
fn now(db: &mut Database) -> String {
    sleep(Duration::from_micros(50));
    let time = query(db, "SELECT NOW()").remove(0);
    sleep(Duration::from_micros(50));
    time
}

#[test]
fn tables_are_shown_as_they_were() {
    let mut db = database(&[
        "KEEP HISTORY FOREVER",
        "CREATE TABLE t (id INT PRIMARY KEY, name TEXT)",
        "INSERT INTO t VALUES (1, 'a'), (2, 'b')",
        "CREATE VIEW v AS SELECT COUNT(*) AS n FROM t",
    ]);
    let first = now(&mut db);
    for sql in [
        "UPDATE t SET name = 'changed' WHERE id = 1",
        "DELETE FROM t WHERE id = 2",
        "ALTER TABLE t ADD extra INT DEFAULT 7",
        "ALTER TABLE t RENAME id TO number",
    ] {
        db.execute(sql).unwrap();
    }
    let second = now(&mut db);
    for sql in [
        "DROP VIEW v",
        "DROP TABLE t",
        "CREATE TABLE t (x BOOL)",
        "INSERT INTO t VALUES (true)",
    ] {
        db.execute(sql).unwrap();
    }
    let mut check = |sql: &str, wanted: &[&str]| {
        let sql = sql.replace("$1", &first).replace("$2", &second);
        assert_eq!(query(&mut db, &sql), wanted, "{sql}");
    };
    check("SELECT * FROM t", &["true"]);
    check("SELECT * FROM t AS OF '$1'", &["1 a", "2 b"]);
    check("SELECT * FROM t AS OF '$2'", &["1 changed 7"]);
    check(
        "SELECT * FROM t AS OF '$2' WHERE number = 1",
        &["1 changed 7"],
    );
    check("SELECT * FROM t AS OF NOW()", &["true"]);
    check("SELECT * FROM t AS OF DATE '9000-01-01'", &["true"]);
    check(
        "SELECT * FROM t AS OF DATE_ADD('second', 0, '$1')",
        &["1 a", "2 b"],
    );
    // The index of that time is used.
    check(
        "SELECT old.name FROM t AS OF '$1' old WHERE old.id = 2",
        &["b"],
    );
    check("SELECT MAX(id) FROM t AS OF '$1' AS old", &["2"]);
    check(
        "SELECT a.id, b.name FROM t AS OF '$1' a LEFT JOIN t AS OF '$2' b ON b.number = a.id
            ORDER BY a.id",
        &["1 changed", "2 NULL"],
    );
    // A view of that time reads the tables of that time.
    check("SELECT n FROM v AS OF '$1'", &["2"]);
    check("SELECT n FROM v AS OF '$2'", &["1"]);
    check(
        "SELECT a.n, b.n FROM v AS OF '$1' a JOIN v AS OF '$2' b ON a.n > b.n",
        &["2 1"],
    );
    // Inside other queries, and next to a name given by WITH.
    check(
        "SELECT id FROM t AS OF '$1' WHERE id NOT IN (SELECT number FROM t AS OF '$2')",
        &["2"],
    );
    check(
        "WITH t AS (SELECT 5 AS five) SELECT t.five, old.id FROM t JOIN t AS OF '$1' old
            ON old.id = 1",
        &["5 1"],
    );
    db.check().unwrap();

    // What was lost comes back.
    db.execute("CREATE TABLE again (id INT, name TEXT)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM t").unwrap();
    let back = format!("INSERT INTO again SELECT * FROM t AS OF '{first}'");
    db.execute(&back).unwrap();
    // What is not saved is no version yet.
    assert_eq!(query(&mut db, "SELECT * FROM t AS OF NOW()"), ["true"]);
    assert_eq!(query(&mut db, "SELECT * FROM t"), [""; 0]);
    db.execute("COMMIT").unwrap();
    assert_eq!(query(&mut db, "SELECT * FROM again"), ["1 a", "2 b"]);

    // A view may look back by itself.
    let view = format!("CREATE VIEW before AS SELECT name FROM t AS OF '{first}'");
    db.execute(&view).unwrap();
    assert_eq!(query(&mut db, "SELECT * FROM before"), ["a", "b"]);

    for (sql, wanted) in [
        (
            "SELECT * FROM t AS OF '2020-01-01'",
            "the history begins at 20",
        ),
        ("SELECT * FROM t AS OF 5", "needs a time, got INT"),
        ("SELECT * FROM t AS OF NULL", "needs a time, got NULL"),
        ("SELECT * FROM t AS OF x", "no column \"x\""),
        ("SELECT * FROM t AS OF 'x'", ""),
        ("SELECT * FROM t AS OF (SELECT NOW())", ""),
        ("SELECT * FROM never AS OF NOW()", "no table \"never\""),
        ("VACUUM", "cannot move the history"),
        ("KEEP HISTORY FOR 0 DAYS", "whole number above 0"),
        ("KEEP HISTORY FOR 2 MONTHS", "DAYS or WEEKS"),
        ("KEEP HISTORY FOR 9999999999999 DAYS", "FOREVER"),
        ("UPDATE t AS OF NOW() SET x = true", "syntax error"),
    ] {
        let message = error(&mut db, sql);
        assert!(message.contains(wanted), "{sql}: {message}");
    }
    db.execute("BEGIN").unwrap();
    assert!(error(&mut db, "KEEP NO HISTORY").contains("inside a transaction"));
}

#[test]
fn parameters_can_be_the_time() {
    let mut db = database(&["CREATE TABLE t (a INT)", "KEEP HISTORY FOR 1 DAY"]);
    let before = now(&mut db);
    db.execute("INSERT INTO t VALUES (1)").unwrap();
    let sql = "SELECT COUNT(*) FROM t AS OF $1";
    let described = db.describe(&parse(sql).unwrap().unwrap(), &[]).unwrap();
    assert_eq!(described.parameters, [Some(DataType::Timestamp)]);
    let time = Value::Text(before).cast(DataType::Timestamp, None).unwrap();
    let statement = parse_with(sql, Some(&[time])).unwrap().unwrap();
    let mut found = Collected::default();
    db.query(&statement, &mut found).unwrap();
    assert_eq!(found.rows, [[Value::Int(0)]]);
}

#[test]
fn history_is_kept_as_long_as_wanted() {
    let disk = MemoryDisk::default();
    let open = || Database::with_disk(Box::new(disk.clone()), 8).unwrap();
    let mut db = open();
    db.execute("CREATE TABLE t (a INT, s TEXT)").unwrap();
    let begin = now(&mut db);
    let show = |db: &mut Database| query(db, "SHOW HISTORY").remove(0);
    assert_eq!(show(&mut db), "nothing NULL 0 0");
    db.execute("INSERT INTO t VALUES (1, 'x')").unwrap();
    let message = error(&mut db, &format!("SELECT * FROM t AS OF '{begin}'"));
    assert!(message.contains("KEEP HISTORY FOR 7 DAYS"), "{message}");

    // What is there already is the first version.
    let begin = now(&mut db);
    db.execute("KEEP HISTORY FOR 48 HOURS").unwrap();
    drop(db);
    let mut db = open();
    assert!(show(&mut db).starts_with("2 days 20"));
    let long = "y".repeat(3000);
    for _ in 0..30 {
        db.execute("DELETE FROM t").unwrap();
        db.execute(&format!("INSERT INTO t VALUES (2, '{long}')"))
            .unwrap();
        db.check().unwrap();
    }
    let old = format!("SELECT s FROM t AS OF '{begin}'");
    assert_eq!(query(&mut db, &old), ["x"]);
    assert!(show(&mut db).contains(" 60 "));
    let (large, _) = db.check().unwrap();

    // A snapshot keeps what it can see, whatever happens meanwhile.
    let snapshot = db.snapshot();
    db.execute("KEEP HISTORY FOR 1 SECOND").unwrap();
    sleep(Duration::from_millis(1100));
    for _ in 0..5 {
        db.execute("UPDATE t SET a = a + 1").unwrap();
    }
    db.check().unwrap();
    assert!(show(&mut db).starts_with("1 second 20"));
    assert!(error(&mut db, &old).contains("the history begins at"));
    let mut found = Collected::default();
    let statement = parse(&old).unwrap().unwrap();
    snapshot
        .query(
            &Role::Owner,
            &statement,
            Arc::new(AtomicBool::new(false)),
            &mut found,
        )
        .unwrap();
    assert_eq!(found.rows, [[Value::Text("x".into())]]);
    drop(snapshot);

    // The space is used again, and VACUUM works without history.
    for _ in 0..30 {
        db.execute("UPDATE t SET a = a + 1").unwrap();
    }
    db.execute("KEEP NO HISTORY").unwrap();
    assert_eq!(show(&mut db), "nothing NULL 0 0");
    let (pages, free) = db.check().unwrap();
    assert!(
        pages < large * 3 && free > large / 2,
        "{large} {pages} {free}"
    );
    db.execute("VACUUM").unwrap();
    assert!(db.check().unwrap().0 < 15);
    assert_eq!(query(&mut db, "SELECT a FROM t"), ["37"]);
}

#[test]
fn rights_are_those_of_now() {
    let mut db = database(&[
        "KEEP HISTORY FOREVER",
        "CREATE USER root PASSWORD 'x' SUPERUSER",
        "CREATE USER ali PASSWORD 'x'",
        "CREATE TABLE open (a INT)",
        "CREATE VIEW part AS SELECT a FROM open",
        "INSERT INTO open VALUES (1)",
        "CREATE TABLE secret (a INT)",
        "INSERT INTO secret VALUES (42)",
        "GRANT SELECT ON secret TO ali",
    ]);
    let old = now(&mut db);
    for sql in [
        "REVOKE SELECT ON secret FROM ali",
        "DROP TABLE secret",
        // This must not get the number of the one before.
        "CREATE TABLE harmless (a INT)",
        "GRANT SELECT ON harmless TO ali",
        "GRANT SELECT ON part TO ali",
        "DELETE FROM open",
    ] {
        db.execute(sql).unwrap();
    }
    let ali = role(&db, "ali");
    db.set_role(ali);
    for table in ["secret", "open"] {
        let message = error(&mut db, &format!("SELECT * FROM {table} AS OF '{old}'"));
        assert!(message.contains("has no right"), "{message}");
    }
    let part = format!("SELECT * FROM part AS OF '{old}'");
    assert_eq!(query(&mut db, &part), ["1"]);
    for sql in ["SHOW HISTORY", "KEEP NO HISTORY"] {
        assert!(error(&mut db, sql).contains("SUPERUSER"));
    }
    db.set_role(Role::Owner);
    let secret = format!("SELECT * FROM secret AS OF '{old}'");
    assert_eq!(query(&mut db, &secret), ["42"]);
}

/// Every version must stay as it was seen, whatever comes later.
#[test]
fn old_versions_never_change() {
    for seed in 1..=8 {
        let mut random = random(seed * 7919);
        let disk = MemoryDisk::default();
        let open = || Database::with_disk(Box::new(disk.clone()), 8).unwrap();
        let mut db = open();
        db.execute("CREATE TABLE t (id SERIAL PRIMARY KEY, n INT, s TEXT)")
            .unwrap();
        db.execute("KEEP HISTORY FOREVER").unwrap();
        let mut seen: Vec<(String, Vec<String>)> = Vec::new();
        for step in 0..120 {
            let count = random(4);
            if count > 1 {
                db.execute("BEGIN").unwrap();
            }
            for _ in 0..count.max(1) {
                let n = random(30);
                let sql = match random(8) {
                    0 => format!("DELETE FROM t WHERE n = {n}"),
                    1 => format!("UPDATE t SET n = n + 1 WHERE n < {n}"),
                    2 => format!("CREATE INDEX i{step}_{n} ON t (n, s)"),
                    3 => format!("UPDATE t SET s = s || 'z' WHERE id % 7 = {}", n % 7),
                    _ => {
                        let text = "x".repeat(random(1500) as usize);
                        format!("INSERT INTO t (n, s) VALUES ({n}, '{text}'), ({n}, 'a')")
                    }
                };
                // Such as the same index twice.
                let _ = db.execute(&sql);
            }
            if count > 1 {
                let end = ["COMMIT", "ROLLBACK"][usize::from(random(4) == 0)];
                db.execute(end).unwrap();
            }
            if random(10) == 0 {
                drop(db);
                db = open();
            }
            let time = now(&mut db);
            let rows = query(&mut db, "SELECT id, n, s FROM t ORDER BY id");
            seen.push((time, rows));
        }
        db.check().unwrap();
        for (time, rows) in &seen {
            let sql = format!("SELECT id, n, s FROM t AS OF '{time}' ORDER BY id");
            assert!(query(&mut db, &sql) == *rows, "seed {seed}: {time}");
            // By an index, if there was one.
            let sql = format!("SELECT COUNT(*) FROM t AS OF '{time}' WHERE n = 5");
            let count = rows.iter().filter(|row| row.split(' ').nth(1) == Some("5"));
            assert_eq!(query(&mut db, &sql), [count.count().to_string()]);
        }
        // A backup has only the newest version, but goes on in the same way.
        let path = std::env::temp_dir().join(format!("gzsql-h-{}-{seed}", std::process::id()));
        db.execute(&format!("BACKUP TO '{}'", path.display()))
            .unwrap();
        let mut copy = Database::open(&path).unwrap();
        copy.check().unwrap();
        assert!(query(&mut copy, "SHOW HISTORY")[0].starts_with("everything 20"));
        drop(copy);
        std::fs::remove_file(path).unwrap();
        db.execute("KEEP NO HISTORY").unwrap();
        db.check().unwrap();
    }
}
