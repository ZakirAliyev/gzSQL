# The file of gzSQL, format 4

This describes every byte of a database file. Version 1.0 writes it, and all later
versions 1.x read and write it. It is for those who change gzSQL, and for those who
want to read a file with another program.

## What is promised

- Every version 1.x opens the files of every earlier version, from 0.2 on. Nothing has
  to be exported.
- A file made by a later 1.x also opens in an earlier one, as long as it holds nothing
  that came later. If it does, the earlier one refuses it with the message "this file
  needs a newer version of gzSQL" and leaves it as it is.
- Opening a file of an older format does not turn it into the newest one. The first
  change does, and programs before that format cannot open it any more.
- A file is the same on all systems and can be copied between them, while no program has
  it open. To copy one in use, run `BACKUP TO`.

## Rules for a change of the format

1. What is written here never gets another meaning.
2. Something new in the file gets its own bit in `needs` (see the header), set only in
   files that hold it. A program that knows the bit must also know what it stands for.
3. `tests/files` holds a file of each earlier format, made by the program of that time.
   `tests/format.rs` opens them all. Add one with every new bit, and never replace one.
4. Views are stored as SQL. So a word that can be a name in 1.0 must stay one in 1.x, and
   a query must keep its meaning.

## Pages

The file is a row of pages of 4096 bytes. Page `n` begins at byte `4096 * n`. Numbers
are little-endian unless something else is said. `u8`, `u16`, `u32` and `u64` have no
sign, `i32`, `i64` and `i128` have one, `f64` is an IEEE 754 number.

The checksum is the CRC-32 of gzip and PNG.

### Header: pages 0 and 1

Both pages hold the same, so that one is always good.

| At | Type | Meaning |
| --- | --- | --- |
| 0 | 8 bytes | `GZSQL004` |
| 8 | u64 | number of the commit, one more each time |
| 16 | u32 | number of pages in the file |
| 20 | u32 | root of the catalog, or 0 if it is empty |
| 24 | u32 | first page of the free list, or 0 |
| 28 | u32 | root of the history, or 0 if there is none |
| 32 | i64 | when this commit was made, or 0 if that is not known |
| 40 | i64 | for how many microseconds old versions are kept; 0 is not at all, the largest i64 is forever |
| 48 | u64 | the largest number that a table, view or user has had, or 0 if that is not known |
| 56 | u64 | `needs`: one bit for each addition to the format that this file uses. In version 1.0 there are none, so it is 0 |
| 64 | | zeros |
| 4092 | u32 | checksum of bytes 0 to 4091 |

Times are microseconds since 1970-01-01 in UTC.

To open a file, take the good copy with the larger commit number. If a copy has the
right checksum but a later format than 4, or an unknown bit in `needs`, do not open the
file, whatever the other copy says. The checksum stays at 4092 and the format in the
first 8 bytes for good, so this can always be told apart from damage.

### All other pages

| At | Type | Meaning |
| --- | --- | --- |
| 0 | u32 | checksum of the page's number (as u32) followed by bytes 4 to 4095 |
| 4 | u8 | kind: 1 leaf, 2 inner node, 3 overflow, 4 free list |
| 5 | u8 | 0 |
| 6 | u16 | count |
| 8 | | content |

Each page is used for one thing only: a tree, the free list, or nothing. The content of
a page that is listed as free has no meaning.

**Free list.** At 8 the next page of the list (u32, 0 at the end), then from 12 on
`count` numbers of free pages (u32).

### How a commit works

A page that the last commit uses is never overwritten. Changed pages go to free places
or to the end, with all their parents up to the root. Then the file is flushed, page 0
is written, the file is flushed again, and page 1 is written. Only pages that the new
header no longer uses are free after that.

## B+Trees

Tables, indexes, the catalog and the history are trees from keys to values. Keys are
bytes and sort as such. A key has up to 600 bytes. An empty tree has the root 0.

At 8, a node has `count + 1` positions (u16) in the page. Cell `i` goes from position
`i` to position `i + 1`.

| Node | Cell |
| --- | --- |
| leaf | length of the key (u16), key, length of the value (u32), value |
| inner | length of the key (u16), key, page of the child (u32) |

The key in an inner node is not larger than any key in its child, and larger than all in
the child before. That of the first child has no meaning.

If key and value together have more than 1000 bytes, the first overflow page (u32) stands
in place of the value. An **overflow** page has the next one at 8 (u32, 0 at the end) and
up to 4084 bytes of the value from 12 on.

## Values

These parts are used below. A `text` is its length in bytes (u32) and then UTF-8. A
`list` is the number of items (u32) and then the items. A `bool` is a u8, 0 or 1.

A value is a u8 and what follows it:

| u8 | Type | Content |
| --- | --- | --- |
| 0 | NULL | nothing |
| 1 | INT | i64 |
| 2 | FLOAT | f64 |
| 3 | TEXT | text |
| 4 | BOOL | bool |
| 5 | DECIMAL | digits after the point (u8), then the number without the point (i128) |
| 6 | DATE | days since 1970-01-01 (i32) |
| 7 | TIMESTAMP | microseconds since 1970-01-01 in UTC (i64) |
| 8 | BLOB | length (u32), bytes |
| 9 | JSON | text without spaces, with the keys in order and no key twice |

## Tables

The key is the number of the row (u64, **big-endian**), the value all values of the row,
one after the other, in the order of the columns. Row numbers start at 1 and are not used
twice.

## Indexes

The key is the key of each column, one after the other, and then the number of the row
(u64, big-endian). The value is empty. The key of a column is 0 for NULL. Otherwise it is
1 and then:

| Type | Content |
| --- | --- |
| INT, TIMESTAMP | 8 bytes, big-endian, with the first bit turned |
| DATE | 4 bytes, big-endian, with the first bit turned |
| BOOL | 0 or 1 |
| FLOAT | 8 bytes, big-endian. Negative numbers have all bits turned, others the first one. -0 counts as 0 |
| TEXT, JSON, BLOB | the first bytes, where 0 becomes 0 255, and then 0 0 |
| DECIMAL | 1 for zero. Others: 2 if it is positive, 0 if negative; then the number of digits before the point plus 100 (less than 100 for 0.01), the digits plus 1 without zeros at either end, and 0. If the number is negative, all bytes after the first are turned |

Of a TEXT, JSON or BLOB at most 256 bytes are in the key, divided by the number of columns
in the index and rounded down. So two values may have the same key, and only the row tells.

## Catalog

The key is the number of the table, view or user (u64, big-endian). They share their
numbers, and no number is used twice. The first 4 bytes tell what it is: `FF FF FF FF` for
a view, `FE FF FF FF` for a user, and anything else is the length of a table's name.

**Table**

1. text: name; u32: root of its tree; u64: number of the next row
2. list of columns: text name, u8 type (as before a value), bool `NOT NULL`
3. list of indexes: text name, u32 first column, u32 root
4. for each column: bool `SERIAL`, then the value of `DEFAULT`
5. for each index: u8, where 0 is plain, 1 `UNIQUE` and 2 `PRIMARY KEY`
6. i64: the largest number that the `SERIAL` column has had
7. for each column: bool whether the default is `NOW()`, then of `DECIMAL(p, s)` p and s
   (u8 each), or 0 and 0
8. list of foreign keys: u32 column, u64 number of the other table, u32 column there, u8
   `ON DELETE`, where 0 refuses, 1 is `CASCADE` and 2 `SET NULL`
9. for each index: list of its other columns (u32)

Columns are counted from 0. In files of older versions it may end after 3, 6, 7 or 8. What
is missing then is: no `SERIAL`, no default, plain indexes, no foreign keys, one column.

**View:** after the 4 bytes, text: name; text: its query; list of texts: names of the
columns, empty if none were given.

**User:** after the 4 bytes, text: name; u64: a random number; bool: `SUPERUSER`; 16 bytes:
salt; u32: iterations; 32 bytes: StoredKey; 32 bytes: ServerKey (both as in
SCRAM-SHA-256); list of rights: u64 number of the table or view, u8 rights, where 1 is
`SELECT`, 2 `INSERT`, 4 `UPDATE` and 8 `DELETE`, added up.

## History

The key is when a version was saved (i64, big-endian, with the first bit turned) and the
number of its commit (u64, big-endian). The value is the root of its catalog (u32), and
then each page (u32) that this version used and the next one does not. These become free
when the version is dropped, which is always done with the oldest one first. The current
version is only in the header.

## Earlier formats

| First bytes | Versions | Difference |
| --- | --- | --- |
| `GZSQL003` | 0.13 | the checksum is at 56 and covers bytes 0 to 55; there is no `needs` |
| `GZSQL002` | 0.2 to 0.12 | the checksum is at 28 and covers bytes 0 to 27; nothing after the free list |
| `GZSQL001` | 0.1 | another format, which cannot be opened |
