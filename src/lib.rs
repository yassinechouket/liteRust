//! A small SQLite-compatible database, built to learn how SQLite and Turso work.

pub mod btree;
mod database;
mod error;
pub mod format;
pub mod io;
pub mod pager;
pub mod schema;
pub mod sql;
mod value;

pub use database::Database;
pub use error::{Error, Result};
pub use value::Value;
