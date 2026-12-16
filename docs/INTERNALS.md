# How gzSQL works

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
