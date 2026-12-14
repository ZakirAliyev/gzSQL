//! Changing tables, unique columns, defaults and automatic numbers.

mod common;

use std::io;

use gzsql::disk::Disk;
use gzsql::engine::{Database, Output};
use gzsql::error::Error;
use gzsql::value::Value;

use common::MemoryDisk;

fn database(statements: &[&str]) -> Database {
    let mut db = Database::with_disk(Box::new(MemoryDisk::default()), 1000).unwrap();
    run(&mut db, statements);
    db
}

fn run(db: &mut Database, statements: &[&str]) {
    for sql in statements {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db.check().unwrap();
}

/// The result as text, one item per row.
fn query(db: &mut Database, sql: &str) -> Vec<String> {
    match db.execute(sql) {
        Ok(Output::Rows { rows, .. }) => rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn not_unique(db: &mut Database, sql: &str) {
    let result = db.execute(sql);
    assert!(
        matches!(result, Err(Error::NotUnique(_))),
        "{sql}: {result:?}"
    );
    db.check().unwrap();
}

fn refused(db: &mut Database, sql: &str) {
    let result = db.execute(sql);
    assert!(matches!(result, Err(Error::Query(_))), "{sql}: {result:?}");
    db.check().unwrap();
}

#[test]
fn unique_columns_refuse_a_second_row() {
    let mut db = database(&[
        "CREATE TABLE t (id INT PRIMARY KEY, mail TEXT UNIQUE, n FLOAT UNIQUE)",
        "INSERT INTO t VALUES (1, 'a', 0.0), (2, NULL, NULL), (3, NULL, NULL)",
    ]);
    not_unique(&mut db, "INSERT INTO t VALUES (1, 'b', 1)");
    not_unique(&mut db, "INSERT INTO t VALUES (4, 'a', 1)");
    not_unique(&mut db, "INSERT INTO t VALUES (4, 'b', -0.0)");
    not_unique(&mut db, "INSERT INTO t VALUES (4, 'b', 1), (4, 'c', 2)");
    not_unique(&mut db, "UPDATE t SET mail = 'a' WHERE id = 2");
    not_unique(&mut db, "UPDATE t SET mail = 'x'");
    let null_id = db.execute("INSERT INTO t (mail) VALUES ('b')");
    assert!(matches!(null_id, Err(Error::IsNull(_))), "{null_id:?}");
    let null_id = db.execute("UPDATE t SET id = NULL");
    assert!(matches!(null_id, Err(Error::IsNull(_))), "{null_id:?}");
    assert_eq!(
        query(&mut db, "SELECT * FROM t"),
        ["1 a 0.0", "2 NULL NULL", "3 NULL NULL"]
    );

    // Only the end of the statement counts.
    run(
        &mut db,
        &["UPDATE t SET id = id + 1", "UPDATE t SET id = 5 - id"],
    );
    assert_eq!(query(&mut db, "SELECT id FROM t"), ["3", "2", "1"]);
    // A deleted value is free again, also in the same transaction.
    run(
        &mut db,
        &[
            "BEGIN",
            "DELETE FROM t WHERE id = 3",
            "INSERT INTO t VALUES (3, 'a', 0)",
            "COMMIT",
        ],
    );
}

/// Only the first 256 bytes of a text are in its index key.
#[test]
fn long_texts_are_compared_to_their_end() {
    let long = "ə".repeat(400);
    let mut db = database(&["CREATE TABLE t (n INT, s TEXT UNIQUE)"]);
    let insert = |n: i32, end: &str| format!("INSERT INTO t VALUES ({n}, '{long}{end}')");
    run(&mut db, &[&insert(1, "a"), &insert(2, "b")]);
    not_unique(&mut db, &insert(3, "a"));
    let update = |end: &str| format!("UPDATE t SET s = '{long}{end}' WHERE n = 2");
    not_unique(&mut db, &update("a"));
    run(&mut db, &[&update("c"), &insert(3, "b")]);
    let found = query(&mut db, &format!("SELECT n FROM t WHERE s LIKE '{long}%'"));
    assert_eq!(found, ["1", "2", "3"]);
}

#[test]
fn unique_indexes_check_existing_rows() {
    let mut db = database(&[
        "CREATE TABLE t (a INT, b INT)",
        "INSERT INTO t VALUES (1, 1), (2, 1), (NULL, 2), (NULL, 3)",
        "CREATE UNIQUE INDEX i ON t (a)",
    ]);
    not_unique(&mut db, "CREATE UNIQUE INDEX j ON t (b)");
    not_unique(&mut db, "INSERT INTO t VALUES (2, 9)");
    run(&mut db, &["DROP INDEX i", "INSERT INTO t VALUES (2, 9)"]);
    refused(&mut db, "DROP INDEX i");
}

#[test]
fn defaults_fill_what_is_not_given() {
    let mut db = database(&[
        "CREATE TABLE t (a INT DEFAULT -2 * 3 NOT NULL, b TEXT DEFAULT 'it''s', c FLOAT DEFAULT 1, d BOOL)",
        "INSERT INTO t (d) VALUES (true)",
        "INSERT INTO t VALUES (DEFAULT, NULL, DEFAULT, DEFAULT), (1, 'x', 2, false)",
    ]);
    assert_eq!(
        query(&mut db, "SELECT * FROM t"),
        ["-6 it's 1.0 true", "-6 NULL 1.0 NULL", "1 x 2.0 false"]
    );
    for sql in [
        "CREATE TABLE u (a INT DEFAULT 'x')",
        "CREATE TABLE u (a INT DEFAULT b)",
        "CREATE TABLE u (a INT DEFAULT 1 / 0)",
        "CREATE TABLE u (a SERIAL, b SERIAL)",
        "CREATE TABLE u (a INT PRIMARY KEY, b INT PRIMARY KEY)",
    ] {
        refused(&mut db, sql);
    }
}

#[test]
fn serial_columns_count_up() {
    let mut db = database(&["CREATE TABLE t (id SERIAL PRIMARY KEY, s TEXT)"]);
    let add = "INSERT INTO t (s) VALUES ('a'), ('b') RETURNING id";
    assert_eq!(query(&mut db, add), ["1", "2"]);
    // Numbers given by hand are skipped later.
    let by_hand = "INSERT INTO t VALUES (10, 'c'), (DEFAULT, 'd'), (-5, 'e') RETURNING *";
    assert_eq!(query(&mut db, by_hand), ["10 c", "11 d", "-5 e"]);
    run(&mut db, &["UPDATE t SET id = 20 WHERE id = 2"]);
    assert_eq!(query(&mut db, add), ["21", "22"]);
    // A deleted number is not given again.
    run(&mut db, &["DELETE FROM t WHERE id = 22"]);
    let named = "INSERT INTO t (s) VALUES ('f') RETURNING id * 2 AS twice, s";
    assert_eq!(query(&mut db, named), ["46 f"]);

    not_unique(
        &mut db,
        "INSERT INTO t VALUES (DEFAULT, 'x'), (1, 'y') RETURNING id",
    );
    refused(&mut db, "INSERT INTO t (s) VALUES ('x') RETURNING COUNT(*)");
    refused(&mut db, "INSERT INTO t (s) VALUES ('x') RETURNING missing");
    assert_eq!(query(&mut db, add), ["24", "25"]); // failures used no numbers
    run(
        &mut db,
        &["INSERT INTO t VALUES (9223372036854775807, 'last')"],
    );
    refused(&mut db, add);
}

#[test]
fn tables_can_be_changed() {
    let mut db = database(&[
        "CREATE TABLE t (a INT, b TEXT, c INT)",
        "CREATE INDEX i_a ON t (a)",
        "CREATE INDEX i_c ON t (c)",
        "INSERT INTO t VALUES (1, 'x', 10), (2, 'y', 20)",
        "ALTER TABLE t ADD COLUMN id SERIAL PRIMARY KEY",
        "ALTER TABLE t ADD d FLOAT NOT NULL DEFAULT 5",
        "ALTER TABLE t DROP COLUMN a", // takes its index with it
        "ALTER TABLE t RENAME COLUMN b TO name",
        "ALTER TABLE t RENAME TO people",
        "INSERT INTO people (name, c) VALUES ('z', 20)",
    ]);
    let all = "SELECT * FROM people";
    let rows = ["x 10 1 5.0", "y 20 2 5.0", "z 20 3 5.0"];
    assert_eq!(query(&mut db, all), rows);
    let by_index = "SELECT name FROM people WHERE c = 20";
    assert_eq!(query(&mut db, by_index), ["y", "z"]);
    let names: Vec<_> = db.tables()["people"]
        .indexes
        .iter()
        .map(|i| &i.name)
        .collect();
    assert_eq!(names, ["i_c", "t_pkey"]);

    for sql in [
        "SELECT * FROM t",
        "ALTER TABLE t ADD x INT",
        "ALTER TABLE people ADD c INT",
        "ALTER TABLE people ADD x INT PRIMARY KEY",
        "ALTER TABLE people ADD x SERIAL",
        "ALTER TABLE people DROP x",
        "ALTER TABLE people RENAME x TO y",
        "ALTER TABLE people RENAME c TO name",
        "ALTER TABLE people RENAME TO people",
        "DROP INDEX t_pkey",
        "DROP TABLE t",
    ] {
        refused(&mut db, sql);
    }
    let no_value = db.execute("ALTER TABLE people ADD x INT NOT NULL");
    assert!(matches!(no_value, Err(Error::IsNull(_))));
    not_unique(&mut db, "ALTER TABLE people ADD x INT UNIQUE DEFAULT 1");
    assert_eq!(query(&mut db, all), rows);

    run(
        &mut db,
        &["ALTER TABLE people DROP id", "ALTER TABLE people DROP c"],
    );
    run(
        &mut db,
        &[
            "ALTER TABLE people DROP d",
            "ALTER TABLE people ADD no SERIAL",
        ],
    );
    assert_eq!(query(&mut db, all), ["x 1", "y 2", "z 3"]);
    run(&mut db, &["ALTER TABLE people DROP no"]);
    refused(&mut db, "ALTER TABLE people DROP name");
}

#[test]
fn tables_can_be_dropped() {
    let mut db = database(&["CREATE TABLE t (a INT UNIQUE)", "INSERT INTO t VALUES (1)"]);
    run(
        &mut db,
        &[
            "BEGIN",
            "DROP TABLE t",
            "CREATE TABLE t (b TEXT)",
            "ROLLBACK",
        ],
    );
    assert_eq!(query(&mut db, "SELECT a FROM t"), ["1"]);
    run(&mut db, &["DROP TABLE t"]);
    refused(&mut db, "SELECT a FROM t");
    let skipped = |db: &mut Database, sql: &str| {
        assert!(matches!(db.execute(sql), Ok(Output::Skipped(_))), "{sql}");
    };
    skipped(&mut db, "DROP TABLE IF EXISTS t");
    skipped(&mut db, "DROP INDEX IF EXISTS t_a_key");
    run(
        &mut db,
        &[
            "CREATE TABLE IF NOT EXISTS t (a INT)",
            "CREATE INDEX IF NOT EXISTS i ON t (a)",
        ],
    );
    skipped(&mut db, "CREATE TABLE IF NOT EXISTS t (b INT)");
    skipped(&mut db, "CREATE INDEX IF NOT EXISTS i ON t (missing)");
    run(&mut db, &["DROP TABLE IF EXISTS t"]);
    // Nothing at all is left, and nothing changed since BEGIN.
    run(
        &mut db,
        &["BEGIN", "CREATE TABLE x (a INT)", "DROP TABLE x", "COMMIT"],
    );
    assert!(db.tables().is_empty());
    run(
        &mut db,
        &["CREATE TABLE x (a INT)", "INSERT INTO x VALUES (7)"],
    );
    assert_eq!(query(&mut db, "SELECT a FROM x"), ["7"]);
}

/// Names of automatic indexes must not collide.
#[test]
fn automatic_index_names_are_free() {
    let mut db = database(&[
        "CREATE TABLE a (b_c INT UNIQUE)",
        "CREATE TABLE a_b (c INT UNIQUE)",
        "CREATE TABLE t (a INT PRIMARY KEY)",
        "ALTER TABLE t RENAME TO old",
        "CREATE TABLE t (a INT PRIMARY KEY)",
    ]);
    let mut names: Vec<String> = Vec::new();
    for table in db.tables().values() {
        names.extend(table.indexes.iter().map(|i| i.name.clone()));
    }
    names.sort();
    assert_eq!(names, ["a_b_c_key", "a_b_c_key1", "t_pkey", "t_pkey1"]);
    run(&mut db, &["DROP INDEX a_b_c_key1"]);
}

/// Dropped and rewritten tables must give their pages back.
#[test]
fn space_of_dropped_tables_is_used_again() {
    let disk = std::rc::Rc::new(std::cell::RefCell::new(MemoryDisk::default()));
    struct Shared(std::rc::Rc<std::cell::RefCell<MemoryDisk>>);
    impl Disk for Shared {
        fn len(&self) -> io::Result<u64> {
            self.0.borrow().len()
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.0.borrow_mut().read_at(offset, buf)
        }
        fn write_at(&mut self, offset: u64, data: &[u8]) -> io::Result<()> {
            self.0.borrow_mut().write_at(offset, data)
        }
        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut db = Database::with_disk(Box::new(Shared(disk.clone())), 50).unwrap();
    let large = "x".repeat(20_000);
    let rows: Vec<String> = (0..500).map(|i| format!("({i}, 'text {i}')")).collect();
    let insert = format!("INSERT INTO t VALUES {}, (-1, '{large}')", rows.join(","));
    let mut sizes = Vec::new();
    for _ in 0..12 {
        run(
            &mut db,
            &[
                "CREATE TABLE t (a INT PRIMARY KEY, b TEXT UNIQUE)",
                &insert,
                "ALTER TABLE t ADD c INT DEFAULT 1",
                "ALTER TABLE t DROP b",
                "DROP TABLE t",
            ],
        );
        sizes.push(disk.borrow().0.len());
    }
    assert!(sizes[11] <= sizes[2], "{sizes:?}");
}

/// A database made by version 0.6, which knew no defaults and unique indexes.
#[test]
fn opens_files_of_version_0_6() {
    let bytes = include_bytes!("files/version-0.6.gzsql");
    let mut db = Database::with_disk(Box::new(MemoryDisk(bytes.to_vec())), 100).unwrap();
    db.check().unwrap();
    let all = "SELECT * FROM users";
    let rows = ["1 Aysel 9.5 true", "2 Murad NULL false", "2 Leyla 7.0 NULL"];
    assert_eq!(query(&mut db, all), rows);
    assert_eq!(
        query(&mut db, "SELECT name FROM users WHERE id = 1"),
        ["Aysel"]
    );
    run(
        &mut db,
        &[
            "INSERT INTO empty VALUES (1)",
            "ALTER TABLE users ADD no SERIAL PRIMARY KEY",
        ],
    );
    assert_eq!(query(&mut db, "SELECT no FROM users"), ["1", "2", "3"]);
}

/// Version 0.7 knew no NOW() and no DECIMAL(10, 2).
#[test]
fn opens_files_of_version_0_7() {
    let bytes = include_bytes!("files/version-0.7.gzsql");
    let mut db = Database::with_disk(Box::new(MemoryDisk(bytes.to_vec())), 100).unwrap();
    db.check().unwrap();
    run(
        &mut db,
        &[
            "INSERT INTO t (s) VALUES ('b')",
            "ALTER TABLE t ADD d DATE DEFAULT NOW()",
        ],
    );
    let rows = query(&mut db, "SELECT id, s, f FROM t WHERE d = CURRENT_DATE");
    assert_eq!(rows, ["1 a 1.5", "2 x 1.5", "3 b 1.5"]);
    not_unique(&mut db, "INSERT INTO t (s) VALUES ('x')");
}

/// Random changes of a table with unique columns, compared with a list.
#[test]
fn random_changes_keep_columns_unique() {
    let mut seed = 4711_u64;
    let mut random = move |limit: i64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as i64
    };
    let mut db = database(&["CREATE TABLE t (a INT PRIMARY KEY, b INT UNIQUE)"]);
    type Row = (i64, Option<i64>);
    let mut rows: Vec<Row> = Vec::new();
    let (mut worked, mut failed) = (0, 0);
    for step in 0..3000 {
        let mut new = rows.clone();
        let (x, y) = (random(40), random(40));
        let sql = match random(5) {
            0..2 => {
                let b = (random(5) > 0).then_some(y);
                new.push((x, b));
                let b = b.map_or("NULL".into(), |b| b.to_string());
                format!("INSERT INTO t VALUES ({x}, {b})")
            }
            2 => {
                let step = random(5) - 2;
                new.iter_mut()
                    .filter(|r| r.0 >= x)
                    .for_each(|r| r.0 += step);
                format!("UPDATE t SET a = a + {step} WHERE a >= {x}")
            }
            3 => {
                new.iter_mut()
                    .filter(|r| r.0 < x)
                    .for_each(|r| r.1 = r.1.map(|b| y - b));
                format!("UPDATE t SET b = {y} - b WHERE a < {x}")
            }
            _ => {
                new.retain(|r| r.0 != x && r.1 != Some(y));
                format!("DELETE FROM t WHERE a = {x} OR b = {y}")
            }
        };
        let mut a: Vec<i64> = new.iter().map(|r| r.0).collect();
        let mut b: Vec<i64> = new.iter().filter_map(|r| r.1).collect();
        let before = a.len() + b.len();
        for list in [&mut a, &mut b] {
            list.sort_unstable();
            list.dedup();
        }
        let fits = a.len() + b.len() == before;
        match db.execute(&sql) {
            Ok(_) if fits => {
                rows = new;
                worked += 1;
            }
            Err(Error::NotUnique(_)) if !fits => failed += 1,
            other => panic!("step {step} {sql}: {other:?}, {rows:?}"),
        }
        let found = query(&mut db, "SELECT a, b FROM t");
        let show = |b: Option<i64>| b.map_or("NULL".into(), |b| b.to_string());
        let wanted: Vec<String> = rows
            .iter()
            .map(|(a, b)| format!("{a} {}", show(*b)))
            .collect();
        assert_eq!(found, wanted, "step {step} {sql}");
        db.check().unwrap();
    }
    assert!(worked > 500 && failed > 500, "{worked} {failed}");
}
