//! gzSQL: a small SQL database written from scratch.
//!
//! A statement travels through the modules in this order:
//! text -> `lexer` (tokens) -> `parser` (AST) -> `engine` (runs it) -> `btree` -> `pager`
//! -> `disk`.
//! Between the last two, `cache` keeps the pages that all threads share.
//!
//! A query goes from `engine` through `bind` (finds what names stand for, checks
//! types) to `query`, which runs it with the help of `plan` (chooses how to read the
//! tables), `exec` (reads and joins them), `expr` (conditions), `group`, `window` and
//! `sort`. Queries inside queries go the same way. Changes of rows go from
//! `engine` through `changes`, which keeps the rules of the tables.
//!
//! `engine::Snapshot` is a saved version of the database that other threads can read
//! while it changes. `server` gives one to every query.
//!
//! `history` keeps old versions, which `bind` looks up for `AS OF`.
//!
//! `compact` writes all data anew without gaps, for BACKUP and VACUUM.
//!
//! `server` hears two protocols on one port: `connection` speaks that of PostgreSQL
//! and `native` our own, whose messages are in `wire`; `client` is the other side of
//! it. Who may log in is checked by `login` (with `sha256`), and what they may do by
//! `users`: `engine` asks it before changes, `bind` for each table that is read.

pub mod ast;
pub mod bind;
pub mod btree;
pub mod cache;
pub mod catalog;
pub mod changes;
pub mod client;
pub mod codec;
pub(crate) mod compact;
pub mod connection;
pub mod datetime;
pub mod decimal;
pub mod describe;
pub mod disk;
pub mod engine;
pub mod error;
pub mod exec;
pub mod expr;
pub mod functions;
pub mod group;
pub mod history;
pub mod json;
pub mod lexer;
pub mod login;
pub mod native;
pub mod pager;
pub mod parser;
pub mod plan;
pub mod query;
pub mod server;
pub mod sha256;
pub mod show;
pub mod sort;
pub mod users;
pub mod value;
pub mod window;
pub(crate) mod wire;
