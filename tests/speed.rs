//! What is only there for speed: indexes on several columns, reading in the
//! order of an index, sorting with files, and snapshots. None of it may change
//! a result.

mod common;

use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gzsql::disk::Disk;
use gzsql::engine::{Collected, Database, Receiver};
use gzsql::error::Error;
use gzsql::parser::parse;
use gzsql::users::Role;
use gzsql::value::{DataType, Value};

use common::{MemoryDisk, database, error, query, random};

fn plan(db: &mut Database, sql: &str) -> String {
    query(db, &format!("EXPLAIN {sql}")).join("\n")
}

/// `a` has 100 different values, `b` 50 for each of them. The whole table is
/// about 700 pages.
fn numbers() -> Database {
    let rows = (0..5000).map(|i| {
        let pad = "-".repeat(500);
        format!("({i}, {}, {}, 'name {}', '{pad}')", i % 100, i / 100, i % 7)
    });
    let rows: Vec<String> = rows.collect();
    database(&[
        "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, s TEXT, pad TEXT)",
        &format!("INSERT INTO t VALUES {}", rows.join(",")),
        "CREATE INDEX ab ON t (a, b)",
        "CREATE INDEX sid ON t (s, id)",
    ])
}

#[test]
fn an_index_on_several_columns_finds_rows() {
    let mut db = numbers();
    for (condition, count, max_pages) in [
        ("a = 7 AND b = 3", 1, 40),
        ("b = 3 AND 7 = a", 1, 40),
        ("a = 7", 50, 200),
        ("a = 7 AND b > 46", 3, 40),
        ("a = 7 AND b BETWEEN 5 AND 8", 4, 40),
        ("a IN (3, 9) AND b IN (1, 2, 70)", 4, 60),
        ("a = 7 AND b = 3 AND s = 'nothing'", 0, 40),
        ("a = 7 AND b IS NULL", 0, 40),
        ("a = 2.5 AND b = 1", 0, 40),
        ("s = 'name 3' AND id < 20", 3, 40),
        ("s LIKE 'name 3%' AND id < 0", 0, 5000),
        ("a = 7 AND b < 0", 0, 40),
    ] {
        let sql = format!("SELECT * FROM t WHERE {condition}");
        let before = db.pages_read();
        assert_eq!(query(&mut db, &sql).len(), count, "{condition}");
        let pages = db.pages_read() - before;
        assert!(pages < max_pages, "{condition}: {pages} pages");
    }
    // Only the first columns help.
    assert!(plan(&mut db, "SELECT * FROM t WHERE b = 3").contains("full scan"));
    // A join looks up both columns, also if one is fixed.
    let sql = "SELECT COUNT(*) FROM (SELECT 7 AS x, 3 AS y) q JOIN t ON t.a = q.x AND t.b = q.y";
    assert!(plan(&mut db, sql).contains("index ab for each row"));
    assert_eq!(query(&mut db, sql), ["1"]);
    let sql = "SELECT COUNT(*) FROM (SELECT 7 AS x) q LEFT JOIN t ON t.a = q.x AND t.b = 3";
    let before = db.pages_read();
    assert_eq!(query(&mut db, sql), ["1"]);
    let pages = db.pages_read() - before;
    assert!(pages < 100, "{pages} pages: {}", plan(&mut db, sql));
    // Changes keep the index right.
    for sql in [
        "UPDATE t SET b = 1000 - b WHERE a < 5",
        "DELETE FROM t WHERE a = 7 AND b > 10",
        "ALTER TABLE t ADD c INT",
        "ALTER TABLE t DROP id",
    ] {
        db.execute(sql).unwrap();
        db.check().unwrap();
    }
    // `sid` is gone with its column.
    assert!(db.tables()["t"].indexes.iter().all(|i| i.name == "ab"));
    let sql = "SELECT COUNT(*) FROM t WHERE a = 4 AND b = 999";
    assert_eq!(query(&mut db, sql), ["1"]);
}

#[test]
fn keys_of_several_columns_are_unique_together() {
    let long = "x".repeat(300);
    let mut db = database(&[
        "CREATE TABLE t (a INT, b TEXT, c INT, PRIMARY KEY (a, b), UNIQUE (b, c))",
        "INSERT INTO t VALUES (1, 'x', NULL), (1, 'y', 1), (2, 'x', NULL), (2, 'y', 2)",
    ]);
    let names: Vec<_> = db.tables()["t"].indexes.iter().map(|i| &i.name).collect();
    assert_eq!(names, ["t_pkey", "t_b_c_key"]);
    for (sql, wanted) in [
        ("INSERT INTO t VALUES (1, 'x', 5)", "a, b = 1, x"),
        ("INSERT INTO t VALUES (3, 'y', 2)", "b, c = y, 2"),
        ("UPDATE t SET a = 1", "a, b = 1, "),
        ("INSERT INTO t (a) VALUES (1)", "\"b\" cannot be NULL"),
        ("CREATE UNIQUE INDEX u ON t (a)", "a = 1"),
        ("CREATE INDEX i ON t (a, a)", "twice"),
        ("CREATE INDEX i ON t (a, nothing)", "no column"),
        ("CREATE TABLE c (t INT REFERENCES t)", "several columns"),
        (
            "CREATE TABLE c (t INT REFERENCES t (a))",
            "must be PRIMARY KEY",
        ),
        (
            "CREATE TABLE c (a INT PRIMARY KEY, PRIMARY KEY (a))",
            "one PRIMARY KEY",
        ),
        ("CREATE TABLE c (a INT, UNIQUE (b))", "no column"),
        ("DROP INDEX t_pkey", "belongs to the PRIMARY KEY"),
    ] {
        let message = error(&mut db, sql);
        assert!(message.contains(wanted), "{sql}: {message}");
        db.check().unwrap();
    }
    db.execute("UPDATE t SET a = 3 - a").unwrap();
    // Long texts differ only behind what the index holds.
    for (sql, works) in [
        (
            format!("INSERT INTO t VALUES (5, '{long}a', 1), (5, '{long}b', 1)"),
            true,
        ),
        (format!("INSERT INTO t VALUES (5, '{long}b', 2)"), false),
        (format!("INSERT INTO t VALUES (6, '{long}b', 1)"), false),
        ("CREATE UNIQUE INDEX u ON t (c, b)".to_string(), true),
        ("CREATE UNIQUE INDEX u2 ON t (c, a)".to_string(), false),
    ] {
        assert_eq!(db.execute(&sql).is_ok(), works, "{sql}");
        db.check().unwrap();
    }
    let nine: Vec<String> = (0..9).map(|i| format!("c{i} INT")).collect();
    db.execute(&format!("CREATE TABLE w ({})", nine.join(", ")))
        .unwrap();
    let columns = "c0, c1, c2, c3, c4, c5, c6, c7";
    db.execute(&format!("CREATE INDEX w1 ON w ({columns})"))
        .unwrap();
    assert!(error(&mut db, &format!("CREATE INDEX w2 ON w ({columns}, c8)")).contains("at most 8"));
}

#[test]
fn order_by_and_limit_read_only_what_they_need() {
    let mut db = numbers();
    for (sql, wanted) in [
        ("SELECT id FROM t ORDER BY id LIMIT 3", "0 1 2"),
        (
            "SELECT id FROM t ORDER BY id DESC LIMIT 2 OFFSET 1",
            "4998 4997",
        ),
        (
            "SELECT id FROM t WHERE id < 700 ORDER BY id DESC LIMIT 1",
            "699",
        ),
        (
            "SELECT b FROM t WHERE a = 7 ORDER BY b DESC LIMIT 2",
            "49 48",
        ),
        (
            "SELECT b FROM t WHERE a = 7 AND b < 5 ORDER BY a, b LIMIT 1",
            "0",
        ),
        (
            "SELECT id FROM t WHERE a = 7 ORDER BY b DESC, id LIMIT 2",
            "4907 4807",
        ),
        ("SELECT a FROM t ORDER BY a, b LIMIT 2", "0 0"),
        ("SELECT a FROM t ORDER BY a DESC, s LIMIT 2", "99 99"),
        ("SELECT id FROM t ORDER BY s, id LIMIT 2", "0 7"),
        ("SELECT MAX(id) FROM t", "4999"),
        ("SELECT MIN(id), MAX(id), MAX(a) FROM t", "0 4999 99"),
        ("SELECT MAX(b) + 1 FROM t WHERE a = 7 AND b < 20", "20"),
        ("SELECT MIN(id) FROM t WHERE id > 100", "101"),
        (
            "SELECT MAX(b) FROM t WHERE a = 7 AND b > 10 AND b < 10",
            "NULL",
        ),
        (
            "SELECT t.id FROM t JOIN t u ON u.id = t.id ORDER BY t.id DESC LIMIT 2",
            "4999 4998",
        ),
        (
            "SELECT t.id FROM t LEFT JOIN t u ON u.id = t.id + 1 ORDER BY t.id LIMIT 2",
            "0 1",
        ),
    ] {
        let before = db.pages_read();
        assert_eq!(query(&mut db, sql).join(" "), wanted, "{sql}");
        let pages = db.pages_read() - before;
        assert!(pages < 250, "{sql}: {pages} pages");
        let plan = plan(&mut db, sql);
        assert!(plan.contains("order") || wanted == "NULL", "{sql}: {plan}");
    }
    // Here the index would be a detour.
    for sql in [
        "SELECT * FROM t ORDER BY id",
        "SELECT * FROM t ORDER BY b LIMIT 1",
        "SELECT * FROM t ORDER BY id + 1 LIMIT 1",
        "SELECT MAX(b) FROM t",
        "SELECT MAX(id), COUNT(*) FROM t",
        "SELECT a, MAX(b) FROM t GROUP BY a",
        "SELECT * FROM t ORDER BY a, b DESC LIMIT 4000",
    ] {
        assert!(plan(&mut db, sql).contains("full scan"), "{sql}");
    }
    let steps = "read t: index t_pkey in reverse order (about 2 rows)";
    assert_eq!(
        plan(&mut db, "SELECT * FROM t ORDER BY id DESC LIMIT 2"),
        steps
    );
    let steps = "read t: index ab in order (about 2 rows)\nsort";
    assert!(
        plan(&mut db, "SELECT * FROM t ORDER BY a, b, s LIMIT 1").starts_with(steps),
        "{}",
        plan(&mut db, "SELECT * FROM t ORDER BY a, b, s LIMIT 1")
    );
}

/// Puts a table through random queries, with and without indexes, with much
/// memory and with little. The answers must be the same.
#[test]
fn indexes_and_memory_do_not_change_results() {
    let mut random = random(4242);
    let long = "z".repeat(140);
    let mut ordered = 0;
    for round in 0..12 {
        let columns = "a INT, b TEXT, c DECIMAL, d INT, id INT";
        let mut plain = database(&[&format!("CREATE TABLE t ({columns})")]);
        let mut indexed = database(&[&format!("CREATE TABLE t ({columns})")]);
        let mut small = database(&[&format!("CREATE TABLE t ({columns})")]);
        small.set_sort_memory(2000);
        let mut rows = Vec::new();
        for id in 0..random(400) {
            let mut value =
                |values: &[&str]| values[random(values.len() as u64) as usize].to_string();
            let a = value(&["NULL", "1", "2", "3", "-5"]);
            let end = value(&["", "a", "b", "bb"]);
            let b = value(&["NULL", "''", "'a'", "'ab'", &format!("'{long}{end}'")]);
            let c = value(&["NULL", "0", "1.5", "1.50", "-2", "10"]);
            let d = random(40);
            rows.push(format!("({a}, {b}, {c}, {d}, {id})"));
        }
        if !rows.is_empty() {
            let insert = format!("INSERT INTO t VALUES {}", rows.join(","));
            for db in [&mut plain, &mut indexed, &mut small] {
                db.execute(&insert).unwrap();
            }
        }
        for i in 0..4 {
            let mut names = vec!["a", "b", "c", "d"];
            let count = 1 + random(4) as usize;
            let columns = (0..count).map(|_| names.remove(random(names.len() as u64) as usize));
            let columns = columns.collect::<Vec<_>>().join(", ");
            let sql = format!("CREATE INDEX i{i} ON t ({columns})");
            indexed.execute(&sql).unwrap();
        }
        for _ in 0..60 {
            let mut conditions = vec!["@id >= 0".to_string()];
            for _ in 0..random(3) {
                let condition = [
                    format!("@a = {}", random(4)),
                    "@a IN (1, 3)".into(),
                    "@a IS NOT NULL".into(),
                    "@a IS NULL".into(),
                    "@b > 'a'".into(),
                    format!("@b = '{long}a'"),
                    "@b LIKE 'z%'".into(),
                    "@c <= 1.5".into(),
                    "@c = 1.5".into(),
                    format!("@d > {}", random(40)),
                    format!("@d = {}", random(40)),
                    format!("@d BETWEEN {} AND 20", random(20)),
                ];
                conditions.push(condition[random(condition.len() as u64) as usize].clone());
            }
            let in_u = conditions.join(" AND ").replace('@', "u.");
            let conditions = conditions.join(" AND ").replace('@', "");
            let column = |n: u64| ["a", "b", "c", "d"][n as usize];
            let direction = |n: u64| if n == 0 { "" } else { " DESC" };
            let mut order = Vec::new();
            let same = random(2);
            for _ in 0..1 + random(3) {
                let turn = if random(4) == 0 { 1 - same } else { same };
                order.push(format!("{}{}", column(random(4)), direction(turn)));
            }
            let order_in_u = format!("u.{}", order.join(", u."));
            let order = order.join(", ");
            let limit = 1 + random(12);
            let (x, y) = (column(random(4)), column(random(4)));
            // Equal decimals can look different: 1.5 and 1.50.
            let shown = |name: &str, value: &str| match name {
                "c" => format!("{value} + 0.00"),
                _ => value.to_string(),
            };
            let (min, max) = (
                shown(x, &format!("MIN({x})")),
                shown(y, &format!("MAX({y})")),
            );
            let inner_max = shown(x, &format!("MAX({x})"));
            for sql in [
                // `id` at the end leaves no doubt about the order.
                format!("SELECT * FROM t WHERE {conditions} ORDER BY {order}, id LIMIT {limit}"),
                format!("SELECT * FROM t WHERE {conditions} ORDER BY {order}, id"),
                format!("SELECT {min}, {max} FROM t WHERE {conditions}"),
                format!(
                    "SELECT t.id, u.id FROM t JOIN t u ON u.a = t.a AND u.d = t.d
                        WHERE t.id < 50 AND {in_u} ORDER BY t.id, u.id"
                ),
                format!(
                    "SELECT id, (SELECT {inner_max} FROM t u WHERE u.a = t.a AND u.d < t.d),
                        (SELECT u.id FROM t u WHERE u.a = t.a AND {in_u}
                            ORDER BY {order_in_u}, u.id LIMIT 1)
                        FROM t WHERE id < 10 ORDER BY id"
                ),
            ] {
                let wanted = plain.execute(&sql).unwrap();
                assert_eq!(
                    indexed.execute(&sql).unwrap(),
                    wanted,
                    "round {round}: {sql}"
                );
                assert_eq!(small.execute(&sql).unwrap(), wanted, "round {round}: {sql}");
                ordered += usize::from(plan(&mut indexed, &sql).contains("order"));
            }
            // Without a rule for equal rows, the sorted values must agree.
            let names = order.replace(" DESC", "").replace('c', "c + 0.00");
            let sql =
                format!("SELECT {names} FROM t WHERE {conditions} ORDER BY {order} LIMIT {limit}");
            assert_eq!(
                query(&mut indexed, &sql),
                query(&mut plain, &sql),
                "round {round}: {sql}"
            );
        }
        indexed.check().unwrap();
    }
    assert!(ordered > 100, "{ordered}");
}

#[test]
fn sorting_with_files_gives_the_same() {
    let rows: Vec<String> = (0..20_000_u64)
        .map(|i| format!("({i}, {}, 'text {}')", i * 7919 % 20_011, i % 13))
        .collect();
    let mut db = database(&[
        "CREATE TABLE t (id INT, n INT, s TEXT)",
        &format!("INSERT INTO t VALUES {}", rows.join(",")),
    ]);
    let queries = [
        "SELECT * FROM t ORDER BY s DESC, n",
        "SELECT * FROM t ORDER BY s", // equal rows stay in their order
        "SELECT id FROM t ORDER BY n LIMIT 3000 OFFSET 15000",
        "SELECT n FROM t UNION SELECT -n FROM t ORDER BY n DESC",
    ];
    let wanted: Vec<_> = queries.iter().map(|sql| query(&mut db, sql)).collect();
    db.set_sort_memory(100_000);
    for (sql, wanted) in queries.iter().zip(wanted) {
        assert_eq!(query(&mut db, sql), wanted, "{sql}");
    }
    db.execute("CREATE UNIQUE INDEX i ON t (n)").unwrap();
    db.execute("CREATE INDEX j ON t (s, n)").unwrap();
    db.check().unwrap();
    assert!(error(&mut db, "CREATE UNIQUE INDEX k ON t (s)").contains("s = text"));
    db.check().unwrap();
}

struct FirstRows(usize);

impl Receiver for FirstRows {
    fn columns(&mut self, _: Vec<(String, DataType)>) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
    fn row(&mut self, _: Vec<Value>) -> ControlFlow<()> {
        self.0 -= 1;
        if self.0 == 0 {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

#[test]
fn a_receiver_can_stop_a_query() {
    let mut db = numbers();
    let statement = parse("SELECT * FROM t").unwrap().unwrap();
    let before = db.pages_read();
    db.query(&statement, &mut FirstRows(3)).unwrap();
    assert!(db.pages_read() - before < 20);
}

/// Readers see one saved state as long as they like, while others follow.
#[test]
fn snapshots_do_not_change() {
    let disk = MemoryDisk::default();
    let mut db = Database::with_disk(Box::new(disk.clone()), 20).unwrap();
    for sql in [
        "CREATE TABLE t (id INT PRIMARY KEY, n INT, pad TEXT)",
        "CREATE INDEX i ON t (n, id)",
    ] {
        db.execute(sql).unwrap();
    }
    let rows: Vec<String> = (0..1000)
        .map(|i| format!("({i}, 0, '{:>50}')", i))
        .collect();
    db.execute(&format!("INSERT INTO t VALUES {}", rows.join(",")))
        .unwrap();

    let sum = parse("SELECT COUNT(*), SUM(n), MIN(n), MAX(n) FROM t")
        .unwrap()
        .unwrap();
    let by_index = parse("SELECT n FROM t WHERE n >= 0 ORDER BY n DESC, id DESC LIMIT 1");
    let by_index = by_index.unwrap().unwrap();
    let read = |snapshot: &gzsql::engine::Snapshot, n: i64| {
        let mut found = Collected::default();
        let cancelled = Arc::new(AtomicBool::new(false));
        snapshot
            .query(&Role::Owner, &sum, cancelled.clone(), &mut found)
            .unwrap();
        let wanted = [1000, 1000 * n, n, n].map(Value::Int);
        assert_eq!(found.rows, [wanted]);
        let mut found = Collected::default();
        snapshot
            .query(&Role::Owner, &by_index, cancelled, &mut found)
            .unwrap();
        assert_eq!(found.rows, [[Value::Int(n)]]);
    };
    let done = AtomicBool::new(false);
    let current = std::sync::Mutex::new((Arc::new(db.snapshot()), 0));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let (snapshot, n) = current.lock().unwrap().clone();
                    for _ in 0..3 {
                        read(&snapshot, n);
                    }
                }
            });
        }
        let first = db.snapshot();
        for n in 1..=150 {
            db.execute("BEGIN").unwrap();
            db.execute("UPDATE t SET n = n + 5").unwrap();
            // Not saved, so not in a snapshot.
            read(&db.snapshot(), n - 1);
            db.execute("UPDATE t SET n = n - 4").unwrap();
            db.execute("COMMIT").unwrap();
            *current.lock().unwrap() = (Arc::new(db.snapshot()), n);
        }
        read(&first, 0);
        done.store(true, Ordering::Relaxed);
    });
    let snapshot = db.snapshot();
    drop(current);
    db.execute("DROP TABLE t").unwrap();
    read(&snapshot, 150);

    // Once nobody reads the old pages, they are used again.
    drop(snapshot);
    let size = disk.len().unwrap();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, n INT, pad TEXT)")
        .unwrap();
    for _ in 0..5 {
        db.execute("DELETE FROM t").unwrap();
        db.execute(&format!("INSERT INTO t VALUES {}", rows.join(",")))
            .unwrap();
    }
    assert_eq!(disk.len().unwrap(), size);
    drop(db);
    let mut db = Database::with_disk(Box::new(disk.clone()), 20).unwrap();
    db.check().unwrap();
}

#[test]
fn a_snapshot_only_reads() {
    let db = database(&["CREATE TABLE t (a INT)"]);
    let snapshot = db.snapshot();
    for sql in ["INSERT INTO t VALUES (1)", "DROP TABLE t", "BEGIN"] {
        let statement = parse(sql).unwrap().unwrap();
        let result = snapshot.query(
            &Role::Owner,
            &statement,
            Arc::default(),
            &mut Collected::default(),
        );
        assert!(result.is_err(), "{sql}");
    }
    let statement = parse("SELECT * FROM t").unwrap().unwrap();
    let cancelled = Arc::new(AtomicBool::new(true));
    let mut db = database(&["CREATE TABLE t (a INT)", "INSERT INTO t VALUES (1)"]);
    let result = db.snapshot().query(
        &Role::Owner,
        &statement,
        cancelled,
        &mut Collected::default(),
    );
    assert!(matches!(result, Err(Error::Cancelled)));
    assert_eq!(query(&mut db, "SELECT * FROM t"), ["1"]);
}

/// Version 0.9 only had indexes on one column.
#[test]
fn opens_files_of_version_0_9() {
    let bytes = include_bytes!("files/version-0.9.gzsql");
    let mut db = Database::with_disk(Box::new(MemoryDisk::with(bytes)), 100).unwrap();
    db.check().unwrap();
    let view = "SELECT * FROM v ORDER BY name DESC";
    assert_eq!(query(&mut db, view), ["b 30", "a 30"]);
    for sql in [
        "CREATE UNIQUE INDEX pn ON child (p, n)",
        "INSERT INTO child VALUES (2, 10)",
        "DELETE FROM parent WHERE id = 1",
    ] {
        db.execute(sql).unwrap();
    }
    assert!(db.execute("INSERT INTO child VALUES (2, 30)").is_err());
    assert_eq!(query(&mut db, view), ["b 40"]);
    db.check().unwrap();
}
