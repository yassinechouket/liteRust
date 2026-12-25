//! The SQLite file format: how bytes become headers, pages, and rows.
//!
//! These modules only convert bytes. They never open a file.
//! The format is specified at <https://www.sqlite.org/fileformat2.html>.

pub mod cell;
pub mod header;
pub mod page;
pub mod record;
pub mod varint;
pub mod wal;
