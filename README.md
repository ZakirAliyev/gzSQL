<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.png">
    <img src="assets/logo-light.png" alt="gzSQL" width="480">
  </picture>
</h1>

<p align="center">
  <a href="https://github.com/ZakirAliyev/gzSQL/actions/workflows/ci.yml"><img src="https://github.com/ZakirAliyev/gzSQL/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
</p>

A small SQL database written from scratch in Rust, with no dependencies.

It has its own SQL parser, B+Tree storage, crash-safe transactions, a query
planner, users with passwords and rights, backups while it is in use, queries on the
data of an earlier time, and a server that its own client and those of PostgreSQL can connect to. It is made for learning how databases work: do
not trust it with data you cannot lose.

## Run

Needs a recent stable Rust (written with 1.100).

```sh
cargo run -- my.db        # interactive; the file is created if missing
cargo run -- my.db < f.sql
cargo test
cargo bench --bench speed  # how long everyday work takes; `-- sort` runs a part

cargo run --release -- serve my.db        # a server on port 5433
cargo run --release -- connect            # its client, in another terminal
psql -h 127.0.0.1 -p 5433                 # works too

cargo run --release -- check my.db        # looks for damage
cargo run --release -- restore copy.gzsql new.db
```

## What works

- `CREATE TABLE [IF NOT EXISTS] t (col TYPE [rules], ...)`, see the types below.
  The rules are `NOT NULL`, `PRIMARY KEY`, `UNIQUE`, `REFERENCES` (see foreign
  keys below) and `DEFAULT value`, which may be `NOW()` or `CURRENT_DATE`.
  A key may have several columns: `PRIMARY KEY (a, b)`, `UNIQUE (a, b)`.
- `ALTER TABLE t ADD col TYPE [rules]`, `DROP col`, `RENAME col TO new`,
  `RENAME TO new`
- `CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON t (col, ...)`, with up to 8
  columns
- `CREATE VIEW [IF NOT EXISTS] name [(cols)] AS query`
- `DROP TABLE [IF EXISTS] t`, `DROP INDEX [IF EXISTS] name`,
  `DROP VIEW [IF EXISTS] name`
- `INSERT INTO t [(cols)] VALUES (...), (...) [RETURNING * | expr, ...]`. The
  word `DEFAULT` may stand for a value. `INSERT INTO t [(cols)] query` inserts
  the rows of a query.
- `UPDATE t SET col = value, ... [WHERE ...]` and `DELETE FROM t [WHERE ...]`
- `BEGIN`, `COMMIT`, `ROLLBACK`
- `CREATE USER`, `ALTER USER`, `DROP USER`, `GRANT`, `REVOKE`, see users below
- `SHOW TABLES`, `SHOW USERS`, `SHOW HISTORY`
- `FROM t AS OF '2026-12-01'` and `KEEP HISTORY`, see looking back below
- `BACKUP TO 'file'` and `VACUUM`, see backups below
- Queries:

  ```sql
  [WITH name [(cols)] AS (query), ...]
  SELECT [DISTINCT] * | t.* | expr [AS name], ...
  FROM t [AS OF time] [[AS] alias]       -- t is a table, a view or (query)
  [[INNER] JOIN | LEFT [OUTER] JOIN t2 [[AS] alias] ON ...] ...
  [WHERE ...]
  [GROUP BY expr, ...] [HAVING ...]
  [UNION [ALL] | INTERSECT | EXCEPT SELECT ...] ...
  [ORDER BY expr [ASC | DESC], ...]      -- NULL counts as the smallest value
  [LIMIT n [OFFSET m]]
  ```

- Queries inside expressions, also in `INSERT`, `UPDATE` and `DELETE`:
  `(query)` with one column and at most one row, `[NOT] EXISTS (query)` and
  `x [NOT] IN (query)`. They may use columns of the query around them.

- `COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, also as `COUNT(DISTINCT expr)`.
  They leave out NULLs, and `ORDER BY` may use a name given with `AS`.
- Parameters (`$1`, `$2`, ...) when a client library sends them
- `EXPLAIN query` shows how a query would run. It does not show the queries
  inside expressions, and it runs those that do not depend on a row.
- Conditions: `= <> < <= > >=`, `AND`, `OR`, `NOT`, `IS [NOT] NULL`,
  `[NOT] IN (...)`, `[NOT] BETWEEN x AND y`, `[NOT] LIKE`. In a pattern, `%` is
  any text, `_` is one character, and `\` makes the next character an ordinary
  one. Capital letters matter.
- `CASE [expr] WHEN ... THEN ... [ELSE ...] END`
- `+ - * / %`. INT / INT drops the fraction; overflow and division by zero are
  errors. `||` joins texts.
- `CAST(expr AS TYPE)`, also written `expr::TYPE`

`SERIAL` is an INT that gets the next number when no value is given. It goes on
after the largest number so far, including those given by hand. UNIQUE allows
many NULLs, and is checked at the end of an `UPDATE`, so `SET id = id + 1` works.

Without `ORDER BY`, the order of rows is not promised. Neither is the order of
rows that are equal under `ORDER BY`: it depends on the plan. Add a key as the
last column where it matters, as with `LIMIT` and `OFFSET`.

### Indexes

```sql
CREATE INDEX orders_user ON orders (user_id, day);
```

Such an index finds the rows of one `user_id`, or those of one `user_id` and a
range of days. It does not help to find a day alone: conditions must begin with
the first column. It also gives the rows in order, so
`WHERE user_id = 7 ORDER BY day DESC LIMIT 10` reads ten rows, and
`MAX(day) ... WHERE user_id = 7` reads one. `EXPLAIN` shows which index is used.

### Foreign keys

```sql
CREATE TABLE orders (
  id SERIAL PRIMARY KEY,
  user_id INT REFERENCES users ON DELETE CASCADE,   -- or users (col)
  city TEXT,
  FOREIGN KEY (city) REFERENCES cities (name)
)
```

`ON DELETE` may be `NO ACTION` or `RESTRICT` (both refuse, and are the default),
`CASCADE` or `SET NULL`. A foreign key has one column. The column referred to
must be a `PRIMARY KEY` or `UNIQUE` by itself and have the same type. Keys are
checked at the end of each statement, so the order of the rows in it does not
matter. A table, column or index that a key needs cannot be dropped.

The referring column gets no index by itself. Make one if rows of the other
table are deleted often, or each such statement reads the whole table.

### Views

A view is a stored query that runs each time it is used. It can be read like a
table but not changed. A table can be dropped while a view uses it; the view then
gives an error until the table is back.

### Window functions

```sql
SELECT name, city, RANK() OVER (PARTITION BY city ORDER BY total DESC) FROM users;
SELECT day, SUM(total) OVER (ORDER BY day ROWS BETWEEN 6 PRECEDING AND CURRENT ROW)
FROM days;
```

`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `NTILE(n)`, `LAG` and `LEAD`
`(expr [, distance [, default]])`, `FIRST_VALUE`, `LAST_VALUE`, and `COUNT`,
`SUM`, `AVG`, `MIN`, `MAX`. They may stand in `SELECT` and `ORDER BY`. With
`ORDER BY` but without `ROWS`, a window goes from the first row to the last one
that is equal to the current row.

### Users and rights

```sql
CREATE USER admin PASSWORD '...' SUPERUSER;   -- the first one must be a SUPERUSER
CREATE USER aysel PASSWORD '...';
GRANT SELECT, INSERT ON orders, users TO aysel;
REVOKE INSERT ON orders FROM aysel;
ALTER USER aysel PASSWORD '...';              -- also SUPERUSER, NOSUPERUSER
DROP USER aysel;
```

- As long as there are no users, the server lets everybody in, with all rights.
  From the first `CREATE USER` on, everybody must log in.
- A `SUPERUSER` may do everything. Others may do with the rows of a table what
  they have been granted: `SELECT`, `INSERT`, `UPDATE`, `DELETE` or `ALL`. Tables,
  indexes, views and users are made, changed and dropped only by a `SUPERUSER`;
  but everybody may change their own password.
- `UPDATE` and `DELETE` also need `SELECT` if they read columns, as in `WHERE`,
  and so does `RETURNING`.
- To show a part of a table, make a view of it and grant `SELECT` on the view.
  Whoever may read the view needs no right on its tables.
- `ON DELETE CASCADE` and `SET NULL` do their work whatever the rights are.
- Rights count at once, also for connections that are open already.
- `SHOW TABLES` and `SHOW USERS` show others only what concerns them.
- `gzsql my.db` asks for no password: whoever can read the file can read the data,
  as it is not encrypted. New files can be opened only by the account that made
  them (not on Windows). This is also the way back in after a forgotten password.
- Passwords are not stored, only what is needed to check them (SCRAM-SHA-256).

### Looking back in time

```sql
KEEP HISTORY FOR 7 DAYS;                          -- or FOREVER; off at first
SELECT * FROM users AS OF '2026-12-16 10:30';     -- the rows of that time, in UTC
SELECT * FROM users AS OF DATE_ADD('hour', -1, NOW());

-- Bring back what was deleted by mistake:
INSERT INTO users SELECT * FROM users AS OF '2026-12-16 10:30'
  WHERE id NOT IN (SELECT id FROM users);
```

- `AS OF` shows a table as it was after the last change saved until then, with the
  columns and indexes of that time. Tables that were dropped or renamed since are
  found under their old names. A view shows the tables of that time.
- Each table in a query has its own `AS OF`, so a query can compare two times.
- The history begins when `KEEP HISTORY` is run. A change of the time span counts at
  once; what is older goes with the next changes. `KEEP NO HISTORY` deletes all of it.
- **The file grows** by the pages that each change replaces, about 30 KB for a small
  one. Many rows changed in one statement or transaction need far less than one by
  one. `SHOW HISTORY` tells how much there is.
- **Deleted data stays readable** in the file until its time is over.
- Only a `SUPERUSER` can run `KEEP HISTORY` and `SHOW HISTORY`. For `AS OF` the rights
  of now count, and they belong to a table and not to its name: only a `SUPERUSER`
  can read tables that were dropped.
- A backup contains no history, and `VACUUM` does not run while history is kept.

### Backups and the size of the file

```sql
BACKUP TO 'copy.gzsql';   -- a copy of the last saved state in a new file
VACUUM;                   -- makes the file of the database as small as possible
```

- Both need a `SUPERUSER` and cannot run inside a transaction.
- **`BACKUP`** works while others read and write, and nobody waits for it. It reads
  all data and checks it on the way. The file appears under its name only when it is
  complete; an existing file is never overwritten. On a server, the file is made on
  the server's computer, by the account that runs it.
- A backup is a database like any other, with users and passwords, and is not
  encrypted. Keep it on another disk.
- **To restore**, stop the server and run `gzsql restore copy.gzsql new.db`. It
  checks the whole backup first, and needs a name that is not taken. Then start the
  server with `new.db`.
- `gzsql check my.db` reads everything and compares the indexes with their tables.
  It changes nothing, but cannot run while the database is open for writing.
- **`VACUUM`** writes all rows anew without gaps, first behind the others and then
  to the front, and cuts off the rest. Meanwhile the file may grow by as much as the
  data needs. Queries go on, changes wait. If an old query runs for more than 10
  seconds it gives up with an error, and the file may stay larger until it is run
  again. A crash at any moment
  loses nothing.

### Types

| Type | Holds |
| --- | --- |
| `INT` | whole numbers of 64 bits |
| `DECIMAL`, `DECIMAL(10, 2)` | exact numbers of up to 38 digits, for money. The second form rounds to 2 digits after the point and refuses more than 10 in all |
| `FLOAT` | fast but inexact numbers of 64 bits |
| `TEXT`, `BOOL` | text in UTF-8; `true` and `false` |
| `DATE` | `'2026-12-14'`, years 1 to 9999 |
| `TIMESTAMP` | `'2026-12-14 10:30:15.5'`, to the microsecond, always in UTC. A time with an offset such as `+04:00` is turned into UTC |
| `BLOB` | bytes, written `'\x00ff'` |
| `JSON` | a document, kept in one form: keys in order, no spaces |
| `SERIAL` | an INT that counts up |

`1.5` is a DECIMAL and `1.5e0` a FLOAT. A calculation with both gives a FLOAT.
What has more than 38 digits is rounded after the point. A division that does not
end gets at least 16 digits. Casts round half away from zero: 2.5 becomes 3.

### Functions

- **Text:** `LENGTH`, `UPPER`, `LOWER`, `TRIM`, `LTRIM`, `RTRIM`,
  `SUBSTR(text, start [, length])`, `LEFT`, `RIGHT`, `REPLACE(text, old, new)`,
  `STRPOS(text, part)`, `LPAD`, `RPAD`, `CONCAT`. `UPPER` and `LOWER` follow no
  language's own rules, so `i` becomes `I` and not `İ`.
- **Numbers:** `ABS`, `ROUND(n [, digits])`, `FLOOR`, `CEIL`, `SQRT`, `POWER`
- **Any type:** `COALESCE`, `NULLIF`, `GREATEST`, `LEAST`
- **Dates:** `NOW()`, `CURRENT_DATE`, `CURRENT_TIMESTAMP`,
  `EXTRACT(YEAR FROM d)`, `DATE_TRUNC('month', d)`, `DATE_ADD('day', 7, d)`, and
  `DATE_DIFF('day', from, to)`, which counts whole units. The units are second,
  minute, hour, day, week, month, quarter and year; `EXTRACT` also knows dow,
  isodow, doy and epoch. `date + 7` and `date - date` count in days.
- **JSON:** `data -> 'name'` and `data -> 0` give a part as JSON, `->>` as TEXT.
  `JSON_TYPEOF`, `JSON_ARRAY_LENGTH`

## How it works

text → `lexer` → `parser` → `engine` → `btree` → `pager` → `disk`

`server` runs the changes of all clients on one thread and each query on the
thread of its client; `connection` (PostgreSQL's protocol) and `native` (our own)
speak with each of them.

A query goes from `engine` through `bind` (finds what the names stand for and
checks types) to `query`, which uses `plan` (chooses how to read the tables),
`exec` (reads and joins them), `group`, `window` and `sort`. Changes of rows go through
`changes`, which keeps `UNIQUE` and the foreign keys.

- The file is made of 4 KB pages. At most 64 MB of them are kept in memory, and
  as much again for pages that are not saved yet, so a table may be larger than
  RAM. So may a query's result: rows are passed on as they are found.
- Tables and indexes are B+Trees. An index is a tree of (values, row number).
  `PRIMARY KEY` and `UNIQUE` make an index too, which refuses equal values.
- **Planner:** it estimates row counts from the shape of the B+Trees, so no
  statistics are stored. From those it chooses the order of the tables, index or
  full scan, and for each join an index lookup or a hash table. Where only a few
  rows are wanted, reading in the order of an index can save the sorting.
- **Sorting:** what needs more than 64 MB is sorted in parts, which go to
  temporary files and are merged. The files disappear by themselves, even after
  a crash.
- **Reading and writing at once:** a query reads the version that was saved when
  it began. As saved pages are never changed in place, any number of threads can
  read them while others write. Old pages are used again once nobody reads them.
- Only the columns that a query uses are read from each row.
- **Queries inside queries:** one that does not depend on the row around it runs
  once, before the plan is made, so its result can lead to an index. One that
  does depend runs once for each different value. If it looks for a column without
  an index, it makes one in memory for the time of the statement.
- Conditions on a view, or on a query in `FROM`, are moved into it when that
  cannot change the result, so they can use the indexes of its tables.
- **Crash safety:** a saved page is never changed in place. Changes go to free
  pages, then the header switches to the new version. A crash at any moment
  leaves either the old or the new version, and a statement is confirmed only
  after it is safely on disk.
- **History** uses it too: an old version is there as long as its pages are not used
  again. A B+Tree with the time of each version holds the root of its catalog and the
  pages that become free when it is dropped.
- **Transactions** use the same mechanism: the header switches at `COMMIT`.
  Without `BEGIN`, every statement is its own transaction. A statement that
  fails inside a transaction is undone alone, and the transaction stays open.
  Closing the program without `COMMIT` undoes the transaction.
- Every page has a checksum, checked when the page is read from the file.

`tests/crash.rs` cuts the power at every write of a workload to check this.
`tests/random.rs` makes up tables, changes and queries, and compares a database that
has indexes and little memory with one that has neither. `GZSQL_SEEDS=1000 cargo test
--release --test random` runs it for longer.

## Server

```sh
gzsql serve my.db 5433
gzsql connect admin@127.0.0.1:5433        # or psql -h 127.0.0.1 -p 5433 -U admin
```

`gzsql serve` speaks two protocols on the same port: its own, and that of
PostgreSQL. The second was tried with `psql` 16 and 18, `psycopg` 3 and `asyncpg`
(Python), and up to version 0.10, without passwords, with `pg` (Node).

- `gzsql connect` asks for the password, or takes it from the variable
  `GZSQL_PASSWORD`. Ctrl-C cancels the running statement.
- Rust programs can use [`gzsql::client`](src/client.rs). For other languages,
  [docs/PROTOCOL.md](docs/PROTOCOL.md) describes the protocol.
- **No encryption.** So the server only accepts connections from this computer. Use
  `127.0.0.1` as the host; `localhost` may lead to another address. From another
  computer, go through SSH, which encrypts everything:
  `ssh -L 5433:127.0.0.1:5433 you@server`, then connect to `127.0.0.1` there.
- A password is never sent when logging in, but `CREATE USER` and `ALTER USER`
  contain it as text, and `psql` writes it to its history.
- Queries of different connections run at the same time, and neither wait for
  changes nor hold them up. Rows are sent while they are found. A query can be
  cancelled.
- Changes run one at a time, and so do the queries inside a transaction. One
  transaction is open at a time. Meanwhile other connections read the data
  as of the last commit, and their writes (and `BEGIN`) wait up to 10 seconds.
- Several statements in one message are one transaction, as in PostgreSQL.
  Unlike in PostgreSQL, an error does not end an open transaction: only the
  failed statement is undone.
- INT is sent as `bigint`, which some libraries return as text (`pg` in Node).
- All types are sent under the numbers of their PostgreSQL relatives, so
  libraries turn them into their own dates, decimals and documents.
- `DEALLOCATE` forgets a prepared statement of a PostgreSQL client.
- There are no system tables (`pg_catalog`), so `\d` in `psql`, graphical
  clients and ORMs that need them (such as SQLAlchemy) do not work.

## Limits

- Any user who may connect can begin a transaction, which holds up the changes of
  all others until it ends.
- Rights are for whole tables and views, not for columns. There are no groups of
  users.
- Passwords are compared byte by byte. Some PostgreSQL clients rewrite rare
  characters in a password first, and then it does not fit.
- An index is read in order only if all its columns go in one direction:
  `ORDER BY a, b DESC` reads `a` in order and sorts the rest.
- Each query runs on one thread.
- The server keeps the whole result in memory for queries inside a transaction
  and for clients that fetch a result in parts.
- While a slow query reads an old version, the space of deleted and changed rows
  cannot be used again, so the file may grow.
- Without an equality in `ON`, a join tries every pair of rows. That is slow for
  large tables.
- A hash join keeps one of the two tables in memory.
- Tables are not reordered in a query that has a `LEFT JOIN`.
- Aggregates read all matching rows, even `COUNT(*)`. Only `MIN` and `MAX` of
  indexed columns do not, if there is no `GROUP BY` and no other aggregate.
- All groups of a query are kept in memory, and so are all rows that `DISTINCT`,
  `UNION`, `INTERSECT` or `EXCEPT` has to compare, all rows of a query with
  window functions, and those of a `WITH` query that is used several times.
- `GROUP BY` with an expression that has a query inside is not recognized in `SELECT`.
  Give it a name in a query in `FROM` and group by that.
- Windows is new here: asking for the password and Ctrl-C in `gzsql connect` were not
  tried there by hand yet.
- Not supported: `WITH RECURSIVE`, `INTERSECT ALL`, `EXCEPT ALL`, keys with
  `ON UPDATE CASCADE`, windows with `RANGE` or a name. Foreign keys cannot be
  added to or removed from an existing column.
- A window whose start moves, such as `ROWS 1000 PRECEDING`, is added up again for
  each row.
- Queries can be nested 50 deep, views included.
- `ALTER TABLE ... ADD` and `DROP` write the whole table again. Rules of an
  existing column cannot be changed, except with `CREATE UNIQUE INDEX` and
  `DROP INDEX`.
- If the clock of the computer is set back, changes get the time of the last one until
  the clock has caught up.
- The file gets smaller only with `VACUUM`. Without it, the space of deleted rows is
  used again by new ones.
- One program at a time can open a file. Use the server to share a database.
- Files made by version 0.1 cannot be opened. After a version has changed
  a file, older versions cannot open it.
- `case` and `distinct` became reserved in 0.7, `current_date` and
  `current_timestamp` in 0.8: write a column with such a name in double quotes. Since
  0.13 the same is needed for a table alias `of` after `AS`.
- There are no time zones, and an index cannot be made on a part of a JSON
  document or on the result of a function.

## License

MIT, see [LICENSE](LICENSE).
