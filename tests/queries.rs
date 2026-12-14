//! Joins, sorting, limits and the planner.

use std::io;

use gzsql::disk::Disk;
use gzsql::engine::{Database, Output, View};
use gzsql::error::Error;
use gzsql::parser::parse;
use gzsql::value::Value;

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

fn database(statements: &[&str]) -> Database {
    let mut db = Database::with_disk(Box::new(MemoryDisk::default()), 1000).unwrap();
    for sql in statements {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db
}

/// The result as text, one line per row.
fn query(db: &mut Database, sql: &str) -> Vec<String> {
    let statement = parse(sql).unwrap().unwrap();
    let described = db.describe(&statement, &[], View::Latest).unwrap();
    let described = described.columns.unwrap();
    match db.execute(sql) {
        Ok(Output::Rows { rows, columns }) => rows
            .iter()
            .inspect(|row| {
                // What network clients are told in advance must be true.
                assert!(
                    columns.iter().eq(described.iter().map(|(name, _)| name)),
                    "{sql}"
                );
                for (value, (_, data_type)) in row.iter().zip(&described) {
                    assert!(value.data_type().is_none_or(|t| t == *data_type), "{sql}");
                }
            })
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

fn shop() -> Database {
    database(&[
        "CREATE TABLE users (id INT, name TEXT)",
        "INSERT INTO users VALUES (1, 'Aysel'), (2, 'Orxan'), (3, 'Leyla')",
        "CREATE TABLE orders (user_id INT, total FLOAT)",
        "INSERT INTO orders VALUES (1, 50), (2, 99), (1, 20.5), (NULL, 7)",
    ])
}

#[test]
fn joins_tables() {
    let mut db = shop();
    let sql = "SELECT name, total FROM users u JOIN orders ON u.id = user_id ORDER BY total";
    assert_eq!(
        query(&mut db, sql),
        ["Aysel 20.5", "Aysel 50.0", "Orxan 99.0"]
    );

    let sql = "SELECT u.name, o.total FROM users u LEFT JOIN orders o ON o.user_id = u.id ORDER BY u.id, o.total";
    assert_eq!(
        query(&mut db, sql),
        ["Aysel 20.5", "Aysel 50.0", "Orxan 99.0", "Leyla NULL"]
    );

    // WHERE comes after the join: these are the users without orders.
    let sql = "SELECT name FROM users LEFT JOIN orders ON user_id = id WHERE user_id IS NULL";
    assert_eq!(query(&mut db, sql), ["Leyla"]);

    // A table can be joined with itself.
    let sql = "SELECT a.name, b.name FROM users a JOIN users b ON a.id < b.id ORDER BY a.id, b.id";
    assert_eq!(
        query(&mut db, sql),
        ["Aysel Orxan", "Aysel Leyla", "Orxan Leyla"]
    );

    // `*` gives the columns in the written order, whichever table is read first.
    let result = db.execute("SELECT * FROM orders JOIN users ON id = user_id WHERE id = 2");
    let Ok(Output::Rows { columns, rows }) = result else {
        panic!()
    };
    assert_eq!(columns, ["user_id", "total", "id", "name"]);
    assert_eq!(rows.len(), 1);
}

#[test]
fn sorts_and_limits() {
    let mut db = database(&[
        "CREATE TABLE t (id INT, a INT, b TEXT)",
        "INSERT INTO t VALUES (1, 2, 'x'), (2, NULL, 'y'), (3, 1, 'z'), (4, 2, 'a'), (5, -5, 'x')",
    ]);
    let mut check = |rest: &str, ids: &str| {
        let found = query(&mut db, &format!("SELECT id FROM t {rest}"));
        assert_eq!(found.join(""), ids, "{rest}");
    };
    check("ORDER BY a", "25314"); // NULL first, and equal rows keep their order
    check("ORDER BY a DESC", "14352");
    check("ORDER BY a DESC, b", "41352");
    check("ORDER BY a * a DESC, id DESC", "54132");
    check("ORDER BY b ASC LIMIT 2", "41");
    check("ORDER BY id LIMIT 2 OFFSET 2", "34");
    check("LIMIT 2", "12");
    check("LIMIT 2 OFFSET 4", "5");
    check("LIMIT 0", "");
    check("ORDER BY id LIMIT 5 OFFSET 99", "");
    check("WHERE a = 2 LIMIT 1 OFFSET 1", "4");
}

#[test]
fn a_limit_on_many_sorted_rows_is_exact() {
    let mut db = database(&["CREATE TABLE t (n INT, mixed INT)"]);
    let rows: Vec<String> = (0..10_000)
        .map(|i| format!("({i}, {})", i * 7919 % 10_000))
        .collect();
    db.execute(&format!("INSERT INTO t VALUES {}", rows.join(",")))
        .unwrap();
    // The best rows come first, last, and in between.
    for (order, wanted) in [
        ("n", ["500", "501", "502"]),
        ("n DESC", ["9499", "9498", "9497"]),
        ("mixed", ["500", "501", "502"]),
    ] {
        let column = order.split(' ').next().unwrap();
        let sql = format!("SELECT {column} FROM t ORDER BY {order} LIMIT 3 OFFSET 500");
        assert_eq!(query(&mut db, &sql), wanted, "{order}");
    }
}

#[test]
fn a_limit_stops_reading() {
    let mut db = database(&["CREATE TABLE t (n INT)"]);
    let rows = vec!["(1)"; 50_000].join(",");
    db.execute(&format!("INSERT INTO t VALUES {rows}")).unwrap();
    let before = db.pages_read();
    query(&mut db, "SELECT * FROM t LIMIT 3");
    assert!(db.pages_read() - before < 10);
}

/// 100 users and 20000 orders, both indexed.
fn big_shop() -> Database {
    let mut db = database(&[
        "CREATE TABLE users (id INT, name TEXT)",
        "CREATE TABLE orders (id INT, user_id INT, total FLOAT)",
        "CREATE INDEX users_id ON users (id)",
        "CREATE INDEX users_name ON users (name)",
        "CREATE INDEX orders_id ON orders (id)",
        "CREATE INDEX orders_user ON orders (user_id)",
    ]);
    let users: Vec<String> = (0..100).map(|i| format!("({i}, 'user{i}')")).collect();
    let orders: Vec<String> = (0..20_000)
        .map(|i| format!("({i}, {}, {i})", i % 100))
        .collect();
    db.execute(&format!("INSERT INTO users VALUES {}", users.join(",")))
        .unwrap();
    db.execute(&format!("INSERT INTO orders VALUES {}", orders.join(",")))
        .unwrap();
    db
}

#[test]
fn the_planner_picks_sensible_plans() {
    let mut db = big_shop();
    let mut check = |sql: &str, wanted: &[&str]| {
        let plan = query(&mut db, &format!("EXPLAIN SELECT * FROM {sql}"));
        assert_eq!(plan.len(), wanted.len(), "{sql}: {plan:?}");
        for (line, wanted) in plan.iter().zip(wanted) {
            assert!(line.starts_with(wanted), "{sql}: {plan:?}");
        }
    };
    check("orders", &["read orders: full scan (about"]);
    check("orders WHERE id = 5", &["read orders: index orders_id"]);
    check("orders WHERE id > 19000", &["read orders: index orders_id"]);
    // An index does not pay off when most rows match.
    check("orders WHERE id > 5000", &["read orders: full scan"]);
    check(
        "orders WHERE id = 5 AND user_id = 5",
        &["read orders: index orders_id"],
    );
    check(
        "orders WHERE total = 5 ORDER BY id",
        &["read orders: full scan", "sort"],
    );
    // Starts from the one user, although orders are written first.
    check(
        "orders o JOIN users u ON u.id = o.user_id WHERE u.name = 'user7'",
        &[
            "read u: index users_name",
            "join o: index orders_user for each row",
        ],
    );
    // All rows are needed, so looking up each one would be slower.
    check(
        "users u JOIN orders o ON u.id = o.user_id",
        &["read o: full scan", "join u: full scan, then hash table"],
    );
    // A LEFT JOIN keeps the written order.
    check(
        "orders o LEFT JOIN users u ON u.id = o.user_id WHERE o.id = 3",
        &[
            "read o: index orders_id",
            "left join u: index users_id for each row",
        ],
    );
    check("users a JOIN users b ON a.id < b.id", &["read", "join"]);
}

#[test]
fn a_selective_join_reads_few_pages() {
    let mut db = big_shop();
    let sql = "SELECT * FROM orders o JOIN users u ON u.id = o.user_id WHERE o.id = 777";
    let before = db.pages_read();
    assert_eq!(query(&mut db, sql), ["777 77 777.0 77 user77"]);
    let middle = db.pages_read();
    query(&mut db, "SELECT * FROM orders");
    let (join, scan) = (middle - before, db.pages_read() - middle);
    // Most of these are the planner's estimates; they do not grow with the data.
    assert!(join < 130 && join < scan, "{join} {scan}");
}

#[test]
fn join_keys_of_different_types_match() {
    let mut db = database(&[
        "CREATE TABLE i (n INT)",
        "CREATE TABLE f (x FLOAT)",
        "CREATE INDEX i_n ON i (n)",
        "CREATE INDEX f_x ON f (x)",
        "INSERT INTO i VALUES (1), (2), (9007199254740993)",
        "INSERT INTO f VALUES (1.0), (2.5), (9007199254740992.0)",
    ]);
    // Compared as FLOAT, so the two large numbers are equal.
    for sql in [
        "SELECT n FROM i JOIN f ON n = x ORDER BY n",
        "SELECT n FROM f LEFT JOIN i ON n = x WHERE n > 0 ORDER BY n",
        "SELECT n FROM i LEFT JOIN f ON n = x WHERE x > 0 ORDER BY n",
    ] {
        assert_eq!(query(&mut db, sql), ["1", "9007199254740993"], "{sql}");
    }
    // An index on INT cannot be searched for a FLOAT, however tempting it is.
    let rows: Vec<String> = (10..5000).map(|n| format!("({n})")).collect();
    db.execute(&format!("INSERT INTO i VALUES {}", rows.join(",")))
        .unwrap();
    let sql = "SELECT n FROM f LEFT JOIN i ON n = x ORDER BY n";
    assert_eq!(query(&mut db, sql), ["NULL", "1", "9007199254740993"]);
    // Text is cut in hash and index keys, but compared in full.
    let long = "x".repeat(300);
    let mut db = database(&[
        "CREATE TABLE a (s TEXT)",
        "CREATE TABLE b (s TEXT)",
        &format!("INSERT INTO a VALUES ('{long}1'), ('{long}2')"),
        &format!("INSERT INTO b VALUES ('{long}2'), ('{long}3')"),
    ]);
    let sql = "SELECT a.s FROM a JOIN b ON a.s = b.s";
    assert_eq!(query(&mut db, sql), [format!("{long}2")]);
}

#[test]
fn counts_and_sums() {
    let mut db = database(&[
        "CREATE TABLE t (a INT, f FLOAT, s TEXT)",
        "INSERT INTO t VALUES (1, 0.5, 'b'), (2, NULL, 'a'), (NULL, 2.5, NULL), (4, 3, 'c')",
    ]);
    let mut check = |sql: &str, wanted: &[&str]| assert_eq!(query(&mut db, sql), wanted, "{sql}");
    // NULL is left out everywhere except in COUNT(*).
    check("SELECT COUNT(*), COUNT(a), COUNT(s) FROM t", &["4 3 3"]);
    check(
        "SELECT SUM(a), SUM(f), AVG(a), AVG(f) FROM t",
        &["7 6.0 2.3333333333333335 2.0"],
    );
    check(
        "SELECT MIN(a), MAX(a), MIN(s), MAX(s), MAX(f) FROM t",
        &["1 4 a c 3.0"],
    );
    check(
        "SELECT SUM(a * 2) + COUNT(*) * 10 FROM t WHERE a > 1",
        &["32"],
    );
    // Without rows there is still one answer, unless there is a GROUP BY.
    check(
        "SELECT COUNT(*), SUM(a), AVG(a), MIN(s) FROM t WHERE a > 9",
        &["0 NULL NULL NULL"],
    );
    check("SELECT a, COUNT(*) FROM t WHERE a > 9 GROUP BY a", &[]);
    check("SELECT COUNT(*) FROM t LIMIT 0", &[]);
    check("SELECT COUNT(*) FROM t HAVING COUNT(*) > 4", &[]);
    // Plain expressions and names for them.
    check(
        "SELECT a + 1, f * 2 AS twice FROM t ORDER BY twice DESC LIMIT 1",
        &["5 6.0"],
    );
}

#[test]
fn groups_rows() {
    let mut db = shop();
    let mut check = |sql: &str, wanted: &[&str]| assert_eq!(query(&mut db, sql), wanted, "{sql}");
    check(
        "SELECT user_id, COUNT(*), SUM(total) AS cem FROM orders GROUP BY user_id ORDER BY cem",
        &["NULL 1 7.0", "1 2 70.5", "2 1 99.0"],
    );
    check(
        "SELECT u.name, COUNT(o.total), MAX(total) FROM users u LEFT JOIN orders o ON o.user_id = u.id GROUP BY u.name ORDER BY u.name",
        &["Aysel 2 50.0", "Leyla 0 NULL", "Orxan 1 99.0"],
    );
    check(
        "SELECT user_id FROM orders GROUP BY user_id HAVING COUNT(*) > 1",
        &["1"],
    );
    check(
        "SELECT user_id FROM orders GROUP BY user_id ORDER BY SUM(total) DESC LIMIT 1",
        &["2"],
    );
    // Grouping by an expression, and using it inside a larger one.
    check(
        "SELECT (total > 30) AS big, COUNT(*) FROM orders GROUP BY total > 30 ORDER BY big",
        &["false 2", "true 2"],
    );
    check(
        "SELECT user_id + 1 + 1 FROM orders WHERE user_id = 2 GROUP BY user_id",
        &["4"],
    );
    // GROUP BY alone removes duplicates.
    check(
        "SELECT user_id FROM orders GROUP BY user_id ORDER BY user_id",
        &["NULL", "1", "2"],
    );

    let result = db.execute("SELECT user_id, COUNT(*), SUM(total) AS cem, total + 1 FROM orders GROUP BY user_id, total");
    let Ok(Output::Rows { columns, .. }) = result else {
        panic!()
    };
    assert_eq!(columns, ["user_id", "count", "cem", "expr"]);
    let plan = query(
        &mut db,
        "EXPLAIN SELECT COUNT(*) AS n FROM orders GROUP BY user_id ORDER BY n",
    );
    assert_eq!(plan[1..], ["group", "sort"]);
}

#[test]
fn groups_are_exact() {
    // Long texts with the same beginning, and the two zeros.
    let long = "x".repeat(300);
    let mut db = database(&[
        "CREATE TABLE t (s TEXT, f FLOAT)",
        &format!("INSERT INTO t VALUES ('{long}1', 0.0), ('{long}2', -0.0), ('{long}1', 1)"),
    ]);
    assert_eq!(
        query(&mut db, "SELECT COUNT(*) FROM t GROUP BY s"),
        ["2", "1"]
    );
    assert_eq!(
        query(&mut db, "SELECT COUNT(*) FROM t GROUP BY f"),
        ["2", "1"]
    );
}

#[test]
fn a_sum_is_out_of_range_only_at_the_end() {
    let max = i64::MAX;
    let mut db = database(&[
        "CREATE TABLE t (n INT, f FLOAT)",
        &format!("INSERT INTO t VALUES ({max}, 1e308), ({max}, 1e308), (-{max}, 1)"),
    ]);
    assert_eq!(query(&mut db, "SELECT SUM(n) FROM t"), [max.to_string()]);
    for sql in ["SELECT SUM(n) FROM t WHERE n > 0", "SELECT SUM(f) FROM t"] {
        assert!(matches!(db.execute(sql), Err(Error::Query(_))), "{sql}");
    }
}

#[test]
fn rejects_wrong_use_of_aggregates() {
    let mut db = shop();
    for sql in [
        "SELECT user_id, COUNT(*) FROM orders",
        "SELECT * FROM orders GROUP BY user_id",
        "SELECT total FROM orders GROUP BY user_id",
        "SELECT user_id FROM orders GROUP BY user_id ORDER BY total",
        "SELECT user_id FROM orders GROUP BY user_id HAVING total > 1",
        "SELECT user_id FROM orders WHERE COUNT(*) > 1",
        "SELECT SUM(COUNT(*)) FROM orders",
        "SELECT COUNT(*) FROM orders GROUP BY SUM(total)",
        "SELECT COUNT(*) FROM orders GROUP BY 1",
        "SELECT * FROM users JOIN orders ON COUNT(*) = 1",
        "SELECT SUM(name) FROM users",
        "UPDATE orders SET total = SUM(total)",
    ] {
        assert!(matches!(db.execute(sql), Err(Error::Query(_))), "{sql}");
    }
}

#[test]
fn random_groups_match_a_simple_model() {
    let mut seed = 77_u64;
    let mut random = move |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as usize
    };
    let show = |cell: Cell| cell.map_or("NULL".to_string(), |n| n.to_string());
    for round in 0..300 {
        let mut db = database(&["CREATE TABLE t (a INT, b INT, n INT)"]);
        let mut cell = |limit| (random(6) > 0).then(|| random(limit) as i64 - 3);
        let rows: Vec<[Cell; 3]> = (0..round).map(|_| [cell(6), cell(4), cell(100)]).collect();
        for row in &rows {
            let values = row.map(show).join(", ");
            db.execute(&format!("INSERT INTO t VALUES ({values})"))
                .unwrap();
        }
        let least = random(5) as i64;

        let mut groups: std::collections::BTreeMap<(Cell, Cell), Vec<Cell>> = Default::default();
        for [a, b, n] in &rows {
            groups.entry((*a, *b)).or_default().push(*n);
        }
        let wanted: Vec<String> = groups
            .iter()
            .filter(|(_, list)| list.len() as i64 > least)
            .map(|((a, b), list)| {
                let known: Vec<i64> = list.iter().copied().flatten().collect();
                let sum = (!known.is_empty()).then(|| known.iter().sum());
                let (min, max) = (known.iter().min().copied(), known.iter().max().copied());
                let cells = [
                    *a,
                    *b,
                    Some(list.len() as i64),
                    Some(known.len() as i64),
                    sum,
                    min,
                    max,
                ];
                cells.map(show).join(" ")
            })
            .collect();
        let sql = format!(
            "SELECT a, b, COUNT(*), COUNT(n), SUM(n), MIN(n), MAX(n) FROM t \
             GROUP BY a, b HAVING COUNT(*) > {least} ORDER BY a, b"
        );
        assert_eq!(query(&mut db, &sql), wanted, "round {round}");
    }
}

type Cell = Option<i64>;
/// SQL text and the same condition in Rust; `None` is unknown. The columns are
/// t0.a, t0.b, t1.a, t1.b, t2.a, t2.b.
type Test = (String, Box<dyn Fn(&[Cell]) -> Option<bool>>);

/// Random joins of three small tables, compared with trying every combination.
#[test]
fn random_joins_match_a_simple_model() {
    let mut seed = 2024_u64;
    let mut random = move |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as usize
    };
    let (mut lookups, mut hashes, mut not_empty) = (0, 0, 0);

    for round in 0..150 {
        let mut db = database(&[]);
        let mut tables: Vec<Vec<[Cell; 2]>> = Vec::new();
        for t in 0..3 {
            db.execute(&format!("CREATE TABLE t{t} (a INT, b INT)"))
                .unwrap();
            for column in ["a", "b"] {
                if random(2) == 0 {
                    let sql = format!("CREATE INDEX i{t}{column} ON t{t} ({column})");
                    db.execute(&sql).unwrap();
                }
            }
            let size = [0, 3, 12, 40, 40][random(5)];
            let mut cell = || (random(8) > 0).then(|| random(12) as i64);
            let rows: Vec<[Cell; 2]> = (0..size).map(|_| [cell(), cell()]).collect();
            for row in &rows {
                let [a, b] = row.map(|c| c.map_or("NULL".into(), |n| n.to_string()));
                db.execute(&format!("INSERT INTO t{t} VALUES ({a}, {b})"))
                    .unwrap();
            }
            tables.push(rows);
        }

        for _ in 0..20 {
            let (extra, filters) = (random(2), random(3));
            // A condition on the first `visible` tables.
            let mut test = |visible: usize| -> Test {
                let (x, y) = (random(visible * 2), random(visible * 2));
                let name = |c: usize| format!("t{}.{}", c / 2, ["a", "b"][c % 2]);
                let (p, q, n) = (name(x), name(y), random(12) as i64);
                let pair = move |r: &[Cell]| Some((r[x]?, r[y]?));
                match random(10) {
                    0..4 => (
                        format!("{p} = {q}"),
                        Box::new(move |r| pair(r).map(|(a, b)| a == b)),
                    ),
                    4 => (
                        format!("{p} < {q}"),
                        Box::new(move |r| pair(r).map(|(a, b)| a < b)),
                    ),
                    5 => (
                        format!("{p} = {q} + 1"),
                        Box::new(move |r| pair(r).map(|(a, b)| a == b + 1)),
                    ),
                    6 => (
                        format!("{p} = {n}"),
                        Box::new(move |r| r[x].map(|a| a == n)),
                    ),
                    7 => (
                        format!("{p} >= {n}"),
                        Box::new(move |r| r[x].map(|a| a >= n)),
                    ),
                    8 => (
                        format!("{p} IS NULL"),
                        Box::new(move |r| Some(r[x].is_none())),
                    ),
                    _ => (format!("{n} > 2"), Box::new(move |_| Some(n > 2))),
                }
            };
            let mut tests = |visible: usize, count: usize| -> Vec<Test> {
                (0..count).map(|_| test(visible)).collect()
            };
            let on = [tests(2, 1), tests(3, 1 + extra)];
            let filter = tests(3, filters);
            let left = [random(3) == 0, random(3) == 0];
            let text = |list: &[Test]| {
                let parts: Vec<&str> = list.iter().map(|(sql, _)| sql.as_str()).collect();
                parts.join(" AND ")
            };
            let passes =
                |list: &[Test], row: &[Cell]| list.iter().all(|(_, f)| f(row) == Some(true));

            let mut sql = "SELECT * FROM t0".to_string();
            let mut rows: Vec<Vec<Cell>> = tables[0].iter().map(|r| r.to_vec()).collect();
            for (i, on) in on.iter().enumerate() {
                let kind = if left[i] { "LEFT JOIN" } else { "JOIN" };
                sql += &format!(" {kind} t{} ON {}", i + 1, text(on));
                let mut joined = Vec::new();
                for row in &rows {
                    let partners = tables[i + 1].iter().map(|r| [&row[..], r].concat());
                    let before = joined.len();
                    joined.extend(partners.filter(|row| passes(on, row)));
                    if left[i] && joined.len() == before {
                        joined.push([&row[..], &[None, None]].concat());
                    }
                }
                rows = joined;
            }
            if !filter.is_empty() {
                sql += &format!(" WHERE {}", text(&filter));
            }
            rows.retain(|row| passes(&filter, row));

            let mut wanted: Vec<String> = rows
                .iter()
                .map(|row| {
                    let cells = row
                        .iter()
                        .map(|c| c.map_or("NULL".into(), |n| n.to_string()));
                    cells.collect::<Vec<String>>().join(" ")
                })
                .collect();
            let mut found = query(&mut db, &sql);
            let plan = query(&mut db, &format!("EXPLAIN {sql}")).join("; ");
            // Without ORDER BY the order is not promised.
            wanted.sort();
            found.sort();
            assert!(found == wanted, "round {round}: {sql}\n{plan}");
            lookups += usize::from(plan.contains("for each row"));
            hashes += usize::from(plan.contains("hash table"));
            not_empty += usize::from(!found.is_empty());
        }
    }
    // Make sure that the test really covers the different ways to join.
    assert!(
        lookups > 200 && hashes > 200 && not_empty > 500,
        "{lookups} {hashes} {not_empty}"
    );
}

#[test]
fn matches_lists_ranges_and_patterns() {
    let mut db = shop();
    for (condition, wanted) in [
        ("id IN (3, 1, 1)", "1 3"),
        ("id IN (2 - 1, 9.0)", "1"),
        ("id NOT IN (3, 1)", "2"),
        ("id NOT IN (3, NULL)", ""), // unknown for all others
        ("id IN (3, NULL)", "3"),
        ("NULL IN (1)", ""),
        ("id BETWEEN 2 AND 3", "2 3"),
        ("id BETWEEN 3 AND 2", ""),
        ("id NOT BETWEEN 2 AND 2.5", "1 3"),
        ("id NOT BETWEEN 2 AND NULL", "1"),
        ("name LIKE 'L%'", "3"),
        ("name LIKE '%e%' AND id < 3", "1"),
        ("name NOT LIKE '_____'", ""),
        ("name LIKE NULL", ""),
        (
            "CASE WHEN id = 1 THEN true WHEN id = 2 THEN NULL ELSE id = 3 END",
            "1 3",
        ),
    ] {
        let sql = format!("SELECT id FROM users WHERE {condition} ORDER BY id");
        assert_eq!(query(&mut db, &sql).join(" "), wanted, "{condition}");
    }
    for condition in [
        "id IN (1, 'x')",
        "name BETWEEN 1 AND 2",
        "id LIKE 'x'",
        "name LIKE '\\'",
        "CASE WHEN id THEN true END",
        "CASE id WHEN 'x' THEN true END",
        "CASE WHEN true THEN 1 ELSE 'x' END = 1",
    ] {
        let sql = format!("SELECT id FROM users WHERE {condition}");
        assert!(matches!(db.execute(&sql), Err(Error::Query(_))), "{sql}");
    }
}

#[test]
fn case_chooses_a_value() {
    let mut db = shop();
    let sql = "SELECT CASE name WHEN 'Aysel' THEN 1 WHEN 'Orxan' THEN 2.5 END FROM users";
    assert_eq!(query(&mut db, sql), ["1.0", "2.5", "NULL"]);
    // Only the chosen result is worked out.
    let sql = "SELECT CASE WHEN id = 1 THEN 0 ELSE 6 / (id - 1) END AS n FROM users ORDER BY n";
    assert_eq!(query(&mut db, sql), ["0", "3", "6"]);
    let sql = "SELECT CASE WHEN total > 30 THEN 'big' ELSE 'small' END AS size, \
               SUM(CASE WHEN user_id = 1 THEN 1 ELSE 0 END) FROM orders \
               GROUP BY CASE WHEN total > 30 THEN 'big' ELSE 'small' END ORDER BY size";
    assert_eq!(query(&mut db, sql), ["big 1", "small 1"]);
}

#[test]
fn distinct_removes_equal_rows() {
    let mut db = database(&[
        "CREATE TABLE t (a INT, b FLOAT)",
        "INSERT INTO t VALUES (2, 0.0), (1, 5), (2, -0.0), (NULL, 5), (1, 6), (NULL, 5)",
    ]);
    let mut rows = |sql: &str| query(&mut db, sql).join(", ");
    assert_eq!(rows("SELECT DISTINCT a FROM t"), "2, 1, NULL");
    assert_eq!(
        rows("SELECT DISTINCT a FROM t ORDER BY a DESC LIMIT 2"),
        "2, 1"
    );
    assert_eq!(rows("SELECT DISTINCT a FROM t LIMIT 1 OFFSET 1"), "1");
    assert_eq!(
        rows("SELECT DISTINCT * FROM t ORDER BY b, a"),
        "2 0.0, NULL 5.0, 1 5.0, 1 6.0"
    );
    assert_eq!(
        rows("SELECT DISTINCT a + 1 AS n FROM t ORDER BY n"),
        "NULL, 2, 3"
    );
    assert_eq!(
        rows("SELECT COUNT(DISTINCT a), COUNT(DISTINCT b), SUM(DISTINCT b), COUNT(b) FROM t"),
        "2 3 11.0 6"
    );
    assert_eq!(rows("SELECT DISTINCT COUNT(*) FROM t GROUP BY a"), "2");
    let sql = "SELECT DISTINCT a FROM t ORDER BY b";
    assert!(matches!(db.execute(sql), Err(Error::Query(_))));
}

/// Every condition must find the same rows with and without indexes.
#[test]
fn indexes_do_not_change_lists_ranges_and_patterns() {
    let mut seed = 31_u64;
    let mut random = move |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as usize
    };
    let create = "CREATE TABLE t (a INT, f FLOAT, s TEXT)";
    let mut plain = database(&[create]);
    let mut indexed = database(&[
        create,
        "CREATE INDEX i_a ON t (a)",
        "CREATE INDEX i_f ON t (f)",
        "CREATE INDEX i_s ON t (s)",
    ]);
    let letters = ["a", "b", "ə", "%", "_"];
    let mut rows = Vec::new();
    for _ in 0..4000 {
        let text: String = (0..random(6)).map(|_| letters[random(5)]).collect();
        let null = |value: String, n: usize| if n == 0 { "NULL".into() } else { value };
        rows.push(format!(
            "({}, {}, {})",
            null((random(400) as i64 - 200).to_string(), random(9)),
            null(format!("{:?}", random(800) as f64 / 2.0 - 200.0), random(9)),
            null(format!("'{text}'"), random(9)),
        ));
    }
    let insert = format!("INSERT INTO t VALUES {}", rows.join(","));
    plain.execute(&insert).unwrap();
    indexed.execute(&insert).unwrap();

    let mut used = 0;
    for round in 0..1500 {
        let mut condition = || {
            let column = ["a", "f"][random(2)];
            let mut number = || match random(12) {
                0 => "NULL".to_string(),
                1 => format!("{}.5", random(200)),
                2 => "a".into(),
                _ => (random(440) as i64 - 220).to_string(),
            };
            let (x, y, z) = (number(), number(), number());
            let not = ["", "", "", "NOT "][random(4)];
            match random(5) {
                0 => format!("{column} {not}IN ({x}, {y}, {z})"),
                1 => format!("{column} {not}BETWEEN {x} AND {y}"),
                2 => format!("{column} >= {x}"),
                _ => {
                    let signs = ["a", "b", "ə", "%", "_", r"\%", r"\_"];
                    let start: String = (0..2).map(|_| signs[random(3)]).collect();
                    let pattern: String = (0..random(4)).map(|_| signs[random(7)]).collect();
                    format!("s {not}LIKE '{start}{pattern}'")
                }
            }
        };
        let condition =
            [condition(), condition()].join([" AND ", " OR "][usize::from(round % 5 == 4)]);
        let sql = format!("SELECT * FROM t WHERE {condition}");
        assert_eq!(query(&mut indexed, &sql), query(&mut plain, &sql), "{sql}");
        let plan = query(&mut indexed, &format!("EXPLAIN {sql}"));
        used += usize::from(plan[0].contains("index"));
    }
    assert!(used > 500, "{used}");
}

#[test]
fn lists_ranges_and_prefixes_use_an_index() {
    let rows: Vec<String> = (0..5000).map(|i| format!("({i}, 'name{i}')")).collect();
    let mut db = database(&[
        "CREATE TABLE t (id INT PRIMARY KEY, s TEXT UNIQUE)",
        &format!("INSERT INTO t VALUES {}", rows.join(",")),
    ]);
    for (condition, count) in [
        ("id IN (4000, 9, 700, 9, NULL)", 3), // each row once
        ("id BETWEEN 70 AND 75", 6),
        ("id IN (1, 2, 3, 900) AND id BETWEEN 2 AND 50", 2),
        ("s LIKE 'name123%'", 11),
    ] {
        let before = db.pages_read();
        let found = query(&mut db, &format!("SELECT id FROM t WHERE {condition}"));
        let pages = db.pages_read() - before;
        assert_eq!(found.len(), count, "{condition}");
        assert!(pages < 60, "{condition}: {pages} pages");
    }
}
