# The gzSQL protocol, version 1

This is for those who want to write a client in another language. The client in
Rust is [src/client.rs](../src/client.rs), the server's side
[src/native.rs](../src/native.rs).

It runs over TCP, by default on port 5433. Nothing is encrypted. The same port also
takes PostgreSQL clients; the server tells them apart by the first byte.

## Messages

First the client sends the 6 bytes `gzSQL\x01`, where the last byte is the version
of the protocol. After that, both sides send messages:

| Bytes | Meaning |
| --- | --- |
| 1 | a letter that tells the kind of message |
| 4 | the length of the rest, with these 4 bytes: a u32, **big-endian** |
| length - 4 | the content |

A message of the client may have up to 10,000 bytes of content before the login is
done, and 256 MB after it.

In the content, numbers are **little-endian**. These parts are used below:

| Part | Form |
| --- | --- |
| `u8`, `u32`, `i32`, `i64`, `i128`, `f64` | a number; `i` has a sign, `f64` is a float |
| `bool` | a `u8`, 0 or 1 |
| `text` | `u32` number of bytes, then the bytes in UTF-8 |
| `list of x` | `u32` number of items, then each item |
| `value` | a `u8` with its type, then its data, see below |

| Type | Number | Data |
| --- | --- | --- |
| NULL | 0 | none |
| INT | 1 | `i64` |
| FLOAT | 2 | `f64`, not NaN or infinite |
| TEXT | 3 | `text` |
| BOOL | 4 | `bool` |
| DECIMAL | 5 | `u8` digits after the point (up to 38), `i128` all digits: 12.50 is 2, 1250 |
| DATE | 6 | `i32`, days since 1970-01-01 |
| TIMESTAMP | 7 | `i64`, microseconds since 1970-01-01 00:00 UTC |
| BLOB | 8 | `u32` number of bytes, then the bytes |
| JSON | 9 | `text` |

## Logging in

1. The client sends `L`: `text` user name, then 32 random bytes.
2. If the database has no users, the server goes on with step 4. Otherwise it sends
   `A`: 16 bytes of salt, `u32` iterations, 32 random bytes.
3. The client sends `P`: 32 bytes, the proof that it knows the password.
4. The server sends `W`, and the client is logged in:
   - `bool` whether there was a password
   - 32 bytes, the server's own proof (zeros if there was no password)
   - `u32` number and `u32` secret of the connection, for cancelling
   - `text` version of the server, such as `0.11.0`

The proofs are made as in SCRAM-SHA-256 (RFC 5802 and 7677), but over the bytes of
these messages:

```text
talk        = content of L + content of A
salted      = PBKDF2-HMAC-SHA-256(password, salt, iterations, 32 bytes)
client key  = HMAC(salted, "Client Key")
proof       = client key XOR HMAC(SHA-256(client key), talk)
server proof = HMAC(HMAC(salted, "Server Key"), talk)
```

The client must compare the server's proof with its own calculation, and hang up if
they differ or if the proof is missing after a challenge: then the server does not
know the user. It should also refuse fewer than 4096 iterations, with which a false
server could find out the password more easily.

If the login fails, the server sends `E` and closes the connection. It does not tell
whether there is such a user. The client has 10 seconds for each of its messages, and
60 for the proof, because somebody may have to type the password.

## Statements

The client sends `Q`: `text` one SQL statement, then `list of value` for its
parameters `$1`, `$2` and so on. The server answers with:

1. If the statement returns rows, one `C`: a `list` of columns, each a `text` name
   and a `u8` type number from the table above. A value in the column is of this type
   or NULL.
2. Any number of `R`: rows, one after the other up to the end of the message. A row is
   a `value` for each column.
3. At the end, one of these:
   - `D`, all went well:
     - `text` what was done, such as `SELECT`, `INSERT` or `CREATE TABLE`. It is
       `SKIPPED` if `IF EXISTS` or `IF NOT EXISTS` left nothing to do, and empty if
       there was no statement
     - `value` number of rows as an INT, or NULL if it has no meaning
     - `bool` whether a transaction is open
   - `E`, an error, which may also come after some rows:
     - `text` code
     - `text` message
     - `bool` whether a transaction is open

Then the server waits for the next `Q`. An error does not end a transaction: only the
failed statement is undone. To end the connection, close it; a transaction that is
open is undone.

The codes are those of PostgreSQL:

| Code | Meaning |
| --- | --- |
| 42601 | the statement cannot be understood |
| 42000 | it cannot be run, such as for a wrong name or a division by zero |
| 23505 | two equal values in `PRIMARY KEY` or `UNIQUE` |
| 23502 | NULL in a `NOT NULL` column |
| 23503 | a foreign key does not allow it |
| 42501 | the user does not have the right |
| 28P01 | wrong user name or password |
| 55P03 | the transaction of another connection took too long |
| 57014 | the statement was cancelled |
| 58030 | the disk, or another part of the system, gave an error |
| XX001 | the database file is damaged |

If a message does not have the right form, the server closes the connection without an
answer.

## Cancelling

To stop a running statement, open a second connection and send `gzSQL\x01`, then `X`:
`u32` number and `u32` secret of the first connection, from its `W`. The server closes
the second connection without an answer. On the first one the statement ends with the
error 57014, or as usual if it was done already.
