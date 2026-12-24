//! A small SQLite-compatible database, built to learn how SQLite and Turso work.

mod error;
pub mod format;
mod value;

pub use error::{Error, Result};
pub use value::Value;
