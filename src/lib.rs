//! swagsh as a library, for `main.rs` and the fuzz targets (`fuzz/`): only
//! the modules they use are `pub`.

pub mod ast;
pub mod brace;
pub(crate) mod builtins;
pub mod cli;
pub(crate) mod collate;
pub mod env;
pub mod errfmt;
pub mod eval;
pub mod expand;
pub(crate) mod fd;
pub(crate) mod jobs;
pub(crate) mod lexer;
pub mod paint;
pub mod parser;
pub(crate) mod pattern;
pub(crate) mod prompt;
pub mod repl;
pub mod signal;
pub mod stdin_script;
pub(crate) mod sys;
pub mod unparse;
