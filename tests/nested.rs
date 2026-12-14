//! Queries inside queries, WITH, views, UNION and window functions.

mod common;

use std::collections::BTreeMap;

use gzsql::engine::{Database, Output};
use gzsql::error::Error;

use common::{MemoryDisk, database, error, query, random};

fn shop() -> Database {
    database(&[
        "CREATE TABLE users (id INT PRIMARY KEY, name TEXT, city TEXT)",
        "INSERT INTO users VALUES (1, 'Aysel', 'Bakı'), (2, 'Orxan', 'Gəncə'),
            (3, 'Leyla', 'Bakı'), (4, 'Nigar', NULL)",
        "CREATE TABLE orders (id INT PRIMARY KEY, user_id INT, total DECIMAL(10, 2), day DATE)",
        "INSERT INTO orders VALUES (1, 1, 10, '2026-01-01'), (2, 1, 20, '2026-01-05'),
            (3, 2, 5.5, '2026-01-02'), (4, 3, 20, '2026-01-03'), (5, NULL, 7, '2026-01-09')",
    ])
}

fn check(db: &mut Database, cases: &[(&str, &[&str])]) {
    for (sql, wanted) in cases {
        assert_eq!(query(db, sql), *wanted, "{sql}");
    }
}

fn refuse(db: &mut Database, cases: &[(&str, &str)]) {
    for (sql, wanted) in cases {
        let message = error(db, sql);
        assert!(message.contains(wanted), "{sql}: {message}");
    }
}

#[test]
fn queries_stand_for_values() {
    let mut db = shop();
    check(
        &mut db,
        &[
            (
                "SELECT id FROM orders WHERE total = (SELECT MAX(total) FROM orders)",
                &["2", "4"],
            ),
            (
                "SELECT name, (SELECT COUNT(*) FROM orders o WHERE o.user_id = u.id) FROM users u",
                &["Aysel 2", "Orxan 1", "Leyla 1", "Nigar 0"],
            ),
            // Without rows the value is NULL.
            (
                "SELECT (SELECT name FROM users WHERE id = 9), 1 + (SELECT 2)",
                &["NULL 3"],
            ),
            (
                "SELECT name FROM users u WHERE EXISTS
                    (SELECT 1 FROM orders WHERE user_id = u.id AND total > 15)",
                &["Aysel", "Leyla"],
            ),
            (
                "SELECT name FROM users u WHERE NOT EXISTS
                    (SELECT 1 FROM orders WHERE user_id = u.id)",
                &["Nigar"],
            ),
            (
                "SELECT name FROM users WHERE id IN (SELECT user_id FROM orders WHERE total < 8)",
                &["Orxan"],
            ),
            // Two levels up.
            (
                "SELECT name FROM users u WHERE 20 IN (SELECT o.total FROM orders o
                    WHERE EXISTS (SELECT 1 FROM orders x WHERE x.id = o.id AND x.user_id = u.id))",
                &["Aysel", "Leyla"],
            ),
            // The nearest table with the name counts.
            (
                "SELECT (SELECT MAX(id) FROM orders WHERE id < 4) FROM users WHERE id = 1",
                &["3"],
            ),
            (
                "SELECT city, COUNT(*) FROM users u GROUP BY city
                    HAVING COUNT(*) > (SELECT COUNT(*) FROM users x WHERE x.city <> u.city)",
                &["Bakı 2", "NULL 1"],
            ),
            (
                "SELECT SUM((SELECT COUNT(*) FROM orders WHERE user_id = u.id)) FROM users u",
                &["4"],
            ),
            (
                "SELECT u.name FROM users u JOIN orders o ON o.user_id = u.id
                    AND o.id = (SELECT MIN(id) FROM orders WHERE user_id = u.id)
                    ORDER BY (SELECT SUM(total) FROM orders WHERE user_id = u.id) DESC",
                &["Aysel", "Leyla", "Orxan"],
            ),
            (
                "SELECT name, (SELECT COUNT(*) FROM orders o WHERE o.user_id = u.id) AS n
                    FROM users u ORDER BY n DESC, name LIMIT 2",
                &["Aysel 2", "Leyla 1"],
            ),
        ],
    );
    refuse(
        &mut db,
        &[
            (
                "SELECT 1 + (SELECT id FROM users)",
                "gave more than one row",
            ),
            ("SELECT (SELECT * FROM users)", "must have one column"),
            (
                "SELECT 1 FROM users WHERE id IN (SELECT name FROM users)",
                "cannot compare INT with TEXT",
            ),
            (
                "SELECT (SELECT SUM(u.id) FROM orders) FROM users u",
                "must use a column of its own query",
            ),
            (
                "SELECT city, (SELECT u.name) FROM users u GROUP BY city",
                "\"name\" must be in GROUP BY",
            ),
            (
                "SELECT * FROM users u JOIN (SELECT u.id) x ON true",
                "no table \"u\"",
            ),
            (
                "CREATE TABLE t (a INT DEFAULT (SELECT 1))",
                "cannot be used",
            ),
        ],
    );
}

/// `x IN (...)` with NULL is true, false or unknown, as in a list.
#[test]
fn in_follows_the_rules_of_null() {
    let mut db = database(&["CREATE TABLE t (a INT)", "INSERT INTO t VALUES (1), (NULL)"]);
    for (condition, wanted) in [
        ("1 IN (SELECT a FROM t)", "true"),
        ("2 IN (SELECT a FROM t)", "NULL"),
        ("2 NOT IN (SELECT a FROM t)", "NULL"),
        ("1 NOT IN (SELECT a FROM t)", "false"),
        ("2 IN (SELECT a FROM t WHERE a > 0)", "false"),
        ("NULL IN (SELECT a FROM t)", "NULL"),
        ("NULL IN (SELECT a FROM t WHERE a > 5)", "false"),
        ("NULL NOT IN (SELECT a FROM t WHERE a > 5)", "true"),
        ("1.0 IN (SELECT a FROM t)", "true"),
        ("1 IN (SELECT a + 0.5 FROM t WHERE a = 1)", "false"),
        ("'2026-01-02' IN (SELECT DATE '2026-01-02')", "true"),
        (
            "DATE '2026-01-02' IN (SELECT TIMESTAMP '2026-01-02 00:00')",
            "true",
        ),
    ] {
        assert_eq!(query(&mut db, &format!("SELECT {condition}")), [wanted]);
    }
}

#[test]
fn queries_stand_for_tables() {
    let mut db = shop();
    check(
        &mut db,
        &[
            (
                "SELECT x.city, x.n FROM (SELECT city, COUNT(*) AS n FROM users GROUP BY city) x
                    WHERE x.n > 1",
                &["Bakı 2"],
            ),
            (
                "SELECT u.name, s.sum FROM users u LEFT JOIN
                    (SELECT user_id, SUM(total) AS sum FROM orders GROUP BY user_id) AS s
                    ON s.user_id = u.id AND s.sum > 6 ORDER BY u.id",
                &["Aysel 30.00", "Orxan NULL", "Leyla 20.00", "Nigar NULL"],
            ),
            (
                "WITH sums AS (SELECT user_id AS id, SUM(total) AS sum FROM orders GROUP BY user_id),
                    best (value) AS (SELECT MAX(sum) FROM sums)
                    SELECT sums.* FROM sums JOIN best ON sums.sum = best.value",
                &["1 30.00"],
            ),
            // Names given by WITH come first, and only exist inside.
            (
                "WITH users AS (SELECT 7 AS id) SELECT id FROM users",
                &["7"],
            ),
            (
                "SELECT (WITH x AS (SELECT 5 AS a) SELECT a FROM x), COUNT(*) FROM users",
                &["5 4"],
            ),
            (
                "WITH x AS (SELECT user_id, total FROM orders)
                    SELECT name, (SELECT MAX(total) FROM x WHERE user_id = u.id) FROM users u
                    WHERE id < 3",
                &["Aysel 20.00", "Orxan 5.50"],
            ),
            // Conditions from outside must not change what LIMIT sees.
            (
                "SELECT id FROM (SELECT id FROM orders ORDER BY id LIMIT 2) x WHERE id > 1",
                &["2"],
            ),
            (
                "SELECT n FROM (SELECT 1 AS n) x WHERE n = 2",
                &[],
            ),
            (
                "SELECT *, u.id FROM users u JOIN (SELECT 3 AS three) x ON u.id = x.three",
                &["3 Leyla Bakı 3 3"],
            ),
        ],
    );
    refuse(
        &mut db,
        &[
            ("SELECT * FROM (SELECT 1)", "needs a name"),
            (
                "SELECT a FROM (SELECT 1 AS a, 2 AS a) x",
                "several columns \"a\"",
            ),
            ("WITH a AS (SELECT 1), a AS (SELECT 2) SELECT 1", "twice"),
            ("WITH a (x, y) AS (SELECT 1) SELECT 1", "2 names for 1"),
            ("WITH a AS (SELECT * FROM a) SELECT * FROM a", "no table"),
            ("WITH RECURSIVE a AS (SELECT 1) SELECT 1", "not supported"),
            ("SELECT *", "needs a table"),
            ("SELECT x.* FROM users", "no table \"x\""),
        ],
    );
}

#[test]
fn union_and_its_relatives() {
    let mut db = database(&[
        "CREATE TABLE a (n INT, s TEXT)",
        "INSERT INTO a VALUES (1, 'x'), (2, 'y'), (2, 'y'), (NULL, 'z')",
        "CREATE TABLE b (n INT)",
        "INSERT INTO b VALUES (2), (3), (NULL)",
    ]);
    check(
        &mut db,
        &[
            (
                "SELECT n FROM a UNION ALL SELECT n FROM b",
                &["1", "2", "2", "NULL", "2", "3", "NULL"],
            ),
            (
                "SELECT n FROM a UNION SELECT n FROM b",
                &["1", "2", "NULL", "3"],
            ),
            ("SELECT n FROM a INTERSECT SELECT n FROM b", &["2", "NULL"]),
            ("SELECT n FROM a EXCEPT SELECT n FROM b", &["1"]),
            // INTERSECT first, the others from left to right.
            ("SELECT 1 UNION ALL SELECT 2 INTERSECT SELECT 3", &["1"]),
            (
                "SELECT 1 EXCEPT SELECT 1 UNION ALL SELECT 1 UNION ALL SELECT 1",
                &["1", "1"],
            ),
            ("SELECT 1 UNION ALL (SELECT 1 UNION SELECT 1)", &["1", "1"]),
            (
                "(SELECT n FROM a ORDER BY n DESC LIMIT 1) UNION ALL SELECT 9",
                &["2", "9"],
            ),
            // ORDER BY and LIMIT belong to the whole.
            (
                "SELECT n AS m FROM a UNION SELECT n FROM b ORDER BY m DESC LIMIT 2 OFFSET 1",
                &["2", "1"],
            ),
            // Numbers become the wider type everywhere.
            (
                "SELECT 1 AS x UNION SELECT 1.0 UNION ALL SELECT NULL UNION ALL SELECT 2.5",
                &["1", "NULL", "2.5"],
            ),
            (
                "SELECT x / 2 FROM (SELECT 1 AS x UNION SELECT 1.5) t",
                &["0.5", "0.75"],
            ),
            (
                "SELECT m FROM (SELECT n AS m FROM a UNION ALL SELECT n FROM b) x WHERE m > 2",
                &["3"],
            ),
            (
                "SELECT COUNT(*) FROM a WHERE n IN (SELECT n FROM b EXCEPT SELECT 3)",
                &["2"],
            ),
        ],
    );
    refuse(
        &mut db,
        &[
            ("SELECT n, s FROM a UNION SELECT n FROM b", "equally many"),
            ("SELECT s FROM a UNION SELECT n FROM b", "cannot be both"),
            ("SELECT 1 INTERSECT ALL SELECT 1", "not supported"),
            (
                "SELECT n FROM a UNION SELECT n FROM b ORDER BY s",
                "no column",
            ),
        ],
    );
}

#[test]
fn views_are_stored_queries() {
    let mut db = shop();
    let path = std::env::temp_dir().join(format!("gzsql-views-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut stored = Database::open(&path).unwrap();
    for db in [&mut db, &mut stored] {
        for sql in [
            "CREATE TABLE IF NOT EXISTS orders (id INT PRIMARY KEY, user_id INT,
                total DECIMAL(10, 2), day DATE)",
            "CREATE VIEW large AS SELECT * FROM orders WHERE total > 8; -- a note",
            "CREATE VIEW sums (who, amount) AS SELECT user_id, SUM(total) FROM large
                GROUP BY user_id",
        ] {
            db.execute(sql).unwrap();
        }
    }
    drop(stored);
    let mut stored = Database::open(&path).unwrap();
    assert_eq!(
        stored.views()["large"].sql,
        "SELECT * FROM orders WHERE total > 8"
    );
    assert_eq!(query(&mut stored, "SELECT * FROM sums").len(), 0);
    drop(stored);
    std::fs::remove_file(&path).unwrap();

    let sums = "SELECT who, amount FROM sums ORDER BY who";
    assert_eq!(query(&mut db, sums), ["1 30.00", "3 20.00"]);
    // A view sees later changes.
    db.execute("INSERT INTO orders (id, user_id, total) SELECT id + 10, 3, total FROM large")
        .unwrap();
    assert_eq!(query(&mut db, sums), ["1 30.00", "3 70.00"]);
    // Also those of an open transaction, and it can be undone itself.
    db.execute("BEGIN").unwrap();
    db.execute("DROP VIEW sums").unwrap();
    db.execute("DELETE FROM orders").unwrap();
    assert_eq!(query(&mut db, "SELECT COUNT(*) FROM large"), ["0"]);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(query(&mut db, sums).len(), 2);

    refuse(
        &mut db,
        &[
            ("CREATE VIEW large AS SELECT 1", "already exists"),
            ("CREATE VIEW users AS SELECT 1", "already exists"),
            ("CREATE TABLE large (a INT)", "already exists"),
            ("CREATE VIEW v AS SELECT nothing FROM users", "no column"),
            ("CREATE VIEW v AS SELECT $1", "cannot have parameters"),
            ("CREATE VIEW v (a) AS SELECT 1, 2", "1 names for 2"),
            ("INSERT INTO large VALUES (1)", "is a view"),
            ("DELETE FROM large", "is a view"),
            ("UPDATE large SET id = 1", "is a view"),
            ("DROP TABLE large", "is a view"),
            ("ALTER TABLE large ADD a INT", "is a view"),
            ("CREATE INDEX i ON large (id)", "is a view"),
            ("DROP VIEW users", "is a table"),
            ("DROP VIEW nothing", "no table"),
        ],
    );
    let skipped = |db: &mut Database, sql| matches!(db.execute(sql), Ok(Output::Skipped(_)));
    assert!(skipped(
        &mut db,
        "CREATE VIEW IF NOT EXISTS large AS SELECT 1"
    ));
    assert!(skipped(&mut db, "DROP VIEW IF EXISTS nothing"));

    // What a view needs may go away. Then the view says so.
    db.execute("ALTER TABLE orders DROP total").unwrap();
    refuse(
        &mut db,
        &[("SELECT * FROM sums", "view \"large\": no column \"total\"")],
    );
    db.execute("DROP VIEW sums").unwrap();
    db.execute("DROP VIEW large").unwrap();
    assert!(db.views().is_empty());
}

#[test]
fn a_view_cannot_lead_to_itself() {
    let mut db = database(&[
        "CREATE TABLE t (a INT)",
        "CREATE VIEW v AS SELECT * FROM t",
        "DROP TABLE t",
    ]);
    refuse(
        &mut db,
        &[("CREATE VIEW t AS SELECT * FROM v", "nested too deeply")],
    );
    // Each one uses the one before it twice, which must not take 2^45 steps.
    // The server and the program have a larger stack than a test.
    let size = gzsql::server::STACK_SIZE;
    std::thread::scope(|scope| {
        let work = || {
            let mut db = database(&[
                "CREATE TABLE t (a INT)",
                "CREATE VIEW v0 AS SELECT * FROM t",
            ]);
            for i in 1..45 {
                let last = i - 1;
                db.execute(&format!(
                    "CREATE VIEW v{i} AS SELECT x.a FROM v{last} x JOIN v{last} y ON x.a = y.a"
                ))
                .unwrap();
            }
            db.execute("INSERT INTO t VALUES (1), (2)").unwrap();
            assert_eq!(query(&mut db, "SELECT * FROM v44 WHERE a = 2"), ["2"]);
            assert!(query(&mut db, "EXPLAIN SELECT * FROM v44").len() < 300);
        };
        let builder = std::thread::Builder::new().stack_size(size);
        builder.spawn_scoped(scope, work).unwrap();
    });
}

#[test]
fn window_functions() {
    let mut db = database(&[
        "CREATE TABLE t (g TEXT, n INT, d DECIMAL)",
        "INSERT INTO t VALUES ('a', 1, 1.5), ('b', 5, 2), ('a', 3, NULL), ('a', 3, 4), ('b', 2, 1)",
    ]);
    let mut window = |call: &str, wanted: &str| {
        let sql = format!("SELECT {call} FROM t ORDER BY g, n, d");
        assert_eq!(query(&mut db, &sql).join(" "), wanted, "{call}");
    };
    // In this order: a1, a3 (NULL), a3 (4), b2, b5.
    window("ROW_NUMBER() OVER (ORDER BY g, n, d)", "1 2 3 4 5");
    window(
        "ROW_NUMBER() OVER (PARTITION BY g ORDER BY n DESC, d)",
        "3 1 2 2 1",
    );
    window("RANK() OVER (ORDER BY n)", "1 3 3 2 5");
    window("DENSE_RANK() OVER (ORDER BY n)", "1 3 3 2 4");
    window("NTILE(2) OVER (ORDER BY g, n, d)", "1 1 1 2 2");
    window("NTILE(9) OVER (ORDER BY g, n, d)", "1 2 3 4 5");
    window(
        "LAG(n) OVER (PARTITION BY g ORDER BY n, d)",
        "NULL 1 3 NULL 2",
    );
    window("LEAD(n, 2, -1) OVER (ORDER BY g, n, d)", "3 2 5 -1 -1");
    window("LAG(n, -1, 0.5) OVER (ORDER BY g, n, d)", "3 3 2 5 0.5");
    window(
        "FIRST_VALUE(n) OVER (PARTITION BY g ORDER BY n DESC)",
        "3 3 3 5 5",
    );
    // Without ROWS, equal rows are seen together.
    window(
        "LAST_VALUE(d) OVER (PARTITION BY g ORDER BY n)",
        "1.5 4 4 1 2",
    );
    window("SUM(n) OVER ()", "14 14 14 14 14");
    window("SUM(n) OVER (PARTITION BY g)", "7 7 7 7 7");
    window("SUM(n) OVER (ORDER BY n)", "1 9 9 3 14");
    window("COUNT(*) OVER (ORDER BY n)", "1 4 4 2 5");
    window("COUNT(d) OVER (PARTITION BY g ORDER BY n, d)", "1 1 2 1 2");
    window("MAX(d) OVER (ORDER BY g, n, d)", "1.5 1.5 4 4 4");
    window(
        "SUM(n) OVER (ORDER BY g, n, d ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)",
        "4 7 8 10 7",
    );
    window(
        "SUM(n) OVER (ORDER BY g, n, d ROWS 1 PRECEDING)",
        "1 4 6 5 7",
    );
    window(
        "SUM(n) OVER (ORDER BY g, n, d ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING)",
        "14 13 10 7 5",
    );
    // Nobody is two rows away from the first or the last one.
    window(
        "COUNT(*) OVER (ORDER BY g, n, d ROWS BETWEEN 3 PRECEDING AND 2 PRECEDING)",
        "0 0 1 2 2",
    );
    window(
        "MIN(n) OVER (ORDER BY g, n, d ROWS BETWEEN 2 FOLLOWING AND 1 FOLLOWING)",
        "NULL NULL NULL NULL NULL",
    );
    window("n - SUM(n) OVER (PARTITION BY g) / 7", "0 2 2 1 4");

    check(
        &mut db,
        &[
            // They see the groups, and the rows before DISTINCT and LIMIT.
            (
                "SELECT g, SUM(n), SUM(SUM(n)) OVER (ORDER BY g) FROM t GROUP BY g",
                &["a 7 7", "b 7 14"],
            ),
            (
                "SELECT DISTINCT g, COUNT(*) OVER (PARTITION BY g) FROM t ORDER BY g",
                &["a 3", "b 2"],
            ),
            (
                "SELECT n FROM t ORDER BY SUM(n) OVER (PARTITION BY g, n), n LIMIT 2",
                &["1", "2"],
            ),
            ("SELECT COUNT(*) OVER () FROM t LIMIT 1", &["5"]),
            (
                "SELECT * FROM (SELECT *, ROW_NUMBER() OVER (PARTITION BY g ORDER BY n DESC) AS r
                    FROM t) x WHERE r = 1 AND g = 'b'",
                &["b 5 2 1"],
            ),
            // A condition from outside must not hide rows from the function.
            (
                "SELECT s FROM (SELECT n, SUM(n) OVER () AS s FROM t) x WHERE n = 1",
                &["14"],
            ),
            ("SELECT RANK() OVER (ORDER BY n) FROM t WHERE n > 9", &[]),
        ],
    );
    refuse(
        &mut db,
        &[
            (
                "SELECT 1 FROM t WHERE RANK() OVER () = 1",
                "only be used in SELECT",
            ),
            (
                "SELECT g FROM t GROUP BY g HAVING RANK() OVER () = 1",
                "only be used in",
            ),
            (
                "SELECT SUM(RANK() OVER ()) OVER () FROM t",
                "not inside another",
            ),
            ("SELECT RANK() FROM t", "expected OVER"),
            ("SELECT RANK(n) OVER () FROM t", "cannot have 1 values"),
            ("SELECT LAG(n, 'x') OVER () FROM t", "needs INT"),
            ("SELECT LAG(n, 1, 'x') OVER () FROM t", "cannot give both"),
            ("SELECT SUM(g) OVER () FROM t", "needs a number"),
            ("SELECT NTILE(0) OVER () FROM t", "above 0"),
            ("SELECT COUNT(DISTINCT n) OVER () FROM t", "DISTINCT"),
            (
                "SELECT n, RANK() OVER (ORDER BY n) FROM t GROUP BY g",
                "must be in GROUP BY",
            ),
            ("SELECT SUM(n) OVER (RANGE CURRENT ROW) FROM t", "ROWS"),
        ],
    );
}

#[test]
fn changes_can_use_queries() {
    let mut db = shop();
    for (sql, count) in [
        (
            "INSERT INTO orders SELECT id + 100, id, id, NULL FROM users WHERE id > 2",
            2,
        ),
        (
            "INSERT INTO orders (id, total) VALUES ((SELECT MAX(id) + 1 FROM orders), 1)",
            1,
        ),
        // The query sees the table as it was.
        (
            "INSERT INTO orders (id, total) SELECT id + 1000, total FROM orders",
            8,
        ),
        (
            "DELETE FROM orders WHERE id > (SELECT COUNT(*) FROM orders) + 900",
            8,
        ),
        (
            "UPDATE orders SET total = (SELECT SUM(total) FROM orders WHERE id < 3) WHERE id < 4",
            3,
        ),
        (
            "UPDATE users SET name = name || (SELECT COUNT(*) FROM orders WHERE user_id = users.id)",
            4,
        ),
        (
            "DELETE FROM users WHERE id NOT IN (SELECT user_id FROM orders WHERE user_id > 0)",
            0,
        ),
    ] {
        let changed = match db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}")) {
            Output::Inserted(n) | Output::Updated(n) | Output::Deleted(n) => n,
            other => panic!("{other:?}"),
        };
        assert_eq!(changed, count, "{sql}");
    }
    check(
        &mut db,
        &[
            (
                "SELECT total FROM orders WHERE id < 4",
                &["30.00", "30.00", "30.00"],
            ),
            (
                "SELECT name FROM users",
                &["Aysel2", "Orxan1", "Leyla2", "Nigar1"],
            ),
            ("SELECT MAX(id) FROM orders", &["105"]),
            (
                "INSERT INTO users (id) SELECT 9 RETURNING id, (SELECT COUNT(*) FROM users)",
                &["9 4"],
            ),
        ],
    );
    refuse(
        &mut db,
        &[
            ("INSERT INTO users SELECT 1", "expected 3 values, got 1"),
            (
                "INSERT INTO users (id) SELECT name FROM users",
                "is INT, got TEXT",
            ),
            (
                "INSERT INTO users (id) SELECT 50 UNION ALL SELECT 50",
                "already has a row",
            ),
        ],
    );
    assert_eq!(query(&mut db, "SELECT COUNT(*) FROM users"), ["5"]);
}

#[test]
fn conditions_reach_the_tables_inside() {
    let rows: Vec<String> = (0..5000).map(|i| format!("({i}, {})", i % 100)).collect();
    let mut db = database(&[
        "CREATE TABLE t (id INT PRIMARY KEY, n INT)",
        &format!("INSERT INTO t VALUES {}", rows.join(",")),
        "CREATE VIEW v AS SELECT id AS a, n FROM t",
        "CREATE VIEW u AS SELECT a FROM v UNION ALL SELECT id FROM t",
    ]);
    for (sql, count) in [
        ("SELECT * FROM v WHERE a = 70", 1),
        (
            "SELECT * FROM (SELECT * FROM v WHERE n < 50) x WHERE a < 70",
            50,
        ),
        ("SELECT * FROM u WHERE a = 70.0", 2),
        ("SELECT * FROM t WHERE id = (SELECT MAX(n) FROM t)", 1),
        (
            "SELECT * FROM t WHERE id IN (SELECT n FROM t WHERE id < 30)",
            30,
        ),
        (
            "SELECT * FROM t WHERE id IN (SELECT n FROM t WHERE id < 0)",
            0,
        ),
        (
            "SELECT * FROM t x LEFT JOIN v ON v.a = 5 AND x.id = 3 WHERE x.id < 4",
            4,
        ),
    ] {
        let before = db.pages_read();
        assert_eq!(query(&mut db, sql).len(), count, "{sql}");
        let uses_index = query(&mut db, &format!("EXPLAIN {sql}"))
            .iter()
            .any(|line| line.contains("index"));
        assert!(uses_index, "{sql}");
        assert!(db.pages_read() - before < 2500, "{sql}");
    }
    // A query for each row finds its rows by an index, or makes its own.
    for column in ["id", "n"] {
        let before = db.pages_read();
        let sql = format!(
            "SELECT COUNT(*) FROM t WHERE EXISTS (SELECT 1 FROM t x WHERE x.{column} = t.id + 50)"
        );
        let wanted = if column == "id" { "4950" } else { "50" };
        assert_eq!(query(&mut db, &sql), [wanted]);
        assert!(db.pages_read() - before < 200_000, "{column}");
    }
}

/// The same question asked in several ways must have the same answer, with and
/// without indexes.
#[test]
fn different_ways_lead_to_the_same_rows() {
    let mut random = random(99);
    for round in 0..40 {
        let mut db = database(&[
            "CREATE TABLE a (id INT, x INT)",
            "CREATE TABLE b (id INT, y INT)",
            "CREATE VIEW va AS SELECT id AS k, x + 0 AS x FROM a",
            "CREATE VIEW vb AS SELECT * FROM b",
        ]);
        if round % 2 == 0 {
            db.execute("CREATE INDEX i1 ON b (y)").unwrap();
            db.execute("CREATE INDEX i2 ON a (x)").unwrap();
        }
        for table in ["a", "b"] {
            for id in 0..random(30) {
                let value = match random(9) {
                    0 => "NULL".to_string(),
                    n => n.to_string(),
                };
                let sql = format!("INSERT INTO {table} VALUES ({id}, {value})");
                db.execute(&sql).unwrap();
            }
        }
        let limit = random(25);
        for ways in [
            vec![
                format!("SELECT id FROM a WHERE x IN (SELECT y FROM b WHERE id < {limit})"),
                format!(
                    "SELECT id FROM a WHERE EXISTS
                        (SELECT 1 FROM b WHERE b.y = a.x AND b.id < {limit})"
                ),
                format!(
                    "SELECT DISTINCT a.id FROM a JOIN (SELECT * FROM vb WHERE id < {limit}) b
                        ON b.y = a.x"
                ),
                format!(
                    "SELECT k FROM va WHERE
                        (SELECT COUNT(*) FROM vb WHERE vb.y = va.x AND vb.id < {limit}) > 0"
                ),
                format!(
                    "WITH w AS (SELECT y FROM b WHERE id < {limit} INTERSECT SELECT x FROM a)
                        SELECT id FROM a WHERE x IN (SELECT y FROM w)"
                ),
            ],
            vec![
                "SELECT id, (SELECT COUNT(*) FROM b WHERE b.y < a.x) FROM a".to_string(),
                "SELECT a.id, COUNT(b.id) FROM a LEFT JOIN b ON b.y < a.x GROUP BY a.id".into(),
                "SELECT k, (SELECT COUNT(*) FROM vb WHERE y < va.x) FROM va".into(),
            ],
            vec![
                "SELECT x, id FROM a WHERE id = (SELECT MAX(id) FROM a z WHERE z.x = a.x)"
                    .to_string(),
                "SELECT x, MAX(id) FROM a WHERE x IS NOT NULL GROUP BY x".into(),
                "SELECT x, id FROM (SELECT *, RANK() OVER (PARTITION BY x ORDER BY id DESC) AS r
                    FROM a) s WHERE r = 1 AND x > 0"
                    .into(),
            ],
            vec![
                format!(
                    "SELECT x FROM a WHERE x < {limit} UNION SELECT y FROM b WHERE y < {limit}"
                ),
                format!(
                    "SELECT z FROM (SELECT x AS z FROM a UNION ALL SELECT y FROM b) s
                        WHERE z < {limit} GROUP BY z"
                ),
                format!(
                    "SELECT * FROM (SELECT x FROM va UNION SELECT y FROM vb) s WHERE x < {limit}"
                ),
            ],
        ] {
            let mut answers = BTreeMap::new();
            for sql in &ways {
                let mut rows = query(&mut db, sql);
                rows.sort();
                answers.entry(rows).or_insert(sql);
            }
            assert_eq!(answers.len(), 1, "round {round}: {answers:?}");
        }
    }
}

#[test]
fn deep_nesting_is_an_error() {
    let mut db = database(&[]);
    for (start, end) in [("(SELECT ", ")"), ("EXISTS (SELECT ", ")")] {
        let sql = format!("SELECT {}1{}", start.repeat(60), end.repeat(60));
        assert!(matches!(db.execute(&sql), Err(Error::Syntax(_))), "{start}");
    }
    let sql = format!("SELECT 1{}", " UNION ALL SELECT 1".repeat(10_000));
    assert_eq!(query(&mut db, &sql).len(), 10_001);
    let sql = format!("SELECT {} 1", "SUM(1) OVER (ORDER BY ".repeat(100_000));
    assert!(db.execute(&sql).is_err());
}

/// Version 0.8 knew no foreign keys and no views.
#[test]
fn opens_files_of_version_0_8() {
    let bytes = include_bytes!("files/version-0.8.gzsql");
    let mut db = Database::with_disk(Box::new(MemoryDisk(bytes.to_vec())), 100).unwrap();
    db.check().unwrap();
    for sql in [
        "CREATE TABLE parts (bill INT REFERENCES bills ON DELETE CASCADE)",
        "CREATE VIEW v AS SELECT data -> 'a' AS a FROM bills WHERE day IS NOT NULL",
        "INSERT INTO parts VALUES (1), (2)",
        "DELETE FROM bills WHERE id = 2",
    ] {
        db.execute(sql).unwrap();
    }
    assert_eq!(query(&mut db, "SELECT * FROM v"), ["[1]"]);
    assert_eq!(query(&mut db, "SELECT * FROM parts"), ["1"]);
    db.check().unwrap();
}
