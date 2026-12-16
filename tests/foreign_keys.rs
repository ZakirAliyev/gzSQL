//! FOREIGN KEY: every row finds its parent, whatever is changed.

mod common;

use gzsql::engine::{Database, Output};
use gzsql::error::Error;

use common::{database, error, query, random};

/// Must fail because of a foreign key, and change nothing.
fn refused(db: &mut Database, sql: &str) {
    match db.execute(sql) {
        Err(Error::ForeignKey(_)) => drop(db.check().unwrap()),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn rows_need_their_parent() {
    let mut db = database(&[
        "CREATE TABLE users (id INT PRIMARY KEY, email TEXT UNIQUE)",
        "CREATE TABLE orders (id INT, user_id INT REFERENCES users, mail TEXT,
            FOREIGN KEY (mail) REFERENCES users (email))",
        "INSERT INTO users VALUES (1, 'a'), (2, 'b'), (3, NULL)",
        "INSERT INTO orders VALUES (1, 1, 'b'), (2, NULL, NULL)",
    ]);
    for sql in [
        "INSERT INTO orders VALUES (3, 9, NULL)",
        "INSERT INTO orders VALUES (3, 1, NULL), (4, 1, 'c')",
        "INSERT INTO orders SELECT id, id + 1, NULL FROM users",
        "UPDATE orders SET user_id = 7",
        "DELETE FROM users WHERE id = 1",
        "DELETE FROM users",
        "UPDATE users SET id = id + 10",
        "UPDATE users SET email = NULL WHERE id = 2",
        "DROP TABLE users",
        "ALTER TABLE users DROP id",
        "DROP INDEX users_email_key",
    ] {
        refused(&mut db, sql);
    }
    for sql in [
        "DELETE FROM users WHERE id = 3",
        "UPDATE users SET id = 3 WHERE id = 2",
        // The keys change places, so every order still finds one.
        "UPDATE users SET id = 4 - id",
        "UPDATE orders SET user_id = NULL WHERE id = 1",
        "DELETE FROM users WHERE id = 3",
        "ALTER TABLE orders DROP mail",
        "DROP INDEX users_email_key",
        "ALTER TABLE orders DROP user_id",
        "DROP TABLE users",
    ] {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        db.check().unwrap();
    }
}

#[test]
fn deleting_a_parent_can_delete_or_clear() {
    let mut db = database(&[
        "CREATE TABLE a (id INT PRIMARY KEY)",
        "CREATE TABLE b (id INT PRIMARY KEY, a INT REFERENCES a ON DELETE CASCADE)",
        "CREATE TABLE c (id INT PRIMARY KEY, b INT REFERENCES b (id) ON DELETE SET NULL,
            a INT REFERENCES a ON DELETE CASCADE ON UPDATE NO ACTION)",
        "CREATE TABLE d (b INT REFERENCES b ON DELETE RESTRICT)",
        "INSERT INTO a VALUES (1), (2), (3)",
        "INSERT INTO b VALUES (10, 1), (11, 1), (20, 2)",
        "INSERT INTO c VALUES (100, 10, 2), (101, 11, 1), (102, 20, 3)",
        "INSERT INTO d VALUES (20)",
    ]);
    assert_eq!(
        db.execute("DELETE FROM a WHERE id = 1").unwrap(),
        Output::Deleted(1)
    );
    assert_eq!(query(&mut db, "SELECT * FROM b"), ["20 2"]);
    assert_eq!(
        query(&mut db, "SELECT * FROM c"),
        ["100 NULL 2", "102 20 3"]
    );
    // `d` keeps row 20 of `b`, so nothing at all is deleted.
    refused(&mut db, "DELETE FROM a");
    assert_eq!(query(&mut db, "SELECT COUNT(*) FROM a"), ["2"]);
    db.execute("DELETE FROM d").unwrap();
    db.execute("DELETE FROM a").unwrap();
    assert_eq!(
        query(&mut db, "SELECT id FROM b UNION SELECT id FROM c"),
        [""; 0]
    );
    db.check().unwrap();
}

#[test]
fn a_table_can_refer_to_itself() {
    let mut db = database(&[
        "CREATE TABLE tree (up INT REFERENCES tree (id) ON DELETE CASCADE, id INT PRIMARY KEY)",
        // Children may come before their parents.
        "INSERT INTO tree VALUES (2, 3), (1, 2), (NULL, 1), (5, 5)",
    ]);
    refused(&mut db, "INSERT INTO tree VALUES (9, 8)");
    refused(&mut db, "UPDATE tree SET id = 7 WHERE id = 2");
    db.execute("DELETE FROM tree WHERE id = 5").unwrap();
    db.execute("DELETE FROM tree WHERE id = 1").unwrap();
    assert_eq!(query(&mut db, "SELECT COUNT(*) FROM tree"), ["0"]);
    // A long chain must not use up the stack.
    let rows: Vec<String> = (1..5000).map(|i| format!("({i}, {})", i + 1)).collect();
    db.execute(&format!(
        "INSERT INTO tree VALUES (NULL, 1), {}",
        rows.join(",")
    ))
    .unwrap();
    db.execute("CREATE INDEX i ON tree (up)").unwrap();
    db.execute("DELETE FROM tree WHERE id = 1").unwrap();
    assert_eq!(query(&mut db, "SELECT COUNT(*) FROM tree"), ["0"]);
    db.execute("DROP TABLE tree").unwrap();
}

#[test]
fn keys_survive_changes_of_the_tables() {
    let mut db = database(&[
        "CREATE TABLE p (x INT, y INT, id INT PRIMARY KEY)",
        "CREATE TABLE c (z INT, p INT REFERENCES p ON DELETE CASCADE)",
        "INSERT INTO p VALUES (0, 0, 1), (0, 0, 2)",
        "INSERT INTO c VALUES (0, 1), (0, 2)",
        "ALTER TABLE p DROP x",
        "ALTER TABLE c DROP z",
        "ALTER TABLE p RENAME id TO number",
        "ALTER TABLE p RENAME TO parents",
        "ALTER TABLE c RENAME TO children",
        "ALTER TABLE children ADD other INT REFERENCES parents",
    ]);
    db.check().unwrap();
    let message = error(&mut db, "INSERT INTO children (p) VALUES (5)");
    assert!(message.contains("\"parents\" with number = 5"), "{message}");
    db.execute("UPDATE children SET other = 2 WHERE p = 2")
        .unwrap();
    refused(&mut db, "UPDATE children SET other = 3");
    db.execute("DELETE FROM parents WHERE number = 1").unwrap();
    assert_eq!(query(&mut db, "SELECT * FROM children"), ["2 2"]);
}

#[test]
fn definitions_are_checked() {
    let mut db = database(&[
        "CREATE TABLE p (id INT PRIMARY KEY, n INT, u TEXT UNIQUE)",
        "CREATE TABLE q (n INT)",
        "CREATE VIEW v AS SELECT 1 AS id",
    ]);
    for (sql, wanted) in [
        ("CREATE TABLE c (a INT REFERENCES nothing)", "no table"),
        ("CREATE TABLE c (a INT REFERENCES v (id))", "is a view"),
        ("CREATE TABLE c (a INT REFERENCES p (x))", "no column \"x\""),
        (
            "CREATE TABLE c (a INT REFERENCES p (n))",
            "PRIMARY KEY or UNIQUE",
        ),
        ("CREATE TABLE c (a INT REFERENCES q)", "has no PRIMARY KEY"),
        (
            "CREATE TABLE c (a INT REFERENCES p (u))",
            "is INT, but it refers to TEXT",
        ),
        (
            "CREATE TABLE c (a INT NOT NULL REFERENCES p ON DELETE SET NULL)",
            "cannot be NULL",
        ),
        (
            "CREATE TABLE c (a INT REFERENCES p ON UPDATE CASCADE)",
            "ON UPDATE",
        ),
        (
            "CREATE TABLE c (a INT, FOREIGN KEY (b) REFERENCES p)",
            "no column \"b\"",
        ),
        (
            "CREATE TABLE c (a INT REFERENCES p, FOREIGN KEY (a) REFERENCES p)",
            "two foreign keys",
        ),
        (
            "ALTER TABLE q ADD a INT DEFAULT 1 REFERENCES p",
            "start as NULL",
        ),
    ] {
        let message = error(&mut db, sql);
        assert!(message.contains(wanted), "{sql}: {message}");
    }
    // Not reserved words.
    db.execute("CREATE TABLE c (references INT, foreign INT, view INT, over INT)")
        .unwrap();
}

/// Random changes, with the rules worked out again on plain lists.
#[test]
fn random_changes_match_a_simple_model() {
    let mut random = random(2024);
    for round in 0..20 {
        let mut db = database(&[
            "CREATE TABLE p (id INT PRIMARY KEY)",
            "CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE)",
            "CREATE TABLE g (id INT PRIMARY KEY, c INT REFERENCES c ON DELETE SET NULL,
                p INT REFERENCES p)",
        ]);
        if round % 2 == 0 {
            db.execute("CREATE INDEX i ON c (p)").unwrap();
            db.execute("CREATE INDEX j ON g (c)").unwrap();
        }
        type Row = (u64, Option<u64>, Option<u64>);
        let [mut p, mut c, mut g]: [Vec<Row>; 3] = Default::default();
        let has =
            |rows: &[Row], id: Option<u64>| id.is_none_or(|id| rows.iter().any(|r| r.0 == id));
        let mut refused = 0;
        for _ in 0..200 {
            let (id, x, y) = (random(8), random(9), random(9));
            let value = |n: u64| (n < 8).then_some(n);
            let text = |n: u64| value(n).map_or("NULL".to_string(), |n| n.to_string());
            let before = (p.clone(), c.clone(), g.clone());
            let sql = match random(6) {
                0 => {
                    p.push((id, None, None));
                    format!("INSERT INTO p VALUES ({id})")
                }
                1 => {
                    c.push((id, value(x), None));
                    format!("INSERT INTO c VALUES ({id}, {})", text(x))
                }
                2 => {
                    g.push((id, value(x), value(y)));
                    format!("INSERT INTO g VALUES ({id}, {}, {})", text(x), text(y))
                }
                3 => {
                    for row in c.iter_mut().filter(|row| row.0 == id) {
                        row.1 = value(x);
                    }
                    format!("UPDATE c SET p = {} WHERE id = {id}", text(x))
                }
                4 => {
                    p.retain(|row| row.0 != id);
                    c.retain(|row| row.1 != Some(id));
                    for row in &mut g {
                        row.1 = row.1.filter(|_| has(&c, row.1) || !has(&before.1, row.1));
                    }
                    format!("DELETE FROM p WHERE id = {id}")
                }
                _ => {
                    c.retain(|row| row.0 != id);
                    for row in &mut g {
                        row.1 = row.1.filter(|old| *old != id);
                    }
                    format!("DELETE FROM c WHERE id = {id}")
                }
            };
            let is_unique =
                |rows: &[Row]| (0..8).all(|id| rows.iter().filter(|row| row.0 == id).count() < 2);
            let valid = [&p, &c, &g].iter().all(|rows| is_unique(rows))
                && c.iter().all(|row| has(&p, row.1))
                && g.iter().all(|row| has(&c, row.1) && has(&p, row.2));
            let worked = db.execute(&sql).is_ok();
            assert_eq!(worked, valid, "{sql}");
            if !valid {
                (p, c, g) = before;
                refused += 1;
            }
            for (table, rows, columns) in [("p", &p, 1), ("c", &c, 2), ("g", &g, 3)] {
                let shown = |row: &Row| {
                    let cell = |n: Option<u64>| n.map_or("NULL".to_string(), |n| n.to_string());
                    let cells = [row.0.to_string(), cell(row.1), cell(row.2)];
                    cells[..columns].join(" ")
                };
                let mut wanted: Vec<String> = rows.iter().map(shown).collect();
                wanted.sort();
                let found = query(&mut db, &format!("SELECT * FROM {table} ORDER BY id"));
                assert_eq!(found, wanted, "{sql}");
            }
        }
        assert!(refused > 20);
        db.check().unwrap();
    }
}
