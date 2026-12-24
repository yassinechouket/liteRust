//! The `sqlite_schema` table, which lists everything in the database.

use crate::format::page::PageNo;
use crate::{Error, Result, Value};

/// The name of the table that holds the schema. Its tree always starts at page 1.
pub const SCHEMA_TABLE: &str = "sqlite_schema";

/// The older name of the same table, which SQLite still accepts.
pub(crate) const OLD_SCHEMA_TABLE: &str = "sqlite_master";

/// What a schema entry describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectKind {
    /// A table, which may be a virtual table.
    Table,
    /// An index of a table.
    Index,
    /// A stored query.
    View,
    /// Statements that run when a table changes.
    Trigger,
}

/// One row of `sqlite_schema`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaObject {
    /// What the entry describes.
    pub kind: ObjectKind,
    /// The name of the object.
    pub name: String,
    /// The table that the object belongs to. For a table, this is its own name.
    pub table_name: String,
    /// The first page of the B-tree. Views, triggers, and virtual tables have none.
    pub root: Option<PageNo>,
    /// The `CREATE` statement. Indexes that SQLite adds by itself have none.
    pub sql: Option<String>,
}

impl SchemaObject {
    /// Converts a row of `sqlite_schema`.
    pub(crate) fn from_row(row: Vec<Value>) -> Result<Self> {
        const BAD_ROW: Error = Error::Corrupt("a row of sqlite_schema is not valid");

        let row: [Value; 5] = row.try_into().map_err(|_| BAD_ROW)?;
        let [
            Value::Text(kind),
            Value::Text(name),
            Value::Text(table_name),
            root,
            sql,
        ] = row
        else {
            return Err(BAD_ROW);
        };
        let kind = match kind.as_str() {
            "table" => ObjectKind::Table,
            "index" => ObjectKind::Index,
            "view" => ObjectKind::View,
            "trigger" => ObjectKind::Trigger,
            _ => return Err(BAD_ROW),
        };
        let root = match root {
            Value::Null => None,
            Value::Integer(number) => PageNo::new(u32::try_from(number).map_err(|_| BAD_ROW)?),
            _ => return Err(BAD_ROW),
        };
        let sql = match sql {
            Value::Null => None,
            Value::Text(sql) => Some(sql),
            _ => return Err(BAD_ROW),
        };
        Ok(Self {
            kind,
            name,
            table_name,
            root,
            sql,
        })
    }
}
