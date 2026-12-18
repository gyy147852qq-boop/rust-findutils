//! A dependency-free Rust reimplementation of GNU findutils: `find` + `xargs`.
//!
//! The crate is split into small, testable modules:
//! - [`glob`]: shell wildcard matching used by `-name` / `-path` / `-iname`
//! - [`regexlite`]: a tiny backtracking regex engine for `-regex` / `-iregex`
//! - [`find`]: the `find` expression parser, evaluator and directory walker
//! - [`xargs`]: the `xargs` input tokenizer, batcher and parallel runner

pub mod find;
pub mod glob;
pub mod regexlite;
pub mod xargs;
