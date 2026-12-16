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

It has its own SQL parser, B+Tree storage, crash-safe transactions, a query planner,
users with passwords and rights, backups while it is in use, queries on the data of an
earlier time, and a server that its own client and those of PostgreSQL can connect to.
It is made for learning how databases work: do not trust it with data you cannot lose.

**[Try it in your browser](https://zakiraliyev.github.io/gzSQL/)**, without installing
anything.

## Install

Download the file for your system from the
[latest release](https://github.com/ZakirAliyev/gzSQL/releases/latest) and unpack it. It
holds one program, `gzsql`, which needs nothing else. In a terminal on macOS or Linux:

```sh
curl -fsSLO https://github.com/ZakirAliyev/gzSQL/releases/latest/download/gzsql-macos-arm64.tar.gz
tar xzf gzsql-macos-arm64.tar.gz
./gzsql-macos-arm64/gzsql my.db
```

| System | File |
| --- | --- |
| macOS, Apple chip | `gzsql-macos-arm64.tar.gz` |
| macOS, Intel chip | `gzsql-macos-x86_64.tar.gz` |
| Linux (glibc 2.35 or later) | `gzsql-linux-x86_64.tar.gz`, `gzsql-linux-arm64.tar.gz` |
| Windows | `gzsql-windows-x86_64.zip` |

`SHA256SUMS` beside them has their checksums. The programs are not signed, so macOS and
Windows may warn about a file that was downloaded with a browser.

With a recent stable Rust (written with 1.100) you can also build it:

```sh
cargo install --locked --git https://github.com/ZakirAliyev/gzSQL
```

## Use

```sh
gzsql my.db                      # interactive; the file is created if missing
gzsql my.db < file.sql

gzsql serve my.db                # a server on port 5433
gzsql connect                    # its client, in another terminal
psql -h 127.0.0.1 -p 5433        # works too

gzsql check my.db                # looks for damage
gzsql restore copy.gzsql new.db  # makes a database of a backup
```

```sql
CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, city TEXT);
INSERT INTO users (name, city) VALUES ('Aysel', 'Bakı'), ('Orxan', 'Gəncə');
SELECT city, COUNT(*) FROM users GROUP BY city;

KEEP HISTORY FOR 7 DAYS;
DELETE FROM users;
SELECT * FROM users AS OF '2026-12-16 10:30';            -- as it was then
```

## Documentation

It is also on the [website](https://zakiraliyev.github.io/gzSQL/sql.html).

- [SQL](docs/SQL.md): statements, types, functions, users, history and backups
- [The server](docs/SERVER.md): connecting from programs and other computers
- [Limits](docs/LIMITS.md): what it does not do, or does slowly
- [How it works](docs/INTERNALS.md): storage, planner, transactions
- [The file](docs/FORMAT.md): every byte of it, and which versions can open it
- [The protocol](docs/PROTOCOL.md): for writing a client in another language

Files that version 1.0 writes will open in every later 1.x.

## Work on it

```sh
cargo test
cargo bench --bench speed  # how long everyday work takes; `-- sort` runs a part
```

The browser version is in [demo](demo) and the website in [site](site). With
`rustup target add wasm32-wasip1` and Node.js, `node site/build.mjs` builds both into
`target/site`.

## License

MIT, see [LICENSE](LICENSE).
