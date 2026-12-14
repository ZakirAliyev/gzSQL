//! DECIMAL, DATE, TIMESTAMP, BLOB and JSON, and the functions.

mod common;

use gzsql::engine::{Database, Output, View};
use gzsql::error::Error;
use gzsql::parser::parse;
use gzsql::value::Value;

use common::MemoryDisk;

fn database(statements: &[&str]) -> Database {
    let mut db = Database::with_disk(Box::new(MemoryDisk::default()), 1000).unwrap();
    for sql in statements {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db
}

/// The result as text, one item per row. Also checks that the types told in
/// advance are the real ones.
fn query(db: &mut Database, sql: &str) -> Vec<String> {
    let statement = parse(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).unwrap();
    let described = db.describe(&statement, &[], View::Latest);
    let described = described
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .columns
        .unwrap();
    match db.run(statement) {
        Ok(Output::Rows { rows, .. }) => rows
            .iter()
            .inspect(|row| {
                for (value, (_, wanted)) in row.iter().zip(&described) {
                    let found = value.data_type();
                    assert!(
                        found.is_none_or(|t| t == *wanted),
                        "{sql}: {found:?} {wanted}"
                    );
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

fn check(db: &mut Database, expressions: &[(&str, &str)]) {
    for (expression, wanted) in expressions {
        let found = query(db, &format!("SELECT {expression}"));
        assert_eq!(found, [*wanted], "{expression}");
    }
}

fn refused(db: &mut Database, expressions: &[&str]) {
    for expression in expressions {
        let result = db.execute(&format!("SELECT {expression}"));
        assert!(
            matches!(result, Err(Error::Query(_))),
            "{expression}: {result:?}"
        );
    }
}

#[test]
fn text_functions() {
    let mut db = database(&[]);
    check(
        &mut db,
        &[
            ("LENGTH('Gəncə')", "5"),
            ("LENGTH('\\x00ff'::BLOB)", "2"),
            ("UPPER('gəncə')", "GƏNCƏ"),
            ("LOWER('GƏNCƏ')", "gəncə"),
            ("'[' || TRIM('  a b ') || ']'", "[a b]"),
            ("LTRIM('xxaxx', 'x') || RTRIM('xyaxy', 'yx')", "axxxya"),
            ("SUBSTR('Gəncə', 2, 3)", "ənc"),
            ("SUBSTRING('Gəncə', 4)", "cə"),
            (
                "'[' || SUBSTR('abc', -1, 3) || SUBSTR('abc', 9) || ']'",
                "[a]",
            ),
            ("SUBSTR('abc', 2, 9223372036854775807)", "bc"),
            ("LEFT('Gəncə', 2) || RIGHT('Gəncə', 2)", "Gəcə"),
            ("LEFT('abcd', -1) || RIGHT('abcd', -1)", "abcbcd"),
            (
                "'[' || LEFT('abc', -9) || RIGHT('abc', -9) || LEFT('abc', 0) || ']'",
                "[]",
            ),
            (
                "RIGHT('abc', -9223372036854775808) || LEFT('abc', 99)",
                "abc",
            ),
            ("REPLACE('a-b-c', '-', '+')", "a+b+c"),
            ("REPLACE('abc', '', 'x')", "abc"),
            ("STRPOS('Gəncə', 'cə')", "4"),
            ("STRPOS('abc', 'x')", "0"),
            ("LPAD('7', 3, '0') || RPAD('ab', 5, 'xy')", "007abxyx"),
            (
                "LPAD('abcdef', 3) || RPAD('abcdef', -1) || LPAD('a', 3, '')",
                "abca",
            ),
            ("CONCAT('a', NULL, 1, 2.50, true)", "a12.50true"),
            ("'a' || NULL", "NULL"),
            ("'n: ' || 5 || ' ' || DATE '2026-12-14'", "n: 5 2026-12-14"),
            ("UPPER(NULL)", "NULL"),
        ],
    );
    refused(
        &mut db,
        &[
            "UPPER(5)",
            "UPPER()",
            "UPPER('a', 'b')",
            "SUBSTR('abc', 1, -1)",
            "SUBSTR('abc', 'b')",
            "LPAD('a', 9999999999)",
            "1 || 2",
        ],
    );
}

#[test]
fn number_functions_and_exact_decimals() {
    let mut db = database(&[]);
    check(
        &mut db,
        &[
            ("0.1 + 0.2 = 0.3", "true"),
            ("1e-1 + 2e-1 = 3e-1", "false"), // FLOAT is not exact
            ("19.99 * 3", "59.97"),
            ("10 / 4.0", "2.5"),
            ("10 / 3.0", "3.3333333333333333"),
            ("7 / 2", "3"),
            ("-7 % 3", "-1"),
            ("7.5 % 2", "1.5"),
            ("-9223372036854775808 % -1", "0"),
            ("1.5 + 1e0", "2.5"),
            ("9223372036854775807 + 1.0", "9223372036854775808.0"),
            ("NULL + 1.5", "NULL"),
            ("-(2 + 3)", "-5"),
            ("- -2", "2"),
            ("1.50 = 1.5", "true"),
            ("1 < 1.01 AND 1.01 < 2", "true"),
            ("1.5 = 15e-1", "true"),
            ("ABS(-5) + ABS(5)", "10"),
            ("ABS(-1.50)", "1.50"),
            ("ROUND(2.5)", "3"),
            ("ROUND(-19.995, 2)", "-20.00"),
            ("ROUND(1.005e0, 2)", "1.01"),
            ("ROUND(1250, -2)", "1300"),
            ("ROUND(1e300, 2) = 1e300", "true"),
            ("ROUND(1e-300, 2)", "0.0"),
            ("CONCAT(FLOOR(-1.5), CEIL(-1.5), FLOOR(2))", "-2-12"),
            ("FLOOR(-15e-1)", "-2.0"),
            ("SQRT(16)", "4.0"),
            ("POWER(2, 0.5) = SQRT(2)", "true"),
            ("COALESCE(NULL, NULL, 3, 1 / 0)", "3"),
            ("COALESCE(NULL, 1, 2.5)", "1"),
            ("COALESCE(NULL, NULL)", "NULL"),
            ("NULLIF(5, 5.0)", "NULL"),
            ("NULLIF(5, NULL)", "5"),
            ("GREATEST(1, 2.5, NULL) + LEAST(3, 2)", "4.5"),
            ("GREATEST('a', 'ə', 'b')", "ə"),
        ],
    );
    refused(
        &mut db,
        &[
            "1.5 / 0",
            "1.5 % 0.0",
            "1e0 % 0",
            "ABS(-9223372036854775808)",
            "ABS('a')",
            "SQRT(-1)",
            "POWER(10, 400)",
            "ROUND(9223372036854775807, -1)",
            "ROUND(1.5, 1.5)",
            "COALESCE(1, 'a')",
            "COALESCE()",
            "NULLIF(1, 'a')",
            "99999999999999999999999999999999999999 + 1",
            "-'a'",
        ],
    );
}

#[test]
fn casts() {
    let mut db = database(&[]);
    check(
        &mut db,
        &[
            ("CAST('12' AS INT) + 1", "13"),
            ("'12.345'::DECIMAL(10, 2)", "12.35"),
            ("2.5::INT", "3"),
            ("5::TEXT || 'a'", "5a"),
            ("TIMESTAMP '2026-12-14T10:00+04:00'", "2026-12-14 06:00:00"),
            ("NOW()::DATE = CURRENT_DATE", "true"),
            ("CURRENT_TIMESTAMP = NOW()", "true"),
            ("NULL::INT", "NULL"),
            ("'5'::INT::FLOAT::TEXT", "5.0"),
            ("true::INT", "1"),
            ("JSON '[2, 1]' = '[2,1]'", "true"),
        ],
    );
    refused(
        &mut db,
        &[
            "'x'::INT",
            "'2026-02-30'::DATE",
            "true::DATE",
            "DATE '2026-12-14'::INT",
            "100::DECIMAL(4, 2)",
            "'{'::JSON",
        ],
    );
}

#[test]
fn dates_and_times() {
    let mut db = database(&[]);
    check(
        &mut db,
        &[
            ("DATE '2026-12-14' + 30", "2027-01-13"),
            ("7 + DATE '2026-12-14' - 14", "2026-12-07"),
            ("DATE '2027-01-01' - DATE '2026-01-01'", "365"),
            ("DATE '2027-01-01' - DATE '2026-12-30' + 1", "3"),
            ("DATE '2026-12-14' = '2026-12-14'", "true"),
            ("DATE '2026-12-14' < '2026-12-14 08:00'", "true"),
            (
                "DATE '2026-12-14' < TIMESTAMP '2026-12-14 00:00:01'",
                "true",
            ),
            (
                "'2026-12-20' BETWEEN DATE '2026-12-14' AND DATE '2026-12-31'",
                "true",
            ),
            (
                "EXTRACT(YEAR FROM DATE '2026-12-14') * 100 + EXTRACT(month FROM DATE '2026-12-14')",
                "202612",
            ),
            ("EXTRACT(HOUR FROM '2026-12-14 10:45')", "10"),
            ("DATE_TRUNC('month', DATE '2026-12-14')", "2026-12-01"),
            (
                "DATE_TRUNC('hour', '2026-12-14 10:45:30')",
                "2026-12-14 10:00:00",
            ),
            ("DATE_ADD('month', 1, DATE '2026-01-31')", "2026-02-28"),
            (
                "DATE_ADD('minute', -30, TIMESTAMP '2026-12-14')",
                "2026-12-13 23:30:00",
            ),
            (
                "DATE_DIFF('day', DATE '2026-12-14', '2026-12-25 12:00')",
                "11",
            ),
            ("DATE_DIFF('year', '2000-05-20', '2026-05-19')", "25"),
            (
                "COALESCE(NULL, DATE '2026-12-14', '2026-01-01')",
                "2026-12-14",
            ),
            ("GREATEST(DATE '2026-12-14', '2027-01-01')", "2027-01-01"),
            (
                "CASE WHEN true THEN DATE '2026-12-14' ELSE NOW() END",
                "2026-12-14 00:00:00",
            ),
        ],
    );
    refused(
        &mut db,
        &[
            "DATE '2026-12-14' + 1.5",
            "DATE '2026-12-14' * 2",
            "5 - DATE '2026-12-14'",
            "DATE '2026-12-14' + DATE '2026-12-14'",
            "DATE '9999-12-31' + 1",
            "DATE '2026-12-14' + 9223372036854775807",
            "NOW() + 1",
            "NOW() = 5",
            "DATE '2026-12-14' = 'tomorrow'",
            "DATE_TRUNC('century', NOW())",
            "DATE_TRUNC('hour', DATE '2026-12-14')",
            "DATE_ADD('year', 9000, NOW())",
            "EXTRACT(YEAR FROM 5)",
        ],
    );
}

#[test]
fn json_documents() {
    let mut db = database(&[
        "CREATE TABLE t (id INT, j JSON)",
        r#"INSERT INTO t VALUES
            (1, '{"name": "Aysel", "age": 30, "tags": ["a", "b"], "x": null}'),
            (2, '{"age": 25.50, "name": "Orxan", "home": {"city": "Bakı"}}'),
            (3, '[1, 2]'), (4, NULL)"#,
    ]);
    let mut rows = |sql: &str| query(&mut db, sql).join(", ");
    assert_eq!(
        rows("SELECT j ->> 'name' FROM t"),
        "Aysel, Orxan, NULL, NULL"
    );
    assert_eq!(rows("SELECT j -> 'name' FROM t WHERE id = 1"), "\"Aysel\"");
    assert_eq!(
        rows("SELECT j->'home'->>'city' FROM t WHERE id = 2"),
        "Bakı"
    );
    assert_eq!(
        rows("SELECT j->'tags'->>-1, j->'tags'->5 FROM t WHERE id = 1"),
        "b NULL"
    );
    assert_eq!(
        rows("SELECT j->'x', j->>'x' IS NULL FROM t WHERE id = 1"),
        "null true"
    );
    assert_eq!(rows("SELECT id FROM t WHERE (j->'age')::INT > 26"), "1");
    assert_eq!(
        rows("SELECT id FROM t WHERE j->>'age'::DECIMAL = 25.5"),
        "2"
    );
    assert_eq!(rows("SELECT SUM((j->'age')::DECIMAL) FROM t"), "55.5");
    assert_eq!(rows("SELECT id FROM t WHERE j = ' [1,2.0] '"), "3");
    assert_eq!(
        rows("SELECT j FROM t WHERE id = 2"),
        r#"{"age":25.5,"home":{"city":"Bakı"},"name":"Orxan"}"#
    );
    assert_eq!(
        rows(
            "SELECT JSON_TYPEOF(j) AS kind, COUNT(*) FROM t GROUP BY JSON_TYPEOF(j) ORDER BY 2 + COUNT(*), kind"
        ),
        "NULL 1, array 1, object 2"
    );
    assert_eq!(
        rows("SELECT JSON_ARRAY_LENGTH(j->'tags') FROM t WHERE id = 1"),
        "2"
    );
    for sql in [
        "INSERT INTO t VALUES (5, '{bad}')",
        "SELECT j -> 1.5 FROM t",
        "SELECT id -> 'a' FROM t",
        "SELECT j->>'name'->'x' FROM t",
        "SELECT JSON_ARRAY_LENGTH(j) FROM t",
        "SELECT j > 5 FROM t",
    ] {
        assert!(matches!(db.execute(sql), Err(Error::Query(_))), "{sql}");
    }
}

#[test]
fn columns_keep_their_rules() {
    let mut db = database(&[
        "CREATE TABLE bills (id SERIAL PRIMARY KEY, total DECIMAL(6, 2) DEFAULT 9.999, \
         rate DECIMAL, due DATE, made TIMESTAMP DEFAULT NOW(), day DATE DEFAULT CURRENT_DATE, b BLOB)",
        "INSERT INTO bills (total, rate, due, b) VALUES (1234.555, 0.180, '2026-12-14', '\\x00FF')",
        "INSERT INTO bills (rate, due) VALUES (25e-1, TIMESTAMP '2026-12-15 10:00')",
        "INSERT INTO bills (total) VALUES (5), (-9999.99)",
        "UPDATE bills SET total = total * 2 WHERE id = 3",
    ]);
    assert_eq!(
        query(&mut db, "SELECT id, total, rate, due, b FROM bills"),
        [
            "1 1234.56 0.180 2026-12-14 \\x00ff",
            "2 10.00 2.5 2026-12-15 NULL",
            "3 10.00 NULL NULL NULL",
            "4 -9999.99 NULL NULL NULL"
        ]
    );
    let fresh = "SELECT COUNT(*) FROM bills WHERE day = made::DATE \
                 AND DATE_DIFF('minute', made, NOW()) < 5";
    assert_eq!(query(&mut db, fresh), ["4"]);
    let sums = "SELECT SUM(total), AVG(total), MAX(due) FROM bills WHERE id < 4";
    assert_eq!(
        query(&mut db, sums),
        ["1254.56 418.1866666666666667 2026-12-15"]
    );
    for sql in [
        "INSERT INTO bills (total) VALUES (10000)",
        "UPDATE bills SET total = 9999.995",
        "INSERT INTO bills (total) VALUES ('5')",
        "INSERT INTO bills (id) VALUES (1.5)",
        "INSERT INTO bills (due) VALUES ('soon')",
        "INSERT INTO bills (b) VALUES ('text')",
        "CREATE TABLE x (a DECIMAL(3, 1) DEFAULT 100)",
        "CREATE TABLE x (a INT DEFAULT NOW())",
    ] {
        assert!(matches!(db.execute(sql), Err(Error::Query(_))), "{sql}");
    }
    db.check().unwrap();
}

/// 1.5 and 1.50 are one value everywhere.
#[test]
fn equal_decimals_are_the_same() {
    let mut db = database(&[
        "CREATE TABLE t (n DECIMAL UNIQUE)",
        "INSERT INTO t VALUES (1.5), (2)",
        "CREATE TABLE u (n DECIMAL, i INT, f FLOAT)",
        "INSERT INTO u VALUES (1.50, 2, 1.5), (1.5, 2, 2), (2.00, 1, 0.1)",
    ]);
    let twice = db.execute("INSERT INTO t VALUES (1.500)");
    assert!(matches!(twice, Err(Error::NotUnique(_))));
    let mut rows = |sql: &str| query(&mut db, sql).join(", ");
    assert_eq!(
        rows("SELECT n, COUNT(*) FROM u GROUP BY n"),
        "1.50 2, 2.00 1"
    );
    assert_eq!(rows("SELECT COUNT(DISTINCT n) FROM u"), "2");
    assert_eq!(
        rows("SELECT DISTINCT n FROM u ORDER BY n DESC"),
        "2.00, 1.50"
    );
    // Joins of different number types.
    assert_eq!(
        rows("SELECT t.n, u.n FROM t JOIN u ON t.n = u.n ORDER BY t.n, u.n"),
        "1.5 1.50, 1.5 1.5, 2 2.00"
    );
    assert_eq!(rows("SELECT COUNT(*) FROM t JOIN u ON t.n = u.i"), "2");
    assert_eq!(rows("SELECT COUNT(*) FROM t JOIN u ON t.n = u.f"), "2");
    assert_eq!(rows("SELECT n FROM u WHERE f = 0.1"), "2.00");
}

/// Every condition must find the same rows with and without an index, and
/// agree with the comparison of plain values.
#[test]
fn indexes_do_not_change_the_result() {
    let mut seed = 8_u64;
    let mut random = move |limit: i64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as i64
    };
    let create = "CREATE TABLE t (i INT, n DECIMAL, d DATE, t TIMESTAMP, b BLOB, f FLOAT)";
    let mut plain = database(&[create]);
    let mut indexed = database(&[create]);
    for column in ["i", "n", "d", "t", "b", "f"] {
        let sql = format!("CREATE INDEX i_{column} ON t ({column})");
        indexed.execute(&sql).unwrap();
    }
    let mut value = |column: &str| {
        if random(12) == 0 {
            return "NULL".into();
        }
        let (a, b) = (random(300), random(4));
        match column {
            "i" => format!("{}", a - 150),
            "n" => format!("{}.{}", a - 150, ["0", "5", "50", "25"][b as usize]),
            "d" => format!("DATE '2026-01-01' + {a}"),
            "t" => format!("DATE_ADD('hour', {}, TIMESTAMP '2026-01-01')", a * 6),
            "b" => format!(
                "'\\x{:02x}{}'::BLOB",
                a % 256,
                ["", "00", "ff", "0000"][b as usize]
            ),
            _ => format!("{}e-1", a * 5 - 750),
        }
    };
    let rows: Vec<String> = (0..3000)
        .map(|_| {
            format!(
                "({})",
                ["i", "n", "d", "t", "b", "f"].map(&mut value).join(", ")
            )
        })
        .collect();
    let insert = format!("INSERT INTO t VALUES {}", rows.join(","));
    plain.execute(&insert).unwrap();
    indexed.execute(&insert).unwrap();

    let mut used = 0;
    for round in 0..1500 {
        // Types on both sides of a comparison may differ.
        let (column, other) = [
            ("i", "n"),
            ("i", "i"),
            ("i", "f"),
            ("n", "n"),
            ("n", "i"),
            ("n", "f"),
            ("f", "n"),
            ("f", "i"),
            ("d", "d"),
            ("d", "t"),
            ("t", "t"),
            ("t", "d"),
            ("b", "b"),
        ][round % 13];
        let (x, y) = (value(other), value(other));
        let condition = match round % 5 {
            0 => format!("{column} = {x}"),
            1 => format!("{column} > {x} AND {column} <= {y}"),
            2 => format!("{column} IN ({x}, {y})"),
            3 => format!("{column} BETWEEN {x} AND {y}"),
            _ => format!("{x} = {column}"),
        };
        let sql = format!("SELECT * FROM t WHERE {condition}");
        let found = query(&mut indexed, &sql);
        assert_eq!(found, query(&mut plain, &sql), "{sql}");
        let plan = query(&mut indexed, &format!("EXPLAIN {sql}"));
        used += usize::from(plan[0].contains("index"));
    }
    assert!(used > 400, "{used}");

    // The same for joins, by index and by hash table.
    for (a, b) in [
        ("i", "n"),
        ("n", "i"),
        ("n", "f"),
        ("f", "n"),
        ("d", "t"),
        ("t", "d"),
        ("n", "n"),
    ] {
        let sql =
            format!("SELECT COUNT(*) FROM t x JOIN t y ON x.{a} = y.{b} WHERE x.i BETWEEN 3 AND 5");
        let every_pair = format!(
            "SELECT COUNT(*) FROM t x JOIN t y ON x.{a} >= y.{b} AND x.{a} <= y.{b} \
             WHERE x.i BETWEEN 3 AND 5"
        );
        let wanted = query(&mut plain, &every_pair);
        assert_eq!(query(&mut plain, &sql), wanted, "{sql}");
        assert_eq!(query(&mut indexed, &sql), wanted, "{sql}");
        assert_ne!(wanted, ["0"]);
    }
}

#[test]
fn fixed_values_of_other_types_use_an_index() {
    let rows: Vec<String> = (0..2000)
        .map(|i| format!("({i}, DATE '2020-01-01' + {i}, {i}.5)"))
        .collect();
    let mut db = database(&[
        "CREATE TABLE t (i INT UNIQUE, d DATE UNIQUE, n DECIMAL UNIQUE)",
        &format!("INSERT INTO t VALUES {}", rows.join(",")),
    ]);
    for (condition, count) in [
        ("i > 1997.5", 2),
        ("i <= 2.5", 3),
        ("i = 5.0", 1),
        ("i = 5.5", 0),
        ("d = '2020-01-05'", 1),
        ("d = DATE '2020-01-05'", 1),
        ("d = '2020-01-05'::TEXT::DATE", 1),
        ("d < '2020-01-03 12:00'", 3),
        ("d IN ('2020-01-05', '2020-01-06 10:00')", 1),
        ("n BETWEEN 10 AND 12", 2),
        ("n < -(-1)", 1),
    ] {
        let found = query(&mut db, &format!("SELECT i FROM t WHERE {condition}"));
        assert_eq!(found.len(), count, "{condition}");
        let plan = query(
            &mut db,
            &format!("EXPLAIN SELECT i FROM t WHERE {condition}"),
        );
        let uses_index = plan[0].contains("index");
        // A calculation is not looked through.
        assert_eq!(uses_index, !condition.contains("-(-"), "{condition}");
    }
}

#[test]
fn functions_work_on_columns_and_groups() {
    let mut db = database(&[
        "CREATE TABLE t (name TEXT, born DATE)",
        "INSERT INTO t VALUES ('aysel', '1996-03-02'), ('Orxan', '1996-11-20'), ('LEYLA', '2001-01-05')",
    ]);
    let mut rows = |sql: &str| query(&mut db, sql).join(", ");
    assert_eq!(
        rows(
            "SELECT EXTRACT(YEAR FROM born) AS y, COUNT(*), MIN(UPPER(name)) FROM t \
              GROUP BY EXTRACT(YEAR FROM born) ORDER BY y"
        ),
        "1996 2 AYSEL, 2001 1 LEYLA"
    );
    assert_eq!(
        rows("SELECT name FROM t WHERE LOWER(name) LIKE '%l%' ORDER BY LENGTH(name), LOWER(name)"),
        "aysel, LEYLA"
    );
    assert_eq!(rows("SELECT MAX(born) - MIN(born) FROM t"), "1770");
    db.execute("UPDATE t SET name = UPPER(LEFT(name, 1)) || LOWER(SUBSTR(name, 2))")
        .unwrap();
    assert_eq!(
        query(&mut db, "SELECT name FROM t"),
        ["Aysel", "Orxan", "Leyla"]
    );
    let wrong = db.execute("SELECT UPPER(name), COUNT(*) FROM t GROUP BY born");
    assert!(matches!(wrong, Err(Error::Query(_))));
}
