//! Makes up statements and checks the answers without knowing them in advance:
//!
//! - Two databases with the same rows must agree. One has indexes and hardly
//!   any memory, is closed and opened again and makes its file smaller; the
//!   other has neither indexes nor such adventures.
//! - Each row fits a condition, or its opposite, or the condition is NULL. So
//!   the rows of these three queries together are those without a condition.
//! - Statements with mistakes in them may fail but not crash.
//!
//! Each seed is a series of its own. `GZSQL_SEEDS=500 cargo test --release --test
//! random` tries more of them, and `GZSQL_SEED=57` only the one that failed.

mod common;

use std::collections::BTreeMap;

use gzsql::engine::{Database, Output};
use gzsql::error::Error;
use gzsql::value::Value;

use common::MemoryDisk;

const SEEDS: u64 = 60;

fn seeds() -> Vec<u64> {
    let number = |name| std::env::var(name).ok().map(|n| n.parse().unwrap());
    match number("GZSQL_SEED") {
        Some(seed) => vec![seed],
        None => (1..=number("GZSQL_SEEDS").unwrap_or(SEEDS)).collect(),
    }
}

/// Tells which seed it was if a test fails.
struct Seed(u64);

impl Drop for Seed {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("GZSQL_SEED={} repeats this", self.0);
        }
    }
}

// ---- making up SQL ----

struct Random(Box<dyn FnMut(u64) -> u64>);

/// The columns of both tables, by their type.
const INTS: &[&str] = &["id", "n", "m"];
const DECIMALS: &[&str] = &["d"];
const TEXTS: &[&str] = &["s"];
const DATES: &[&str] = &["day"];
const BOOLS: &[&str] = &["b"];
const COLUMNS: &str = "id INT, n INT, m INT, d DECIMAL(8, 2), s TEXT, day DATE, b BOOL";

impl Random {
    fn new(seed: u64) -> Random {
        // Small seeds next to each other would begin alike.
        let mut random = common::random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        random(2);
        Random(Box::new(random))
    }

    fn below(&mut self, limit: usize) -> usize {
        (self.0)(limit as u64) as usize
    }

    /// True once in `n` times.
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }

    fn pick<'a>(&mut self, list: &[&'a str]) -> &'a str {
        list[self.below(list.len())]
    }

    /// A column of one of the tables that are there.
    fn column(&mut self, tables: &[&str], names: &[&str]) -> String {
        format!("{}.{}", self.pick(tables), self.pick(names))
    }

    /// No calculation below can fail, because which rows are calculated at all
    /// depends on the plan.
    fn int(&mut self, tables: &[&str], depth: usize) -> String {
        let next = depth.saturating_sub(1);
        match self.below(if depth == 0 { 4 } else { 12 }) {
            0 => self.below(12).to_string(),
            1 if self.one_in(5) => "CAST(NULL AS INT)".into(),
            1..=3 => self.column(tables, INTS),
            4 | 5 => {
                let (a, b) = (self.int(tables, next), self.int(tables, next));
                format!("({a} {} {b})", self.pick(&["+", "-"]))
            }
            6 => format!(
                "({} {} {})",
                self.int(tables, next),
                self.pick(&["/", "%", "*"]),
                self.below(4) + 1
            ),
            7 => format!("LENGTH({})", self.text(tables, next)),
            8 => format!(
                "COALESCE({}, {})",
                self.int(tables, next),
                self.int(tables, next)
            ),
            9 => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                self.condition(tables, next),
                self.int(tables, next),
                self.int(tables, next)
            ),
            10 => format!("EXTRACT(MONTH FROM {})", self.date(tables)),
            _ => format!("ABS({})", self.int(tables, next)),
        }
    }

    fn decimal(&mut self, tables: &[&str], depth: usize) -> String {
        match self.below(4) {
            0 => format!("{}.{}", self.below(12), self.below(4) * 25),
            1 if depth > 0 => {
                let next = depth - 1;
                format!(
                    "({} + {})",
                    self.decimal(tables, next),
                    self.int(tables, next)
                )
            }
            _ => self.column(tables, DECIMALS),
        }
    }

    fn text(&mut self, tables: &[&str], depth: usize) -> String {
        match self.below(6) {
            0 => format!("'{}'", self.word()),
            1 if depth > 0 => {
                let next = depth - 1;
                format!(
                    "({} || {})",
                    self.text(tables, next),
                    self.text(tables, next)
                )
            }
            2 if depth > 0 => format!("UPPER({})", self.text(tables, depth - 1)),
            _ => self.column(tables, TEXTS),
        }
    }

    fn word(&mut self) -> String {
        let length = self.below(4);
        let letters = (0..length).map(|_| self.pick(&["a", "b", "B", "ə", "%"]));
        let mut word: String = letters.collect();
        if self.one_in(12) {
            // Longer than what fits in an index.
            word.push_str(&"long".repeat(80));
            word.push_str(self.pick(&["", "a", "b"]));
        }
        word
    }

    fn date(&mut self, tables: &[&str]) -> String {
        match self.below(4) {
            0 => format!("DATE '2026-{:02}-01'", self.below(12) + 1),
            1 => format!("({} + {})", self.column(tables, DATES), self.below(40)),
            _ => self.column(tables, DATES),
        }
    }

    fn pair(&mut self, tables: &[&str], depth: usize) -> (String, String) {
        match self.below(6) {
            0 => (self.text(tables, depth), self.text(tables, depth)),
            1 => (self.date(tables), self.date(tables)),
            2 => (self.decimal(tables, depth), self.int(tables, depth)),
            3 => (self.column(tables, DECIMALS), self.decimal(tables, depth)),
            _ => (self.column(tables, INTS), self.int(tables, depth)),
        }
    }

    fn condition(&mut self, tables: &[&str], depth: usize) -> String {
        let next = depth.saturating_sub(1);
        match self.below(if depth == 0 { 6 } else { 14 }) {
            0..=3 => {
                let (a, b) = self.pair(tables, next);
                format!(
                    "{a} {} {b}",
                    self.pick(&["=", "=", "<>", "<", "<=", ">", ">="])
                )
            }
            4 => self.column(tables, BOOLS),
            5 => {
                let (a, _) = self.pair(tables, next);
                format!("{a} IS {}NULL", self.pick(&["", "NOT "]))
            }
            6 | 7 => {
                let word = self.pick(&["AND", "OR"]);
                let (a, b) = (self.condition(tables, next), self.condition(tables, next));
                format!("({a} {word} {b})")
            }
            8 => format!("NOT ({})", self.condition(tables, next)),
            9 => {
                let list: Vec<String> = (0..3).map(|_| self.int(tables, 0)).collect();
                let not = self.pick(&["", "NOT "]);
                let column = self.column(tables, INTS);
                format!("{column} {not}IN ({})", list.join(", "))
            }
            10 => {
                let column = self.column(tables, INTS);
                let (a, b) = (self.int(tables, 0), self.int(tables, 0));
                format!("{column} BETWEEN {a} AND {b}")
            }
            11 => {
                let pattern = format!("{}{}", self.word(), self.pick(&["%", "_", "%a"]));
                format!("{} LIKE '{pattern}'", self.column(tables, TEXTS))
            }
            12 => {
                let inner = self.condition(&["q"], next);
                let not = self.pick(&["", "NOT "]);
                let column = self.column(tables, INTS);
                let table = self.pick(&["t", "u"]);
                format!("{column} {not}IN (SELECT q.n FROM {table} q WHERE {inner})")
            }
            _ => {
                let mut around = tables.to_vec();
                around.push("e");
                let inner = self.condition(&around, next);
                let outer = self.column(tables, INTS);
                let table = self.pick(&["t", "u"]);
                format!("EXISTS (SELECT 1 FROM {table} e WHERE e.m = {outer} AND {inner})")
            }
        }
    }

    /// FROM, and the names of the tables in it.
    fn source(&mut self) -> (String, &'static [&'static str]) {
        let (a, b) = (self.pick(&["t", "u"]), self.pick(&["t", "u"]));
        if self.one_in(2) {
            return (format!("{a} x"), &["x"]);
        }
        let kind = self.pick(&["JOIN", "LEFT JOIN"]);
        let (own, other) = (self.pick(INTS), self.pick(INTS));
        let mut on = format!("x.{own} = y.{other}");
        if self.one_in(3) {
            on = format!("{on} AND {}", self.condition(&["x", "y"], 1));
        }
        let b = match self.below(4) {
            0 => format!("(SELECT * FROM {b} i WHERE {})", self.condition(&["i"], 1)),
            _ => b.to_string(),
        };
        (format!("{a} x {kind} {b} y ON {on}"), &["x", "y"])
    }

    fn query(&mut self) -> Question {
        let (from, tables) = self.source();
        let filter = match self.below(4) {
            0 => String::new(),
            _ => format!("WHERE {}", self.condition(tables, 3)),
        };
        // GROUP BY and ORDER BY refuse fixed values.
        let mut a = self.int(tables, 2);
        while a.contains("SELECT") {
            // GROUP BY does not see that two queries are the same.
            a = self.int(tables, 2);
        }
        let a = format!("(x.n - {a})");
        let b = format!("(x.s || {})", self.text(tables, 1));
        let ordered = |sql| Question { sql, ordered: true };
        let any_order = |sql| Question {
            sql,
            ordered: false,
        };
        match self.below(10) {
            0 => any_order(format!("SELECT DISTINCT {a}, {b} FROM {from} {filter}")),
            1 => any_order(format!(
                "SELECT {a} AS a, COUNT(*), SUM(x.d), MIN(x.s), MAX(x.day), COUNT(DISTINCT x.n),
                    AVG(x.m) FROM {from} {filter} GROUP BY {a} HAVING COUNT(*) > {}",
                self.below(3)
            )),
            2 => ordered(format!(
                "SELECT MIN(x.n), MAX(x.n), COUNT(x.s), MIN(x.d) FROM {from} {filter}"
            )),
            3 => {
                // Ordered by all that is shown, so equal rows look the same.
                let (p, q) = (self.pick(&["", "DESC"]), self.pick(&["", "DESC"]));
                let column = self.column(tables, INTS);
                ordered(format!(
                    "SELECT {column} AS c, {b} AS b FROM {from} {filter} ORDER BY c {p}, b {q}
                        LIMIT {} OFFSET {}",
                    self.below(30),
                    self.below(5)
                ))
            }
            4 => {
                let word = self.pick(&["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]);
                let (from2, tables2) = self.source();
                let (c, d) = (self.int(tables2, 1), self.text(tables2, 0));
                any_order(format!(
                    "SELECT {a}, {b} FROM {from} {filter} {word} SELECT {c}, {d} FROM {from2}"
                ))
            }
            5 => {
                let part = self.column(&["x"], INTS);
                any_order(format!(
                    "SELECT x.id, RANK() OVER (PARTITION BY {part} ORDER BY x.n),
                        SUM(x.m) OVER (PARTITION BY {part} ORDER BY x.n) FROM {from} {filter}"
                ))
            }
            6 => any_order(format!(
                "WITH w AS (SELECT {a} AS n, x.m AS m FROM {from} {filter})
                    SELECT w.n, (SELECT COUNT(*) FROM w i WHERE i.m = w.n) FROM w WHERE w.n > 2"
            )),
            7 | 8 => {
                // What an index can give in order, from either end.
                let table = self.pick(&["t", "u"]);
                let (first, second) = (self.pick(INTS), self.pick(&["n", "m", "d", "s", "day"]));
                let (p, q) = (self.pick(&["", "DESC"]), self.pick(&["", "DESC"]));
                let op = self.pick(&["=", "=", "<", "<=", ">", ">="]);
                if self.one_in(4) {
                    let function = self.pick(&["MIN", "MAX"]);
                    return ordered(format!(
                        "SELECT {function}({first}) FROM {table} WHERE {first} {op} {}",
                        self.below(15)
                    ));
                }
                if self.one_in(2) {
                    return ordered(format!(
                        "SELECT {first} AS f FROM {table} WHERE {first} {op} {}
                            ORDER BY f {p} LIMIT {}",
                        self.below(15),
                        self.below(40) + 1
                    ));
                }
                ordered(format!(
                    "SELECT {first} AS f, {second} AS s FROM {table} WHERE {first} {op} {}
                        ORDER BY f {p}, s {q} LIMIT {}",
                    self.below(15),
                    self.below(12) + 1
                ))
            }
            _ => any_order(format!("SELECT {a}, {b}, x.* FROM {from} {filter}")),
        }
    }

    fn row(&mut self, id: usize) -> String {
        let value = |random: &mut Random, text: String| match random.one_in(8) {
            true => "NULL".to_string(),
            false => text,
        };
        let n = self.below(15).to_string();
        let m = self.below(200).to_string();
        let d = format!("{}.{}", self.below(12), self.below(4) * 25);
        let s = format!("'{}'", self.word());
        let day = format!("'2026-{:02}-{:02}'", self.below(12) + 1, self.below(28) + 1);
        let b = self.pick(&["true", "false"]).to_string();
        let values = [n, m, d, s, day, b].map(|text| value(self, text));
        format!("({id}, {})", values.join(", "))
    }

    fn change(&mut self, next_id: &mut usize) -> String {
        let table = self.pick(&["t", "u"]);
        let filter = self.condition(&[table], 2);
        match self.below(6) {
            0 => format!("DELETE FROM {table} WHERE {filter} AND id % 3 = 0"),
            1 => {
                let n = self.int(&[table], 2);
                format!("UPDATE {table} SET n = ({n}) % 50, b = NOT b WHERE {filter}")
            }
            2 => {
                let word = self.word();
                format!("UPDATE {table} SET s = '{word}', d = d + 1 WHERE {filter}")
            }
            _ => {
                let count = self.below(25) + 1;
                let first = *next_id;
                *next_id += count;
                let rows: Vec<String> = (first..*next_id).map(|id| self.row(id)).collect();
                format!("INSERT INTO {table} VALUES {}", rows.join(", "))
            }
        }
    }
}

struct Question {
    sql: String,
    /// Whether the order of the rows is fixed.
    ordered: bool,
}

// ---- checking the answers ----

fn rows(db: &mut Database, sql: &str) -> Vec<String> {
    match db.execute(sql) {
        Ok(Output::Rows { rows, .. }) => {
            let line = |row: &Vec<Value>| {
                let cells: Vec<String> = row.iter().map(Value::to_string).collect();
                cells.join("|")
            };
            rows.iter().map(line).collect()
        }
        other => panic!("{sql}\n{other:?}"),
    }
}

fn sorted(mut rows: Vec<String>) -> Vec<String> {
    rows.sort();
    rows
}

#[test]
fn indexes_and_little_memory_change_no_answer() {
    for seed in seeds() {
        let _seed = Seed(seed);
        let mut random = Random::new(seed);
        let disk = MemoryDisk::default();
        let open = || {
            let db = Database::with_disk(Box::new(disk.clone()), 8).unwrap();
            db.set_sort_memory(2000);
            db
        };
        let (mut db, mut plain) = (open(), common::database(&[]));
        for table in ["t", "u"] {
            let columns = COLUMNS.replacen("INT", "INT PRIMARY KEY", 1);
            db.execute(&format!("CREATE TABLE {table} ({columns})"))
                .unwrap();
            plain
                .execute(&format!("CREATE TABLE {table} ({COLUMNS})"))
                .unwrap();
        }
        let mut next_id = 1;
        if random.one_in(4) {
            // Enough rows for the planner to prefer other ways.
            for table in ["t", "u"] {
                let ids = next_id..next_id + 500;
                next_id = ids.end;
                let values: Vec<String> = ids.map(|id| random.row(id)).collect();
                let sql = format!("INSERT INTO {table} VALUES {}", values.join(", "));
                db.execute(&sql).unwrap();
                plain.execute(&sql).unwrap();
            }
        }
        let mut indexes = 0;
        for step in 0..60 {
            if random.one_in(12) {
                let table = random.pick(&["t", "u"]);
                let mut columns: Vec<&str> = Vec::new();
                for _ in 0..=random.below(3) {
                    let column = random.pick(&["n", "m", "d", "s", "day", "b"]);
                    if !columns.contains(&column) {
                        columns.push(column);
                    }
                }
                indexes += 1;
                let columns = columns.join(", ");
                db.execute(&format!("CREATE INDEX i{indexes} ON {table} ({columns})"))
                    .unwrap();
            }
            if random.one_in(10) {
                db.execute("VACUUM").unwrap();
            }
            if random.one_in(10) {
                drop(db);
                db = open();
            }
            if step < 10 || random.one_in(2) {
                // Some changes are a transaction, and some of those are undone.
                let count = random.below(4);
                let is_undone = random.one_in(3);
                let mut list = vec!["BEGIN".to_string()];
                list.extend((0..count).map(|_| random.change(&mut next_id)));
                list.push(if is_undone { "ROLLBACK" } else { "COMMIT" }.into());
                if count == 0 {
                    list = vec![random.change(&mut next_id)];
                }
                for sql in list {
                    let results = [&mut db, &mut plain].map(|db| db.execute(&sql));
                    let [a, b] = results.map(|r| r.unwrap_or_else(|e| panic!("{sql}\n{e}")));
                    assert_eq!(a, b, "{sql}");
                }
            }
            for _ in 0..4 {
                let Question { sql, ordered } = random.query();
                let (mut found, mut expected) = (rows(&mut db, &sql), rows(&mut plain, &sql));
                if !ordered {
                    (found, expected) = (sorted(found), sorted(expected));
                }
                assert!(found == expected, "{sql}\n{found:#?}\n{expected:#?}");
            }
        }
        db.check().unwrap();
        for table in ["t", "u"] {
            let sql = format!("SELECT * FROM {table}");
            assert_eq!(sorted(rows(&mut db, &sql)), sorted(rows(&mut plain, &sql)));
        }
    }
}

#[test]
fn a_condition_divides_the_rows_into_three_parts() {
    for seed in seeds() {
        let _seed = Seed(seed);
        let mut random = Random::new(seed);
        let mut db = common::database(&[]);
        for table in ["t", "u"] {
            db.execute(&format!("CREATE TABLE {table} ({COLUMNS})"))
                .unwrap();
            let values: Vec<String> = (0..40).map(|id| random.row(id)).collect();
            db.execute(&format!("INSERT INTO {table} VALUES {}", values.join(", ")))
                .unwrap();
        }
        for index in [
            "t (n, s)",
            "t (d)",
            "t (day, m)",
            "u (m)",
            "u (s)",
            "u (b, n)",
        ] {
            let name = index.replace([' ', '(', ')', ','], "");
            db.execute(&format!("CREATE INDEX {name} ON {index}"))
                .unwrap();
        }
        for _ in 0..80 {
            let (from, tables) = random.source();
            let condition = random.condition(tables, 3);
            let select = format!("SELECT * FROM {from}");
            let all = rows(&mut db, &select);
            let yes = rows(&mut db, &format!("{select} WHERE {condition}"));
            let no = rows(&mut db, &format!("{select} WHERE NOT ({condition})"));
            let unknown = rows(&mut db, &format!("{select} WHERE ({condition}) IS NULL"));
            let count = yes.len();
            let parts = [yes, no, unknown].concat();
            assert!(sorted(parts) == sorted(all), "{select}\n{condition}");
            // The same once more, where no index can help.
            let sum = format!(
                "SELECT COALESCE(SUM(CASE WHEN {condition} THEN 1 ELSE 0 END), 0) FROM {from}"
            );
            assert_eq!(rows(&mut db, &sum), [count.to_string()], "{sum}");
        }
    }
}

#[test]
fn mistakes_give_errors_and_no_crash() {
    let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
    for seed in seeds() {
        let _seed = Seed(seed);
        let mut random = Random::new(seed);
        let mut db = common::database(&[]);
        for table in ["t", "u"] {
            db.execute(&format!("CREATE TABLE {table} ({COLUMNS})"))
                .unwrap();
        }
        let mut next_id = 1;
        for _ in 0..300 {
            let sql = match random.below(4) {
                0 => random.change(&mut next_id),
                _ => random.query().sql,
            };
            let mut words: Vec<&str> = sql.split_inclusive([' ', '(', ',']).collect();
            for _ in 0..=random.below(3) {
                let (i, j) = (random.below(words.len()), random.below(words.len()));
                match random.below(4) {
                    0 => drop(words.remove(i)),
                    1 => words.swap(i, j),
                    2 => words.insert(i, words[j]),
                    _ => {
                        words[i] = random.pick(&["99999999999999999999 ", "'", "NULL ", "$1 ", "-"])
                    }
                }
                if words.is_empty() {
                    break;
                }
            }
            let result = db.execute(&words.concat());
            let kind = match result {
                Ok(_) => "ok".to_string(),
                Err(Error::Corrupt(m)) => panic!("{}\n{m}", words.concat()),
                Err(e) => e.code().to_string(),
            };
            *kinds.entry(kind).or_default() += 1;
        }
        if db.in_transaction() {
            db.execute("ROLLBACK").unwrap();
        }
        db.check().unwrap();
    }
    // Neither all mistakes nor none must be found by the parser.
    assert!(kinds["ok"] > 0 && kinds["42601"] > 0 && kinds["42000"] > 0);
}
