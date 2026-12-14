use std::fs;
use std::path::PathBuf;

use gzsql::engine::{Database, Output};
use gzsql::error::Error;
use gzsql::value::Value;

/// A database path that is removed when the test ends.
struct TempDb(PathBuf);

impl TempDb {
    fn new(test: &str) -> TempDb {
        let file = format!("gzsql-{}-{test}.db", std::process::id());
        let path = std::env::temp_dir().join(file);
        let _ = fs::remove_file(&path);
        TempDb(path)
    }

    fn open(&self) -> Database {
        Database::open(&self.0).unwrap()
    }

    /// Three people: Aysel 30, Murad 25, Leyla with no age.
    fn with_people(&self) -> Database {
        let mut db = self.open();
        db.execute("CREATE TABLE people (id INT NOT NULL, name TEXT, age INT, score FLOAT)")
            .unwrap();
        db.execute(
            "INSERT INTO people VALUES (1, 'Aysel', 30, 9.5), (2, 'Murad', 25, 7), (3, 'Leyla', NULL, NULL)",
        )
        .unwrap();
        db
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn ids(db: &mut Database, condition: &str) -> Vec<i64> {
    let sql = format!("SELECT id FROM people WHERE {condition}");
    match db.execute(&sql).unwrap() {
        Output::Rows { rows, .. } => rows
            .iter()
            .map(|row| match row[0] {
                Value::Int(n) => n,
                ref other => panic!("{other:?}"),
            })
            .collect(),
        other => panic!("{other:?}"),
    }
}

#[test]
fn filters_rows() {
    let temp = TempDb::new("filters");
    let mut db = temp.with_people();
    assert_eq!(ids(&mut db, "age > 25"), [1]);
    assert_eq!(ids(&mut db, "age >= 25 AND name <> 'Aysel'"), [2]);
    assert_eq!(ids(&mut db, "name = 'Leyla' OR score = 7"), [2, 3]);
    assert_eq!(ids(&mut db, "age < 29.5"), [2]);
}

#[test]
fn null_is_unknown_not_false() {
    let temp = TempDb::new("null");
    let mut db = temp.with_people();
    assert_eq!(ids(&mut db, "age = NULL"), []);
    assert_eq!(ids(&mut db, "NOT age = 30"), [2]);
    assert_eq!(ids(&mut db, "age IS NULL"), [3]);
    assert_eq!(ids(&mut db, "age IS NOT NULL"), [1, 2]);
    assert_eq!(ids(&mut db, "age = 30 OR id = 3"), [1, 3]);
}

#[test]
fn inserts_by_column_name() {
    let temp = TempDb::new("columns");
    let mut db = temp.with_people();
    db.execute("INSERT INTO people (name, id) VALUES ('Orxan', 4)")
        .unwrap();
    assert_eq!(
        db.execute("SELECT name, age, id FROM people WHERE id = 4")
            .unwrap(),
        Output::Rows {
            columns: vec!["name".into(), "age".into(), "id".into()],
            rows: vec![vec![
                Value::Text("Orxan".into()),
                Value::Null,
                Value::Int(4)
            ]],
        }
    );
}

#[test]
fn rejects_invalid_statements() {
    let temp = TempDb::new("invalid");
    let mut db = temp.with_people();
    for sql in [
        "CREATE TABLE people (id INT)",
        "CREATE TABLE t (a INT, A TEXT)",
        "SELECT * FROM missing",
        "SELECT missing FROM people",
        "SELECT * FROM people WHERE name > 5",
        "SELECT * FROM people WHERE age",
        "INSERT INTO people VALUES (4)",
        "INSERT INTO people VALUES ('4', 'Orxan', 20, 1.0)",
        "INSERT INTO people (name) VALUES ('no id')",
        "INSERT INTO people (id, id) VALUES (4, 5)",
        "UPDATE people SET id = NULL",
        "UPDATE people SET name = 5 WHERE id = 99",
        "UPDATE people SET age = 1.5",
        "UPDATE people SET age = 1, age = 2",
        "UPDATE people SET missing = 1",
        "UPDATE missing SET a = 1",
        "DELETE FROM people WHERE age",
        "SELECT * FROM people JOIN people ON true",
        "SELECT id FROM people a JOIN people b ON true",
        "SELECT people.id FROM people a",
        "SELECT * FROM people a JOIN people b ON c.id = 1 JOIN people c ON true",
        "SELECT * FROM people a JOIN people b ON a.id",
        "SELECT * FROM people ORDER BY missing",
        "SELECT * FROM people ORDER BY 1",
    ] {
        assert!(matches!(db.execute(sql), Err(Error::Query(_))), "{sql}");
    }
}

fn run_all(db: &mut Database, statements: &[&str]) {
    for sql in statements {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

#[test]
fn updates_rows() {
    let temp = TempDb::new("update");
    let mut db = temp.with_people();
    let updated = |n| Output::Updated(n);
    let run = |db: &mut Database, sql: &str| db.execute(sql).unwrap();
    assert_eq!(
        run(&mut db, "UPDATE people SET age = age + 1 WHERE id <= 2"),
        updated(2)
    );
    assert_eq!(ids(&mut db, "age = 31"), [1]);
    assert_eq!(ids(&mut db, "age = 26"), [2]);
    // Every new value is worked out from the old row.
    run(&mut db, "UPDATE people SET id = age, age = id WHERE id = 1");
    assert_eq!(ids(&mut db, "age = 1"), [31]);
    // NULL + 1 stays NULL, and an INT fits a FLOAT column.
    assert_eq!(
        run(&mut db, "UPDATE people SET age = age + 1, score = 3"),
        updated(3)
    );
    assert_eq!(ids(&mut db, "age IS NULL AND score = 3.0"), [3]);
    assert_eq!(
        run(&mut db, "UPDATE people SET id = 0 WHERE id = 99"),
        updated(0)
    );
}

#[test]
fn an_update_changes_each_row_once() {
    let temp = TempDb::new("update-once");
    let mut db = temp.with_people();
    // Each change moves the row forward in the index that finds the rows.
    db.execute("CREATE INDEX i ON people (id)").unwrap();
    db.execute("UPDATE people SET id = id + 1 WHERE id >= 1")
        .unwrap();
    assert_eq!(ids(&mut db, "id >= 0"), [2, 3, 4]);
}

#[test]
fn deletes_rows() {
    let temp = TempDb::new("delete");
    let mut db = temp.with_people();
    let deleted = db.execute("DELETE FROM people WHERE age > 26").unwrap();
    assert_eq!(deleted, Output::Deleted(1));
    assert_eq!(ids(&mut db, "id > 0"), [2, 3]);
    assert_eq!(
        db.execute("DELETE FROM people").unwrap(),
        Output::Deleted(2)
    );
    db.execute("INSERT INTO people (id) VALUES (9)").unwrap();
    drop(db);
    assert_eq!(ids(&mut temp.open(), "id > 0"), [9]);
}

#[test]
fn calculates() {
    let temp = TempDb::new("math");
    let mut db = temp.with_people();
    assert_eq!(ids(&mut db, "id = 1 + 2 * 3 - 8 / 2"), [3]);
    assert_eq!(ids(&mut db, "7 / 2 = 3 AND 7 / 2.0 = 3.5 AND id = 1"), [1]);
    assert_eq!(ids(&mut db, "age - 5 > 20"), [1]);
    assert_eq!(ids(&mut db, "id = 3 AND age / 0 = 1"), [] as [i64; 0]);
    for condition in [
        "id / 0 = 1",
        "id / 0.0 = 1",
        "id + 9223372036854775807 > 0",
        "score * 1e308 * 10 > 0",
        "name + 1 = 2",
    ] {
        let sql = format!("SELECT * FROM people WHERE {condition}");
        assert!(matches!(db.execute(&sql), Err(Error::Query(_))), "{sql}");
    }
}

#[test]
fn commit_keeps_and_rollback_undoes() {
    let temp = TempDb::new("transaction");
    let mut db = temp.with_people();
    run_all(
        &mut db,
        &[
            "BEGIN",
            "DELETE FROM people WHERE id = 1",
            "CREATE TABLE extra (a INT)",
            "CREATE INDEX i ON people (age)",
        ],
    );
    assert_eq!(ids(&mut db, "id > 0"), [2, 3]); // visible inside
    db.execute("ROLLBACK").unwrap();
    assert_eq!(ids(&mut db, "id > 0"), [1, 2, 3]);
    assert_eq!(db.tables().len(), 1);
    assert!(db.tables()["people"].indexes.is_empty());

    run_all(
        &mut db,
        &[
            "BEGIN",
            "UPDATE people SET id = id + 10",
            "DELETE FROM people WHERE id = 11",
            "COMMIT",
        ],
    );
    run_all(&mut db, &["BEGIN", "DELETE FROM people"]);
    drop(db); // closed without COMMIT
    assert_eq!(ids(&mut temp.open(), "id > 0"), [12, 13]);
}

#[test]
fn a_failed_statement_does_not_spoil_its_transaction() {
    let temp = TempDb::new("statement");
    let mut db = temp.with_people();
    run_all(
        &mut db,
        &["BEGIN", "UPDATE people SET age = 40 WHERE id = 1"],
    );
    // Changes rows 1 and 2, then fails on row 3, whose age is NULL.
    db.execute("UPDATE people SET id = age").unwrap_err();
    db.execute("SELEC").unwrap_err();
    assert_eq!(ids(&mut db, "id > 0"), [1, 2, 3]);
    db.execute("COMMIT").unwrap();
    drop(db);
    assert_eq!(ids(&mut temp.open(), "age = 40"), [1]);
}

#[test]
fn transactions_must_be_paired() {
    let temp = TempDb::new("paired");
    let mut db = temp.with_people();
    db.execute("COMMIT").unwrap_err();
    db.execute("ROLLBACK").unwrap_err();
    run_all(&mut db, &["BEGIN", "COMMIT", "BEGIN"]);
    db.execute("BEGIN").unwrap_err();
    assert!(db.in_transaction());
}

#[test]
fn space_of_deleted_rows_is_used_again() {
    let temp = TempDb::new("space");
    let mut db = temp.open();
    run_all(
        &mut db,
        &["CREATE TABLE t (n INT, s TEXT)", "CREATE INDEX i ON t (n)"],
    );
    let rows: Vec<String> = (0..2000)
        .map(|i| format!("({i}, 'some text {i}')"))
        .collect();
    let insert = format!("INSERT INTO t VALUES {}", rows.join(","));
    let mut sizes = Vec::new();
    for _ in 0..20 {
        run_all(
            &mut db,
            &[&insert, "UPDATE t SET n = n + 1", "DELETE FROM t"],
        );
        sizes.push(fs::metadata(&temp.0).unwrap().len());
    }
    assert!(sizes[19] <= sizes[2], "{sizes:?}");
}

/// Runs random statements on the database and on a plain list, and compares.
#[test]
fn random_statements_match_a_simple_model() {
    let temp = TempDb::new("random");
    let mut db = temp.open();
    run_all(
        &mut db,
        &[
            "CREATE TABLE t (a INT, b INT)",
            "CREATE INDEX i_a ON t (a)",
            "CREATE INDEX i_b ON t (b)",
        ],
    );
    let mut seed = 99_u64;
    let mut random = move |limit: i64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as i64
    };
    let mut rows: Vec<(i64, i64)> = Vec::new();
    let mut before_begin = None;

    for step in 0..2000 {
        let (x, y) = (random(50), random(50));
        let sql = match random(12) {
            0..5 => {
                let new: Vec<(i64, i64)> = (0..=x).map(|i| (random(50), i)).collect();
                let text: Vec<String> = new.iter().map(|(a, b)| format!("({a}, {b})")).collect();
                rows.extend(new);
                format!("INSERT INTO t VALUES {}", text.join(","))
            }
            5 => {
                let hit = rows.iter_mut().filter(|(a, b)| *a == x && *b > y);
                hit.for_each(|row| *row = (row.1, row.0 + 1));
                format!("UPDATE t SET a = b, b = a + 1 WHERE a = {x} AND b > {y}")
            }
            6..8 => {
                rows.retain(|(a, _)| !(x..x + 12).contains(a));
                format!("DELETE FROM t WHERE a >= {x} AND a < {}", x + 12)
            }
            8 => {
                rows.retain(|(_, b)| *b != y);
                format!("DELETE FROM t WHERE b = {y}")
            }
            9 => {
                // Fails on rows with b = y, usually after changing others.
                let sql = format!("UPDATE t SET a = 1 / (b - {y}), b = 0");
                let fails = rows.iter().any(|(_, b)| *b == y);
                assert_eq!(db.execute(&sql).is_err(), fails);
                if !fails {
                    rows.iter_mut().for_each(|row| *row = (1 / (row.1 - y), 0));
                }
                continue;
            }
            _ if before_begin.is_none() => {
                before_begin = Some(rows.clone());
                "BEGIN".into()
            }
            _ if x < 25 => {
                rows = before_begin.take().unwrap();
                "ROLLBACK".into()
            }
            _ => {
                before_begin = None;
                "COMMIT".into()
            }
        };
        db.execute(&sql)
            .unwrap_or_else(|e| panic!("{step} {sql}: {e}"));

        if step % 500 == 499 && before_begin.is_none() {
            drop(db);
            db = temp.open();
            db.check().unwrap();
        }
        // By index a, by index b, and "+ 0" for a full scan without an index.
        for condition in [
            format!("a = {x}"),
            format!("b < {y}"),
            format!("a + 0 >= {x}"),
        ] {
            let keep = |(a, b): &&(i64, i64)| match condition.as_bytes()[..3] {
                [b'a', _, b'='] => *a == x,
                [b'b', ..] => *b < y,
                _ => *a >= x,
            };
            let wanted = rows.iter().filter(keep);
            let wanted: Vec<_> = wanted
                .map(|(a, b)| vec![Value::Int(*a), Value::Int(*b)])
                .collect();
            let found = db
                .execute(&format!("SELECT * FROM t WHERE {condition}"))
                .unwrap();
            let Output::Rows { rows: found, .. } = found else {
                panic!()
            };
            assert!(found == wanted, "step {step}: {sql}; then {condition}");
        }
    }
}

#[test]
fn failed_insert_saves_no_rows() {
    let temp = TempDb::new("atomic");
    let mut db = temp.with_people();
    db.execute("INSERT INTO people (id) VALUES (4), (NULL)")
        .unwrap_err();
    assert_eq!(ids(&mut db, "id >= 4"), []);
    drop(db);
    assert_eq!(ids(&mut temp.open(), "id >= 4"), []);
}

#[test]
fn data_survives_reopening() {
    let temp = TempDb::new("reopen");
    drop(temp.with_people());
    let mut db = temp.open();
    assert_eq!(ids(&mut db, "id > 0"), [1, 2, 3]);
    db.execute("INSERT INTO people (id) VALUES (4)").unwrap();
    drop(db);
    assert_eq!(ids(&mut temp.open(), "id > 0"), [1, 2, 3, 4]);
}

#[test]
fn an_index_gives_the_same_rows_as_a_full_scan() {
    let temp = TempDb::new("index");
    let mut db = temp.open();
    let long = "x".repeat(300); // longer than the part kept in an index
    for table in ["plain", "indexed"] {
        db.execute(&format!(
            "CREATE TABLE {table} (id INT, n INT, f FLOAT, s TEXT, b BOOL)"
        ))
        .unwrap();
    }
    // One index on an empty table, the others after half of the rows.
    db.execute("CREATE INDEX i_n ON indexed (n)").unwrap();
    for half in 0..2 {
        let rows: Vec<String> = (0..500)
            .map(|i| half * 500 + i)
            .map(|i| {
                let n = (i * 37) % 101 - 50;
                let s = match i % 7 {
                    0 => "NULL".to_string(),
                    1 => format!("'{long}{n}'"),
                    _ => format!("'{n}'"),
                };
                let f = if i % 5 == 0 {
                    "NULL".into()
                } else {
                    format!("{n}.5")
                };
                format!("({i}, {n}, {f}, {s}, {})", i % 3 == 0)
            })
            .collect();
        for table in ["plain", "indexed"] {
            db.execute(&format!("INSERT INTO {table} VALUES {}", rows.join(",")))
                .unwrap();
        }
        if half == 0 {
            for column in ["f", "s", "b"] {
                db.execute(&format!("CREATE INDEX i_{column} ON indexed ({column})"))
                    .unwrap();
            }
        }
    }
    drop(db);
    let mut db = temp.open();

    let conditions = [
        "n = 7".into(),
        "n = 1000".into(),
        "7 < n".into(),
        "n >= -50 AND n < -45".into(),
        "n > 10 AND n < 5".into(),
        "n < 2.5".into(),
        "n <> 3".into(),
        "n = NULL".into(),
        "f > 3".into(),
        "f <= -0.5 AND s > '1'".into(),
        "f IS NULL".into(),
        "f IS NULL AND f > 1".into(),
        "f IS NOT NULL AND n = 4".into(),
        "s = '7'".into(),
        "s < '2' AND b = true".into(),
        "b = false OR n = 7".into(),
        "NOT n = 7".into(),
        format!("s = '{long}7'"),
        format!("s > '{long}7'"),
        format!("s < '{long}7'"),
    ];
    for condition in conditions {
        let mut run = |table| {
            db.execute(&format!("SELECT * FROM {table} WHERE {condition}"))
                .unwrap()
        };
        assert_eq!(run("indexed"), run("plain"), "{condition}");
    }
}

#[test]
fn an_index_reads_few_pages() {
    let temp = TempDb::new("pages");
    let mut db = temp.open();
    db.execute("CREATE TABLE t (n INT)").unwrap();
    let rows: Vec<String> = (0..20_000).map(|i| format!("({i})")).collect();
    db.execute(&format!("INSERT INTO t VALUES {}", rows.join(",")))
        .unwrap();

    let mut pages = |sql: &str| {
        let before = db.pages_read();
        db.execute(sql).unwrap();
        db.pages_read() - before
    };
    let scan = pages("SELECT * FROM t WHERE n = 777");
    pages("CREATE INDEX i ON t (n)");
    let lookup = pages("SELECT * FROM t WHERE n = 777");
    assert!(scan > 80, "{scan}");
    assert!(lookup < 20, "{lookup}");
}

#[test]
fn rejects_invalid_indexes() {
    let temp = TempDb::new("bad-index");
    let mut db = temp.with_people();
    db.execute("CREATE INDEX i ON people (age)").unwrap();
    for sql in [
        "CREATE INDEX i ON people (id)",
        "CREATE INDEX j ON people (missing)",
        "CREATE INDEX j ON missing (id)",
    ] {
        assert!(matches!(db.execute(sql), Err(Error::Query(_))), "{sql}");
    }
}

#[test]
fn rows_larger_than_a_page_work() {
    let temp = TempDb::new("large");
    let mut db = temp.open();
    let text = "Gəncə ".repeat(50_000);
    db.execute("CREATE TABLE t (id INT, s TEXT)").unwrap();
    db.execute(&format!("INSERT INTO t VALUES (1, '{text}'), (2, 'a')"))
        .unwrap();
    drop(db);
    let rows = temp.open().execute("SELECT s FROM t").unwrap();
    let wanted = vec![vec![Value::Text(text)], vec![Value::Text("a".into())]];
    assert!(matches!(rows, Output::Rows { rows, .. } if rows == wanted));
}

/// Damage may go unnoticed only where it does not matter, such as a free page.
#[test]
fn a_damaged_byte_never_gives_wrong_rows() {
    let temp = TempDb::new("damage");
    let mut db = temp.with_people();
    db.execute("CREATE INDEX i ON people (age)").unwrap();
    drop(db);
    let good = fs::read(&temp.0).unwrap();

    let read_all = || -> Result<(), Error> {
        let mut db = Database::open(&temp.0)?;
        for (sql, count) in [
            ("SELECT * FROM people", 3),
            ("SELECT * FROM people WHERE age = 30", 1),
        ] {
            match db.execute(sql)? {
                Output::Rows { rows, .. } => assert_eq!(rows.len(), count),
                other => panic!("{other:?}"),
            }
        }
        Ok(())
    };
    let mut detected = 0;
    for i in 0..good.len() {
        let mut bad = good.clone();
        bad[i] ^= 0xFF;
        fs::write(&temp.0, &bad).unwrap();
        match read_all() {
            Ok(()) => {}
            Err(Error::Corrupt(_)) => detected += 1,
            Err(e) => panic!("byte {i}: {e}"),
        }
    }
    // At least the catalog, table, index and free-list pages.
    assert!(detected >= 4 * 4096, "{detected}");
}

#[test]
fn a_shortened_file_is_detected() {
    let temp = TempDb::new("short");
    drop(temp.with_people());
    let good = fs::read(&temp.0).unwrap();
    fs::write(&temp.0, &good[..good.len() - 1]).unwrap();
    assert!(matches!(Database::open(&temp.0), Err(Error::Corrupt(_))));
}

#[test]
fn refuses_the_old_format_without_touching_it() {
    let temp = TempDb::new("old");
    fs::write(&temp.0, b"GZSQL001").unwrap();
    assert!(matches!(Database::open(&temp.0), Err(Error::Query(_))));
    assert_eq!(fs::read(&temp.0).unwrap(), b"GZSQL001");
}

#[test]
fn refuses_files_that_are_not_databases() {
    let temp = TempDb::new("foreign");
    fs::write(&temp.0, "hi").unwrap();
    assert!(matches!(Database::open(&temp.0), Err(Error::Corrupt(_))));
    assert_eq!(fs::read(&temp.0).unwrap(), b"hi");
}

#[test]
fn only_one_process_may_open_the_file() {
    let temp = TempDb::new("lock");
    let first = temp.open();
    assert!(Database::open(&temp.0).is_err());
    drop(first);
    temp.open();
}

#[test]
fn values_can_be_calculated() {
    let temp = TempDb::new("values");
    let mut db = temp.with_people();
    db.execute("INSERT INTO people (id, score) VALUES (2 * 5, 1 / 2.0)")
        .unwrap();
    assert_eq!(ids(&mut db, "score = 0.5"), [10]);
    for sql in [
        "INSERT INTO people (id) VALUES (age)",
        "INSERT INTO people (id) VALUES (1 / 0)",
        "INSERT INTO people (id) VALUES (COUNT(*))",
        "INSERT INTO people (id) VALUES ($1)",
        "SELECT * FROM people LIMIT $1",
    ] {
        assert!(matches!(db.execute(sql), Err(Error::Query(_))), "{sql}");
    }
}
