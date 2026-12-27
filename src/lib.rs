//! A small SQLite-compatible database, built to learn how SQLite and Turso work.

pub mod btree;
mod compile;
mod database;
mod error;
pub mod format;
pub mod io;
mod mvcc;
pub mod pager;
pub mod schema;
mod sorter;
pub mod sql;
mod value;
mod vdbe;

pub use database::Database;
pub use error::{Error, Result};
pub use mvcc::VersionStore;
pub use value::Value;
pub use vdbe::Rows;
