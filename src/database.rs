//! A database file, seen as a set of named tables.

use std::path::Path;

use crate::btree::TableCursor;
use crate::format::header::TextEncoding;
use crate::format::page::{PageHeader, PageNo};
use crate::format::record;
use crate::pager::{Pager, SideFile};
use crate::schema::{OLD_SCHEMA_TABLE, ObjectKind, SCHEMA_TABLE, SchemaObject};
use crate::{Error, Result};

/// An open database.
///
/// Only one thread can use it, so this does not compile:
///
/// ```compile_fail,E0277
/// fn share_between_threads<T: Sync>() {}
/// share_between_threads::<literust::Database>();
/// ```
#[derive(Debug)]
pub struct Database {
    pager: Pager,
}

impl Database {
    /// Opens a database file for reading.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if we could show wrong data. This happens for
    /// UTF-16 text, and when a part of the data is in a `-wal` or `-journal` file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let pager = Pager::open(path.as_ref())?;
        if pager.header().text_encoding != TextEncoding::Utf8 {
            return Err(Error::Unsupported("the database stores text as UTF-16"));
        }
        match pager.side_file() {
            None => Ok(Self { pager }),
            Some(SideFile::Wal) => Err(Error::Unsupported(
                "the -wal file may hold newer changes, which we cannot read yet",
            )),
            Some(SideFile::HotJournal) => Err(Error::Unsupported(
                "the -journal file shows an unfinished transaction, which we cannot undo yet",
            )),
        }
    }

    /// Reads the list of tables, indexes, views, and triggers.
    pub fn schema(&self) -> Result<Vec<SchemaObject>> {
        let mut objects = Vec::new();
        let mut cursor = TableCursor::new(&self.pager, PageNo::FIRST);
        cursor.first()?;
        while let Some(record) = cursor.record()? {
            objects.push(SchemaObject::from_row(record::decode(&record)?)?);
            cursor.advance()?;
        }
        Ok(objects)
    }

    /// Finds a table by its name and returns a cursor over its rows.
    ///
    /// Upper and lower case are the same in a table name, as in SQL.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NoSuchTable`] if the name is unknown, and otherwise the
    /// errors of [`rows`](Self::rows).
    pub fn table(&self, name: &str) -> Result<TableCursor<'_>> {
        let is_name = |known: &str| known.eq_ignore_ascii_case(name);
        if is_name(SCHEMA_TABLE) || is_name(OLD_SCHEMA_TABLE) {
            return Ok(TableCursor::new(&self.pager, PageNo::FIRST));
        }
        let object = self
            .schema()?
            .into_iter()
            .find(|object| {
                matches!(object.kind, ObjectKind::Table | ObjectKind::View) && is_name(&object.name)
            })
            .ok_or_else(|| Error::NoSuchTable(name.to_owned()))?;
        self.rows(&object)
    }

    /// Returns a cursor over the rows of a table from [`schema`](Self::schema).
    ///
    /// The records hold the values as they are stored. An `INTEGER PRIMARY KEY` is
    /// NULL, virtual generated columns are missing, and rows from before an
    /// `ALTER TABLE ... ADD COLUMN` are shorter.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if the rows are not in a table B-tree.
    pub fn rows(&self, object: &SchemaObject) -> Result<TableCursor<'_>> {
        let root = match (object.kind, object.root) {
            (ObjectKind::Table, Some(root)) => root,
            (ObjectKind::Table, None) => return Err(Error::Unsupported("the table is virtual")),
            _ => return Err(Error::Unsupported("only tables store rows of their own")),
        };
        let header = PageHeader::parse(root, &self.pager.read_page(root)?)?;
        if !header.kind.is_table() {
            return Err(Error::Unsupported("the table is WITHOUT ROWID"));
        }
        Ok(TableCursor::new(&self.pager, root))
    }
}
