# The server

```sh
gzsql serve my.db 5433
gzsql connect admin@127.0.0.1:5433        # or psql -h 127.0.0.1 -p 5433 -U admin
```

`gzsql serve` speaks two protocols on the same port: its own, and that of
PostgreSQL. The second was tried with `psql` 16 and 18, `psycopg` 3 and `asyncpg`
(Python), and up to version 0.10, without passwords, with `pg` (Node).

- `gzsql connect` asks for the password, or takes it from the variable
  `GZSQL_PASSWORD`. Ctrl-C cancels the running statement.
- Rust programs can use [`gzsql::client`](../src/client.rs). For other languages,
  [PROTOCOL.md](PROTOCOL.md) describes the protocol.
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
