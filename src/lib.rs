//! gzSQL: a small SQL database written from scratch.
//!
//! A statement travels through the modules in this order:
//! text -> `lexer` (tokens) -> `parser` (AST) -> `engine` (runs it) -> `btree` -> `pager`
//! (cache) -> `disk`. A query goes from `engine` through `plan` (chooses how to run
//! it) and `exec` (runs it, with `expr` for conditions and `group` for
//! GROUP BY) before it gets to `btree`.

pub mod ast;
pub mod btree;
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
pub mod server;
pub mod value;
