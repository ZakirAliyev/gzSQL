//! Users and what they may do.

mod common;

use gzsql::engine::{Database, Output};
use gzsql::error::Error;
use gzsql::parser::parse;
use gzsql::users::Role;

use common::{MemoryDisk, database, error, query};

fn role(db: &Database, name: &str) -> Role {
    // What a connection gets once it is logged in is made by the server, so
    // look at the description instead.
    let text = format!("{:?}", db.users()[name]);
    let stamp = text.split("stamp: ").nth(1).unwrap();
    let stamp = stamp.split(',').next().unwrap().parse().unwrap();
    Role::User {
        name: name.into(),
        stamp,
    }
}

/// Runs a statement in somebody's name.
fn run_as(db: &mut Database, role: &Role, sql: &str) -> Result<Output, Error> {
    let statement = parse(sql).unwrap().unwrap();
    // Clients ask first, and must not learn more in this way.
    db.set_role(role.clone());
    let described = db.describe(&statement, &[]).map(drop);
    let result = db.run(statement);
    db.set_role(Role::Owner);
    if let Err(Error::Denied(_)) = described {
        assert!(matches!(result, Err(Error::Denied(_))), "{sql}");
    }
    result
}

fn shop() -> Database {
    database(&[
        "CREATE TABLE t (id INT PRIMARY KEY, n INT)",
        "CREATE TABLE secret (x INT)",
        "CREATE TABLE log (id INT)",
        "INSERT INTO t VALUES (1, 10), (2, 20)",
        "INSERT INTO secret VALUES (7)",
        "CREATE VIEW part AS SELECT n FROM t WHERE id = 1",
        "CREATE VIEW sum AS SELECT SUM(x) AS s FROM secret",
        "CREATE USER root PASSWORD 'x' SUPERUSER",
        "CREATE USER ali PASSWORD 'x'",
        "CREATE USER vali PASSWORD 'x'",
    ])
}

#[test]
fn rights_decide_what_works() {
    let mut db = shop();
    let ali = role(&db, "ali");
    // The rights that each needs; nothing else is enough.
    for (sql, rights) in [
        ("SELECT * FROM t", "SELECT ON t"),
        ("SELECT 1 FROM t x", "SELECT ON t"),
        ("EXPLAIN SELECT * FROM t", "SELECT ON t"),
        ("SELECT * FROM part", "SELECT ON part"),
        ("SELECT * FROM sum", "SELECT ON sum"),
        ("SELECT (SELECT COUNT(*) FROM t)", "SELECT ON t"),
        ("SELECT EXISTS (SELECT 1 FROM t)", "SELECT ON t"),
        ("WITH q AS (SELECT * FROM t) SELECT * FROM q", "SELECT ON t"),
        ("SELECT 1 UNION SELECT n FROM t", "SELECT ON t"),
        ("INSERT INTO t VALUES (3, 1)", "INSERT ON t"),
        (
            "INSERT INTO t VALUES (4, 1) RETURNING id",
            "INSERT, SELECT ON t",
        ),
        (
            "INSERT INTO log SELECT id FROM t",
            "INSERT ON log; SELECT ON t",
        ),
        (
            "INSERT INTO log VALUES ((SELECT MAX(id) FROM t))",
            "INSERT ON log; SELECT ON t",
        ),
        ("UPDATE t SET n = 1", "UPDATE ON t"),
        ("UPDATE t SET n = n + 1", "UPDATE, SELECT ON t"),
        ("UPDATE t SET n = 1 WHERE id = 1", "UPDATE, SELECT ON t"),
        (
            "UPDATE t SET n = (SELECT SUM(id) FROM log)",
            "UPDATE ON t; SELECT ON log",
        ),
        ("DELETE FROM t WHERE id = 1", "DELETE, SELECT ON t"),
        ("DELETE FROM t WHERE 1 = 2", "DELETE ON t"),
        (
            "DELETE FROM t WHERE EXISTS (SELECT 1 FROM log WHERE log.id = t.id)",
            "DELETE, SELECT ON t; SELECT ON log",
        ),
        ("DELETE FROM t", "DELETE ON t"),
    ] {
        for name in ["t", "part", "sum", "log", "secret"] {
            db.execute(&format!("REVOKE ALL ON {name} FROM ali"))
                .unwrap();
        }
        let denied = |db: &mut Database| {
            let result = run_as(db, &ali, sql);
            assert!(matches!(result, Err(Error::Denied(_))), "{sql}: {result:?}");
        };
        denied(&mut db);
        // One after the other: only with the last one it works.
        let mut steps = Vec::new();
        for part in rights.split("; ") {
            let (list, table) = part.split_once(" ON ").unwrap();
            steps.extend(list.split(", ").map(|right| format!("{right} ON {table}")));
        }
        for step in &steps {
            denied(&mut db);
            db.execute(&format!("GRANT {step} TO ali")).unwrap();
        }
        db.execute("BEGIN").unwrap();
        run_as(&mut db, &ali, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        db.execute("ROLLBACK").unwrap();
        // All other rights together are not enough.
        for step in &steps {
            let table = step.split_once(" ON ").unwrap().1;
            db.execute(&format!("GRANT ALL ON {table} TO ali")).unwrap();
            db.execute(&format!("REVOKE {step} FROM ali")).unwrap();
            denied(&mut db);
            db.execute(&format!("GRANT {step} TO ali")).unwrap();
        }
    }
}

#[test]
fn only_superusers_change_tables_and_users() {
    let mut db = shop();
    let (root, ali) = (role(&db, "root"), role(&db, "ali"));
    db.execute("GRANT ALL PRIVILEGES ON TABLE t, log, part TO ali, vali")
        .unwrap();
    for sql in [
        "CREATE TABLE new (a INT)",
        "CREATE TABLE IF NOT EXISTS t (a INT)",
        "CREATE INDEX i ON t (n)",
        "CREATE VIEW mine AS SELECT * FROM secret",
        "ALTER TABLE t ADD c INT",
        "ALTER TABLE t RENAME TO t2",
        "CREATE USER x PASSWORD 'x'",
        "ALTER USER vali PASSWORD 'y'",
        "ALTER USER vali SUPERUSER",
        "ALTER USER ali PASSWORD 'y' SUPERUSER",
        "GRANT SELECT ON secret TO ali",
        "REVOKE SELECT ON t FROM vali",
        "DROP VIEW part",
        "DROP INDEX IF EXISTS nothing",
        "DROP TABLE log",
        "DROP USER vali",
    ] {
        let result = run_as(&mut db, &ali, sql);
        assert!(matches!(result, Err(Error::Denied(_))), "{sql}: {result:?}");
        db.execute("BEGIN").unwrap();
        run_as(&mut db, &root, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        db.execute("ROLLBACK").unwrap();
    }
    run_as(&mut db, &ali, "ALTER USER ali PASSWORD 'y'").unwrap();
    for sql in ["BEGIN", "INSERT INTO log VALUES (1)", "COMMIT"] {
        run_as(&mut db, &ali, sql).unwrap();
    }
    // Others see only what concerns them.
    let show = |db: &mut Database, role: &Role, sql: &str| {
        db.set_role(role.clone());
        let rows = query(db, sql);
        db.set_role(Role::Owner);
        rows
    };
    let tables = show(&mut db, &ali, "SHOW TABLES").join("\n");
    assert!(tables.contains("t (id INT PRIMARY KEY, n INT)"), "{tables}");
    assert!(tables.ends_with("view part"), "{tables}");
    assert!(
        !tables.contains("secret") && !tables.contains("sum"),
        "{tables}"
    );
    let all = "SELECT, INSERT, UPDATE, DELETE";
    assert_eq!(
        show(&mut db, &ali, "SHOW USERS"),
        [format!("ali false {all} ON t; {all} ON log; {all} ON part")]
    );
    assert_eq!(show(&mut db, &root, "SHOW USERS").len(), 3);
    assert!(
        query(&mut db, "SHOW TABLES")
            .join("\n")
            .contains("view sum AS SELECT")
    );
}

#[test]
fn rights_end_with_the_table_and_the_user() {
    let disk = MemoryDisk::default();
    let mut db = Database::with_disk(Box::new(disk.clone()), 100).unwrap();
    for sql in [
        "CREATE USER root PASSWORD 'x' SUPERUSER",
        "CREATE USER ali PASSWORD 'x'",
        "CREATE TABLE t (a INT)",
        "CREATE VIEW v AS SELECT 1",
        "GRANT SELECT ON t, v TO ali",
    ] {
        db.execute(sql).unwrap();
    }
    let ali = role(&db, "ali");
    // The right follows the table, not its name.
    db.execute("ALTER TABLE t RENAME TO t2").unwrap();
    assert!(run_as(&mut db, &ali, "SELECT * FROM t2").is_ok());
    // A new table must not get the rights of one that is gone.
    for (drop, create) in [
        ("DROP VIEW v", "CREATE TABLE v (a INT)"),
        ("DROP TABLE v", "CREATE VIEW v AS SELECT 1"),
        ("DROP TABLE t2", "CREATE TABLE t2 (a INT)"),
    ] {
        db.execute("BEGIN").unwrap();
        db.execute(drop).unwrap();
        db.execute("ROLLBACK").unwrap();
        let name = drop.rsplit(' ').next().unwrap();
        if drop != "DROP TABLE v" {
            run_as(&mut db, &ali, &format!("SELECT * FROM {name}")).unwrap();
        }
        db.execute(drop).unwrap();
        db.check().unwrap();
        db.execute(create).unwrap();
        let result = run_as(&mut db, &ali, &format!("SELECT * FROM {name}"));
        assert!(matches!(result, Err(Error::Denied(_))), "{drop}");
        db.check().unwrap();
    }
    db.execute("GRANT SELECT ON t2 TO ali").unwrap();

    // All of it is in the file.
    drop(db);
    let mut db = Database::with_disk(Box::new(disk.clone()), 100).unwrap();
    db.check().unwrap();
    assert!(run_as(&mut db, &ali, "SELECT * FROM t2").is_ok());
    assert_eq!(
        query(&mut db, "SHOW USERS"),
        ["ali false SELECT ON t2", "root true everything"]
    );

    // Another user with the same name is another user.
    db.execute("DROP USER ali").unwrap();
    let message = run_as(&mut db, &ali, "SELECT 1").unwrap_err().to_string();
    assert!(message.contains("was dropped"), "{message}");
    db.execute("CREATE USER ali PASSWORD 'x' SUPERUSER")
        .unwrap();
    assert!(run_as(&mut db, &ali, "SELECT 1").is_err());
    let new = role(&db, "ali");
    assert!(run_as(&mut db, &new, "SELECT * FROM t2").is_ok());
    // A transaction can be ended in any case.
    db.execute("BEGIN").unwrap();
    assert!(run_as(&mut db, &ali, "INSERT INTO t2 VALUES (1)").is_err());
    run_as(&mut db, &ali, "ROLLBACK").unwrap();
}

#[test]
fn users_have_rules() {
    let mut db = database(&["CREATE TABLE t (a INT)"]);
    assert!(run_as(&mut db, &Role::Guest, "INSERT INTO t VALUES (1)").is_ok());
    let complaint = error(&mut db, "CREATE USER ali PASSWORD 'x'");
    assert!(complaint.contains("must be a SUPERUSER"), "{complaint}");
    db.execute("CREATE USER root WITH PASSWORD 'x' SUPERUSER")
        .unwrap();
    let guest = run_as(&mut db, &Role::Guest, "SELECT 1").unwrap_err();
    assert!(guest.to_string().contains("connect again"), "{guest}");
    for (sql, wanted) in [
        ("CREATE USER root PASSWORD 'x'", "already exists"),
        ("CREATE USER a", "PASSWORD"),
        ("CREATE USER a PASSWORD x", "in quotes"),
        ("CREATE USER a PASSWORD ''", "cannot be empty"),
        (
            "CREATE USER a PASSWORD 'x' SUPERUSER NOSUPERUSER",
            "end of statement",
        ),
        ("ALTER USER root", "NOSUPERUSER"),
        ("ALTER USER nobody SUPERUSER", "no user"),
        ("ALTER USER root NOSUPERUSER", "last SUPERUSER"),
        ("DROP USER root", "last SUPERUSER"),
        ("DROP USER nobody", "no user"),
        ("GRANT SELECT ON nothing TO root", "no table"),
        ("GRANT SELECT ON t TO nobody", "no user"),
        ("GRANT DROP ON t TO root", "expected SELECT"),
        ("GRANT SELECT ON t FROM root", "expected TO"),
        ("REVOKE SELECT ON t TO root", "expected FROM"),
        ("SHOW nothing", "TABLES or USERS"),
    ] {
        let message = error(&mut db, sql);
        assert!(message.contains(wanted), "{sql}: {message}");
    }
    for sql in [
        "CREATE USER IF NOT EXISTS root PASSWORD 'y'",
        "DROP USER IF EXISTS a",
    ] {
        assert!(matches!(db.execute(sql), Ok(Output::Skipped(_))), "{sql}");
    }
    for sql in [
        "CREATE USER \"Aysel\" PASSWORD 'it''s' SUPERUSER",
        "ALTER USER root NOSUPERUSER",
        "DROP USER root",
        "GRANT SELECT, DELETE ON t TO \"Aysel\", \"Aysel\"",
    ] {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // These words can still be names.
    for sql in [
        "CREATE TABLE user (password TEXT, grant INT, show INT)",
        "SELECT password, grant FROM user WHERE show = 1",
        "GRANT SELECT ON user TO \"Aysel\"",
    ] {
        db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

/// Version 0.10 knew no users.
#[test]
fn opens_files_of_version_0_10() {
    let bytes = include_bytes!("files/version-0.10.gzsql");
    let disk = MemoryDisk::with(bytes);
    let mut db = Database::with_disk(Box::new(disk.clone()), 100).unwrap();
    db.check().unwrap();
    db.execute("CREATE USER root PASSWORD 'x' SUPERUSER")
        .unwrap();
    db.execute("CREATE USER ali PASSWORD 'x'").unwrap();
    db.execute("GRANT SELECT ON v TO ali").unwrap();
    drop(db);
    let mut db = Database::with_disk(Box::new(disk), 100).unwrap();
    db.check().unwrap();
    let ali = role(&db, "ali");
    assert!(run_as(&mut db, &ali, "SELECT * FROM a").is_err());
    db.set_role(ali);
    assert_eq!(query(&mut db, "SELECT * FROM v"), ["2", "3"]);
}
