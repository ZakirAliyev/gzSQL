//! Measures how long everyday work takes. Run it with `cargo bench`, or with
//! a part of the names to run only those: `cargo bench -- sort`.
//!
//! The database is a file in the directory for temporary files. Every line
//! shows the time of one statement, as the median of several runs.

use std::fs;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use gzsql::engine::{Database, Receiver, Snapshot};
use gzsql::parser::parse;
use gzsql::users::Role;
use gzsql::value::{DataType, Value};

const CUSTOMERS: usize = 10_000;
const ORDERS: usize = 300_000;

/// Takes rows and forgets them.
struct Count(usize);

impl Receiver for Count {
    fn columns(&mut self, _: Vec<(String, DataType)>) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
    fn row(&mut self, _: Vec<Value>) -> ControlFlow<()> {
        self.0 += 1;
        ControlFlow::Continue(())
    }
}

/// The same numbers in every run, in no visible order.
fn mix(i: usize) -> usize {
    i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 20
}

fn execute(db: &mut Database, sql: &str) {
    if let Err(error) = db.execute(sql) {
        panic!("{error}: {sql}");
    }
}

fn insert(db: &mut Database, table: &str, rows: usize, row: impl Fn(usize) -> String) {
    for start in (0..rows).step_by(5000) {
        let end = rows.min(start + 5000);
        let rows: Vec<String> = (start..end).map(&row).collect();
        execute(
            db,
            &format!("INSERT INTO {table} VALUES {}", rows.join(",")),
        );
    }
}

fn order(i: usize) -> String {
    let (customer, day) = (mix(i) % CUSTOMERS, mix(i + 7) % 1000);
    let total = mix(i + 13) % 100_000;
    format!("({i}, {customer}, {day}, {total}.25, 'order number {i}')")
}

fn report(name: &str, time: Duration, more: &str) {
    let micros = time.as_secs_f64() * 1e6;
    let time = match micros {
        ..1000.0 => format!("{micros:.1} µs"),
        _ => format!("{:.1} ms", micros / 1000.0),
    };
    println!("{name:44} {time:>10}  {more}");
}

/// Runs something until a second has passed, at least 3 times.
fn measure(name: &str, mut run: impl FnMut(usize)) {
    let begin = Instant::now();
    let mut times = Vec::new();
    while times.len() < 3 || (begin.elapsed() < Duration::from_secs(1) && times.len() < 10_000) {
        let start = Instant::now();
        run(times.len());
        times.push(start.elapsed());
    }
    times.sort();
    report(name, times[times.len() / 2], "");
}

fn read(snapshot: &Snapshot, sql: &str) -> usize {
    let statement = parse(sql).unwrap().unwrap();
    let mut count = Count(0);
    let cancelled = Arc::new(AtomicBool::new(false));
    snapshot
        .query(&Role::Owner, &statement, cancelled, &mut count)
        .unwrap_or_else(|error| panic!("{error}: {sql}"));
    count.0
}

fn main() {
    // Cargo itself passes `--bench`.
    let wanted: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| !a.starts_with("--"))
        .collect();
    let is_wanted = |name: &str| wanted.is_empty() || wanted.iter().any(|w| name.contains(&**w));

    let file = format!("gzsql-bench-{}.gzsql", std::process::id());
    let path = std::env::temp_dir().join(file);
    let mut db = Database::open(&path).unwrap();

    let start = Instant::now();
    execute(
        &mut db,
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT, city TEXT)",
    );
    execute(
        &mut db,
        "CREATE TABLE orders (id INT PRIMARY KEY, customer INT, day INT, total DECIMAL, note TEXT)",
    );
    insert(&mut db, "customers", CUSTOMERS, |i| {
        format!("({i}, 'customer {i}', 'city {}')", mix(i) % 100)
    });
    insert(&mut db, "orders", ORDERS, order);
    report("fill with 310,000 rows", start.elapsed(), "");
    for (name, sql) in [
        (
            "create an index on two columns",
            "CREATE INDEX cd ON orders (customer, day)",
        ),
        (
            "create an index on one column",
            "CREATE INDEX totals ON orders (total)",
        ),
    ] {
        let start = Instant::now();
        execute(&mut db, sql);
        report(name, start.elapsed(), "");
    }

    let random = |i: usize, below: usize| mix(i * 31 + 5) % below;
    type Make<'a> = &'a dyn Fn(usize) -> String;
    let queries: [(&str, Make); 16] = [
        ("find one row by its key", &|i| {
            format!("SELECT * FROM orders WHERE id = {}", random(i, ORDERS))
        }),
        ("find by two columns", &|i| {
            let customer = random(i, CUSTOMERS);
            format!("SELECT * FROM orders WHERE customer = {customer} AND day > 900")
        }),
        ("last 10 of a customer", &|i| {
            let customer = random(i, CUSTOMERS);
            format!("SELECT * FROM orders WHERE customer = {customer} ORDER BY day DESC LIMIT 10")
        }),
        ("10 largest, with an index", &|_| {
            "SELECT * FROM orders ORDER BY total DESC LIMIT 10".into()
        }),
        ("10 largest, without an index", &|_| {
            "SELECT * FROM orders ORDER BY total + 0 DESC LIMIT 10".into()
        }),
        ("smallest and largest, with an index", &|_| {
            "SELECT MIN(total), MAX(total) FROM orders".into()
        }),
        ("join one customer with the orders", &|i| {
            let customer = random(i, CUSTOMERS);
            format!(
                "SELECT c.name, o.total FROM customers c JOIN orders o ON o.customer = c.id
                    WHERE c.id = {customer}"
            )
        }),
        ("join all customers with all orders", &|_| {
            "SELECT COUNT(*) FROM customers c JOIN orders o ON o.customer = c.id".into()
        }),
        ("count all rows", &|_| "SELECT COUNT(*) FROM orders".into()),
        ("full scan with a condition", &|_| {
            "SELECT COUNT(*) FROM orders WHERE day % 7 = 3".into()
        }),
        ("read all rows", &|_| "SELECT * FROM orders".into()),
        ("group by 1000 values", &|_| {
            "SELECT day, COUNT(*), SUM(total) FROM orders GROUP BY day".into()
        }),
        ("sort all rows by a text", &|_| {
            "SELECT * FROM orders ORDER BY note".into()
        }),
        ("running total for each customer", &|_| {
            "SELECT SUM(total) OVER (PARTITION BY customer ORDER BY day) FROM orders".into()
        }),
        ("customers without orders", &|_| {
            "SELECT * FROM customers c
                WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.customer = c.id)"
                .into()
        }),
        ("last order of each customer", &|_| {
            "SELECT c.id, (SELECT MAX(day) FROM orders o WHERE o.customer = c.id)
                FROM customers c"
                .into()
        }),
    ];
    let snapshot = db.snapshot();
    for (name, sql) in queries {
        if is_wanted(name) {
            measure(name, |i| {
                read(&snapshot, &sql(i));
            });
        }
    }
    drop(snapshot);

    let name = "sort all rows with 4 MB of memory";
    if is_wanted(name) {
        db.set_sort_memory(4 << 20);
        let statement = parse("SELECT * FROM orders ORDER BY note")
            .unwrap()
            .unwrap();
        measure(name, |_| db.query(&statement, &mut Count(0)).unwrap());
        db.set_sort_memory(64 << 20);
    }

    for threads in [1, 2, 4, 8] {
        let name = format!("full scans by {threads} readers at once");
        if !is_wanted(&name) {
            continue;
        }
        let snapshot = db.snapshot();
        let done = AtomicUsize::new(0);
        let start = Instant::now();
        thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    while start.elapsed() < Duration::from_secs(1) {
                        read(&snapshot, "SELECT COUNT(*) FROM orders WHERE day % 7 = 3");
                        done.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });
        let done = done.into_inner() as f64;
        let time = start.elapsed();
        let per_second = format!("{:.0} per second", done / time.as_secs_f64());
        report(&name, time.div_f64(done), &per_second);
    }

    let mut next = ORDERS;
    let mut changes = |name: &str, sql: &dyn Fn(usize) -> String, count: usize| {
        if is_wanted(name) {
            measure(name, |_| {
                if count > 1 {
                    execute(&mut db, "BEGIN");
                }
                for _ in 0..count {
                    execute(&mut db, &sql(next));
                    next += 1;
                }
                if count > 1 {
                    execute(&mut db, "COMMIT");
                }
            });
        }
    };
    let add = |i: usize| format!("INSERT INTO orders VALUES {}", order(i));
    changes("insert one row and save it", &add, 1);
    changes("insert 1000 rows in a transaction", &add, 1000);
    let update = |i| {
        let id = random(i, ORDERS);
        format!("UPDATE orders SET total = total + 1 WHERE id = {id}")
    };
    changes("update one row and save it", &update, 1);
    changes(
        "update all rows",
        &|_| "UPDATE orders SET day = day + 1".into(),
        1,
    );
    changes(
        "delete a tenth of the rows",
        &|i| format!("DELETE FROM orders WHERE id % 10 = {}", i % 10),
        1,
    );

    drop(db);
    let _ = fs::remove_file(&path);
}
