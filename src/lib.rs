//! gzSQL: a small SQL database written from scratch.
//!
//! A statement travels through the modules in this order:
//! text -> `lexer` (tokens) -> `parser` (AST) -> `engine` (runs it) -> `btree` -> `pager`
//! (cache) -> `disk`.
//!
//! A query goes from `engine` through `bind` (finds what names stand for, checks
//! types) to `query`, which runs it with the help of `plan` (chooses how to read the
//! tables), `exec` (reads and joins them), `expr` (conditions), `group` and
//! `window`. Queries inside queries go the same way. Changes of rows go from
//! `engine` through `changes`, which keeps the rules of the tables.

pub mod ast;
pub mod bind;
pub mod btree;
pub mod catalog;
pub mod changes;
pub mod codec;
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
pub mod json;
pub mod lexer;
pub mod pager;
pub mod parser;
pub mod plan;
pub mod query;
pub mod server;
pub mod value;
pub mod window;
