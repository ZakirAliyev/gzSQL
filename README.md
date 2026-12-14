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
planner, and a server that PostgreSQL clients can connect to. It is made for
learning how databases work: do not trust it with data you cannot lose.

## Run

Needs a recent stable Rust (written with 1.100).

```sh
cargo run -- my.db        # interactive; the file is created if missing
cargo run -- my.db < f.sql
cargo test

cargo run --release -- serve my.db        # for PostgreSQL clients, port 5433
psql -h 127.0.0.1 -p 5433
```

## What works

- `CREATE TABLE [IF NOT EXISTS] t (col TYPE [rules], ...)` with INT, FLOAT, TEXT,
  BOOL and SERIAL. The rules are `NOT NULL`, `PRIMARY KEY`, `UNIQUE` and
  `DEFAULT value`.
- `ALTER TABLE t ADD col TYPE [rules]`, `DROP col`, `RENAME col TO new`,
  `RENAME TO new`
- `CREATE [UNIQUE] INDEX [IF NOT EXISTS] name ON t (col)`
- `DROP TABLE [IF EXISTS] t`, `DROP INDEX [IF EXISTS] name`
- `INSERT INTO t [(cols)] VALUES (...), (...) [RETURNING * | expr, ...]`. The
  word `DEFAULT` may stand for a value.
- `UPDATE t SET col = value, ... [WHERE ...]` and `DELETE FROM t [WHERE ...]`
- `BEGIN`, `COMMIT`, `ROLLBACK`
- Queries:

  ```sql
  SELECT [DISTINCT] * | expr [AS name], ...
  FROM t [[AS] alias]
  [[INNER] JOIN | LEFT [OUTER] JOIN t2 [[AS] alias] ON ...] ...
  [WHERE ...]
  [GROUP BY expr, ...] [HAVING ...]
  [ORDER BY expr [ASC | DESC], ...]      -- NULL counts as the smallest value
  [LIMIT n [OFFSET m]]
  ```

- `COUNT(*)`, `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`, also as `COUNT(DISTINCT expr)`.
  They leave out NULLs, and `ORDER BY` may use a name given with `AS`.
- Parameters (`$1`, `$2`, ...) when a client library sends them
- `EXPLAIN SELECT ...` shows how a query would run
- Conditions: `= <> < <= > >=`, `AND`, `OR`, `NOT`, `IS [NOT] NULL`,
  `[NOT] IN (...)`, `[NOT] BETWEEN x AND y`, `[NOT] LIKE`. In a pattern, `%` is
  any text, `_` is one character, and `\` makes the next character an ordinary
  one. Capital letters matter.
- `CASE [expr] WHEN ... THEN ... [ELSE ...] END`
- `+ - * /`. INT / INT drops the fraction; overflow and division by zero are
  errors.

`SERIAL` is an INT that gets the next number when no value is given. It goes on
after the largest number so far, including those given by hand. UNIQUE allows
many NULLs, and is checked at the end of an `UPDATE`, so `SET id = id + 1` works.

Without `ORDER BY`, the order of joined rows is not promised.

## How it works

text → `lexer` → `parser` → `engine` → `btree` → `pager` → `disk`

`server` runs the statements of all clients on one thread; `connection` speaks
the protocol with each of them.

A query goes from `engine` through `plan` (chooses how to run it) and `exec`
(runs it), then through `group` if it has groups.

- The file is made of 4 KB pages. At most 16 MB of them are kept in memory, so
  a table may be larger than RAM. (A query's result still has to fit.)
- Tables and indexes are B+Trees. An index is a tree of (value, row number).
  `PRIMARY KEY` and `UNIQUE` make an index too, which refuses equal values.
- **Planner:** it estimates row counts from the shape of the B+Trees, so no
  statistics are stored. From those it chooses the order of the tables, index or
  full scan, and for each join an index lookup or a hash table.
- **Crash safety:** a saved page is never changed in place. Changes go to free
  pages, then the header switches to the new version. A crash at any moment
  leaves either the old or the new version, and a statement is confirmed only
  after it is safely on disk.
- **Transactions** use the same mechanism: the header switches at `COMMIT`.
  Without `BEGIN`, every statement is its own transaction. A statement that
  fails inside a transaction is undone alone, and the transaction stays open.
  Closing the program without `COMMIT` undoes the transaction.
- Every page has a checksum, checked when the page is read from the file.

`tests/crash.rs` cuts the power at every write of a workload to check this.

## Server

`gzsql serve` speaks the PostgreSQL protocol. Tried with `psql` 16 and 18, `pg`
(Node), `psycopg` 3 and `asyncpg` (Python).

- **No passwords and no encryption.** The server only accepts connections from
  this computer, but every program on it can connect. Use `127.0.0.1` as the
  host; `localhost` may lead to another address.
- One thread runs all statements, one at a time, so a long query holds up the
  others. It can be cancelled (Ctrl-C in `psql`).
- One transaction is open at a time. Meanwhile other connections read the data
  as of the last commit, and their writes (and `BEGIN`) wait up to 10 seconds.
- Several statements in one message are one transaction, as in PostgreSQL.
  Unlike in PostgreSQL, an error does not end an open transaction: only the
  failed statement is undone.
- INT is sent as `bigint`, which some libraries return as text (`pg` in Node).
- There are no system tables (`pg_catalog`), so `\d` in `psql`, graphical
  clients and ORMs that need them (such as SQLAlchemy) do not work.

## Limits

- An index or a key covers one column, and `ORDER BY` does not use indexes: it reads all
  matching rows and sorts them.
- Without an equality in `ON`, a join tries every pair of rows. That is slow for
  large tables.
- A hash join keeps one of the two tables in memory.
- Tables are not reordered in a query that has a `LEFT JOIN`.
- Aggregates read all matching rows, even `COUNT(*)` and `MAX` of an indexed
  column.
- All groups of a query are kept in memory, and so are all rows that `DISTINCT`
  has to compare.
- `ALTER TABLE ... ADD` and `DROP` write the whole table again. Rules of an
  existing column cannot be changed, except with `CREATE UNIQUE INDEX` and
  `DROP INDEX`.
- The file never gets smaller. Space of deleted rows is used again by new ones.
- One program at a time can open a file. Use the server to share a database.
- Files made by version 0.1 cannot be opened. After version 0.7 has changed a
  file, older versions cannot open it.
- `case` and `distinct` became reserved in 0.7: write a column with such a name
  in double quotes.

## License

MIT, see [LICENSE](LICENSE).
