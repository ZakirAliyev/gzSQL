//! Cuts the power at every moment of a workload and checks what is left.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use gzsql::ast::Statement;
use gzsql::disk::Disk;
use gzsql::engine::{Database, Output};
use gzsql::error::Error;

#[derive(Clone)]
enum Op {
    Write(usize, Vec<u8>),
    Cut(usize),
    Sync,
}

#[derive(Default)]
struct State {
    bytes: Vec<u8>,
    history: Vec<Op>,
    /// Fail every operation after this many more.
    fail_after: Option<usize>,
}

/// A disk in memory that remembers everything done to it.
#[derive(Clone, Default)]
struct SimDisk(Arc<Mutex<State>>);

impl SimDisk {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }
}

impl State {
    fn step(&mut self) -> io::Result<()> {
        match &mut self.fail_after {
            Some(0) => return Err(io::Error::other("simulated failure")),
            Some(n) => *n -= 1,
            None => {}
        }
        Ok(())
    }
}

fn write(bytes: &mut Vec<u8>, at: usize, data: &[u8]) {
    bytes.resize(bytes.len().max(at + data.len()), 0);
    bytes[at..at + data.len()].copy_from_slice(data);
}

impl Disk for SimDisk {
    fn len(&self) -> io::Result<u64> {
        Ok(self.state().bytes.len() as u64)
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let state = self.state();
        let at = offset as usize;
        let data = state.bytes.get(at..at + buf.len());
        buf.copy_from_slice(data.ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }
    fn write_at(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        let mut state = self.state();
        state.step()?;
        write(&mut state.bytes, offset as usize, data);
        state
            .history
            .push(Op::Write(offset as usize, data.to_vec()));
        Ok(())
    }
    fn sync(&self) -> io::Result<()> {
        let mut state = self.state();
        state.step()?;
        state.history.push(Op::Sync);
        Ok(())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        let mut state = self.state();
        state.step()?;
        state.bytes.truncate(len as usize);
        state.history.push(Op::Cut(len as usize));
        Ok(())
    }
}

fn open(disk: &SimDisk) -> Database {
    // A tiny cache, so pages are also written in the middle of statements.
    Database::with_disk(Box::new(disk.clone()), 4).unwrap()
}

/// Each step is saved as a whole: one statement, or a transaction.
fn steps() -> Vec<Vec<String>> {
    let insert = |n: i32, length: usize| {
        let text = "x".repeat(length);
        let rows = vec![format!("({n}, '{text}')"); 20];
        format!("INSERT INTO t VALUES {}", rows.join(","))
    };
    let step = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    vec![
        step(&["CREATE TABLE t (n INT, s TEXT)"]),
        step(&[&insert(1, 200)]),
        step(&[&insert(2, 200)]),
        step(&["CREATE INDEX i ON t (n)"]),
        step(&[&insert(3, 9000)]),
        step(&["UPDATE t SET n = n + 10 WHERE n < 3"]),
        step(&[
            "BEGIN",
            &insert(4, 200),
            "DELETE FROM t WHERE n = 11",
            "UPDATE t SET n = 1 / (n - 12)", // fails halfway and is undone
            "UPDATE t SET n = n + 1, s = 'short' WHERE n = 3",
            "CREATE TABLE other (a INT)",
            "COMMIT",
        ]),
        step(&["CREATE INDEX several ON t (s, n)"]),
        step(&["DELETE FROM t WHERE n = 12"]),
        step(&["ALTER TABLE t ADD id SERIAL PRIMARY KEY"]),
        step(&["UPDATE t SET id = id + 1"]),
        step(&[
            "BEGIN",
            "ALTER TABLE t ADD code TEXT DEFAULT 'same'",
            "CREATE UNIQUE INDEX u ON t (code)", // fails halfway and is undone
            "DROP TABLE other",
            "CREATE TABLE other (a TEXT UNIQUE)",
            "COMMIT",
        ]),
        step(&["DROP INDEX i"]),
        step(&["BEGIN", "DROP TABLE t", "ROLLBACK"]),
        step(&["ALTER TABLE t RENAME TO t2"]),
        step(&["DROP TABLE other"]),
        step(&[
            "BEGIN",
            "ALTER TABLE t2 DROP code",
            "ALTER TABLE t2 DROP id",
            "COMMIT",
        ]),
        step(&["ALTER TABLE t2 RENAME TO t"]),
        step(&[
            "BEGIN",
            "DELETE FROM t",
            &insert(5, 300),
            "ROLLBACK",
            &insert(6, 100),
        ]),
        step(&["DELETE FROM t"]),
        step(&[&insert(7, 200)]),
        step(&[
            "BEGIN",
            "CREATE TABLE parent (id INT PRIMARY KEY)",
            "CREATE TABLE child (p INT REFERENCES parent ON DELETE CASCADE, n INT, UNIQUE (p, n))",
            "CREATE VIEW v AS SELECT COUNT(*) AS n FROM child",
            "INSERT INTO parent VALUES (1), (2), (3)",
            "COMMIT",
        ]),
        step(&["INSERT INTO child SELECT id, id FROM parent"]),
        // One statement that changes two tables.
        step(&["DELETE FROM parent WHERE id < 3"]),
        step(&["DROP VIEW v"]),
        step(&[&insert(8, 3000)]),
        step(&["DELETE FROM t WHERE n = 7"]),
        // Saves several times, but changes nothing that can be seen.
        step(&["VACUUM"]),
        step(&[&insert(9, 200)]),
    ]
}

/// Keeps history for a microsecond, which SQL cannot say.
const MOMENT: &str = "for a moment";

/// Old versions are checked by `dump` too.
fn steps_with_history() -> Vec<Vec<String>> {
    let text = "x".repeat(1500);
    let row = |n: i32| format!("INSERT INTO t VALUES ({n}, '{text}'), ({n}, 'y')");
    let mut steps = Vec::new();
    for sql in [
        "CREATE TABLE t (a INT, s TEXT)",
        &row(1),
        "KEEP HISTORY FOREVER",
        &row(2),
        "CREATE INDEX i ON t (a)",
        "DELETE FROM t WHERE a = 1",
        &row(3),
        // From here on each step drops what is older.
        MOMENT,
        "DROP TABLE t",
        "CREATE TABLE t (a INT, s TEXT)",
        &row(4),
        "KEEP NO HISTORY",
        &row(5),
    ] {
        steps.push(vec![sql.to_string()]);
    }
    steps
}

/// Apart from the others, because it takes time to make a password.
fn steps_with_users() -> Vec<Vec<String>> {
    let step = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    vec![
        step(&["CREATE TABLE t (a INT)"]),
        step(&["CREATE VIEW v AS SELECT * FROM t"]),
        step(&["CREATE USER root PASSWORD 'x' SUPERUSER"]),
        step(&[
            "BEGIN",
            "CREATE USER ali PASSWORD 'x'",
            "GRANT SELECT ON t, v TO ali, root",
            "COMMIT",
        ]),
        step(&["REVOKE SELECT ON v FROM root"]),
        // These take the rights too.
        step(&["DROP VIEW v"]),
        step(&["DROP TABLE t"]),
        step(&["DROP USER ali"]),
    ]
}

fn run(db: &mut Database, step: &[String]) -> Result<(), Error> {
    for sql in step {
        let result = match sql.as_str() {
            MOMENT => db.run(Statement::KeepHistory(1)),
            sql => db.execute(sql),
        };
        match result {
            Err(Error::Query(m)) if m == "division by zero" => {}
            Err(Error::NotUnique(_)) => {}
            result => drop(result?),
        }
    }
    Ok(())
}

/// Everything in the database. Panics if an index disagrees with its table.
fn dump(db: &mut Database) -> Vec<String> {
    db.check().unwrap();
    let mut lines = Vec::new();
    for (name, view) in db.views() {
        lines.push(format!("{name} {}", view.sql));
    }
    for (name, user) in db.users() {
        lines.push(format!("{name} {} {:?}", user.superuser, user.rights));
    }
    for (name, table) in db.tables().clone() {
        lines.push(format!("{name} {:?}", table.columns));
        lines.push(format!("{:?}", table.foreign_keys));
        let indexes = table.indexes.iter();
        lines.extend(indexes.map(|i| format!("{} {:?} {:?}", i.name, i.columns, i.kind)));
        let Output::Rows { rows, .. } = db.execute(&format!("SELECT * FROM {name}")).unwrap()
        else {
            panic!("no rows")
        };
        lines.extend(rows.iter().map(|row| format!("{row:?}")));
    }
    lines
}

/// states[i] is the content after the first i steps.
fn states(steps: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut db = open(&SimDisk::default());
    let mut states = vec![dump(&mut db)];
    for step in steps {
        run(&mut db, step).unwrap();
        states.push(dump(&mut db));
    }
    states
}

#[test]
fn a_power_cut_at_any_moment_keeps_every_confirmed_step() {
    cut_power(&steps(), 12);
    cut_power(&steps_with_users(), 3);
    cut_power(&steps_with_history(), 8);
}

fn cut_power(steps: &[Vec<String>], attempts: usize) {
    let states = states(steps);
    let disk = SimDisk::default();
    let mut db = open(&disk);
    // confirmed[i] = length of the history when step i was confirmed
    let confirmed: Vec<usize> = steps
        .iter()
        .map(|step| {
            run(&mut db, step).unwrap();
            disk.state().history.len()
        })
        .collect();
    let history = disk.state().history.clone();

    let mut seed = 7_u64;
    let mut random = move |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % limit as u64) as usize
    };

    for cut in 0..=history.len() {
        let synced = history[..cut]
            .iter()
            .rposition(|op| matches!(op, Op::Sync))
            .map_or(0, |i| i + 1);
        let sure = confirmed.iter().filter(|at| **at <= cut).count();

        for attempt in 0..attempts {
            let mut bytes = Vec::new();
            for (i, op) in history[..cut].iter().enumerate() {
                let (at, data) = match op {
                    Op::Write(at, data) => (at, data),
                    Op::Cut(len) => {
                        if i < synced || attempt == 0 || random(2) == 0 {
                            bytes.truncate(*len);
                        }
                        continue;
                    }
                    Op::Sync => continue,
                };
                // Without a sync a write may be lost, cut short, or complete.
                let kept = match random(3) {
                    _ if i < synced || attempt == 0 => data.len(),
                    0 => 0,
                    1 => random(data.len()),
                    _ => data.len(),
                };
                if kept > 0 {
                    write(&mut bytes, *at, &data[..kept]);
                }
            }
            let disk = SimDisk::default();
            disk.state().bytes = bytes;

            let mut db = open(&disk);
            let found = dump(&mut db);
            // The step in progress may be there too, but only as a whole.
            let done = if found == states[sure] {
                sure
            } else {
                sure + 1
            };
            assert!(
                states.get(done) == Some(&found),
                "cut {cut}: wrong content after {sure} confirmed steps"
            );
            // The database must also be fully usable afterwards.
            for step in &steps[done..] {
                run(&mut db, step).unwrap();
            }
            drop(db);
            assert_eq!(&dump(&mut open(&disk)), states.last().unwrap());
        }
    }
}

#[test]
fn a_failed_write_leaves_the_database_consistent() {
    fail_writes(&steps());
    fail_writes(&steps_with_users());
    fail_writes(&steps_with_history());
}

fn fail_writes(steps: &[Vec<String>]) {
    let states = states(steps);
    for i in 0..steps.len() {
        for fail_after in 0.. {
            let disk = SimDisk::default();
            let mut db = open(&disk);
            for step in &steps[..i] {
                run(&mut db, step).unwrap();
            }
            disk.state().fail_after = Some(fail_after);
            let result = run(&mut db, &steps[i]);
            let reached_the_end = disk.state().fail_after != Some(0);
            disk.state().fail_after = None;
            if db.in_transaction() {
                db.execute("ROLLBACK").unwrap();
            }

            // This session shows the step only if it was confirmed.
            let visible = i + usize::from(result.is_ok());
            assert_eq!(dump(&mut db), states[visible], "{i} {fail_after}");
            // It either goes on correctly or asks to be reopened.
            let mut least = visible;
            if let Some(next) = steps.get(visible) {
                if run(&mut db, next).is_ok() {
                    least += 1;
                } else if db.in_transaction() {
                    db.execute("ROLLBACK").unwrap();
                }
                assert_eq!(dump(&mut db), states[least], "{i} {fail_after}");
            }
            drop(db);
            let after = dump(&mut open(&disk));
            // A commit that failed in its last step may still be on the disk.
            let may_be_saved = result.is_err() && least == i && after == states[i + 1];
            assert!(after == states[least] || may_be_saved, "{i} {fail_after}");
            if reached_the_end {
                assert!(result.is_ok());
                break;
            }
        }
    }
}
