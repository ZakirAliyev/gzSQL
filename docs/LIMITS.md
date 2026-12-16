# Limits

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
- Files made by version 0.1 cannot be opened. Those of all later versions can, see
  [FORMAT.md](FORMAT.md).
- `case` and `distinct` became reserved in 0.7, `current_date` and
  `current_timestamp` in 0.8: write a column with such a name in double quotes. Since
  0.13 the same is needed for a table alias `of` after `AS`.
- There are no time zones, and an index cannot be made on a part of a JSON
  document or on the result of a function.
