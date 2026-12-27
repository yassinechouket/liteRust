//! The `sqlite_schema` table, which lists everything in the database.

use crate::btree::TableCursor;
use crate::format::header::MAX_SCHEMA_FORMAT;
use crate::format::page::{PageHeader, PageNo};
use crate::format::record;
use crate::pager::Pager;
use crate::{Error, Result, Value};

/// The name of the table that holds the schema. Its tree always starts at page 1.
pub const SCHEMA_TABLE: &str = "sqlite_schema";

/// The older name of the same table, which SQLite still accepts.
pub(crate) const OLD_SCHEMA_TABLE: &str = "sqlite_master";

/// The table where `ANALYZE` stores what it has counted.
pub(crate) const STATISTICS_TABLE: &str = "sqlite_stat1";
/// Examples of the values, which some builds of SQLite store. liteRust only deletes them.
pub(crate) const SAMPLES_TABLE: &str = "sqlite_stat4";

/// Everything that the compiler needs to know about a database.
#[derive(Debug)]
pub(crate) struct Schema {
    /// The rows of `sqlite_schema`, from the oldest to the newest.
    pub(crate) objects: Vec<SchemaObject>,
    pub(crate) statistics: Vec<Statistics>,
    /// False if the file is so old that `DESC` in an index has no meaning.
    pub(crate) has_descending: bool,
}

impl Schema {
    /// Reads the schema, and what `ANALYZE` has counted.
    pub(crate) fn read(pager: &Pager) -> Result<Self> {
        let _snapshot = pager.snapshot()?;
        let objects = read_objects(pager)?;
        let mut statistics = Vec::new();
        let is_statistics = |object: &&SchemaObject| {
            object.kind == ObjectKind::Table && object.name.eq_ignore_ascii_case(STATISTICS_TABLE)
        };
        if let Some(object) = objects.iter().find(is_statistics) {
            let mut cursor = open_table(pager, object)?;
            cursor.first()?;
            while let Some(record) = cursor.record()? {
                statistics.extend(Statistics::from_row(record::decode(&record)?));
                cursor.advance()?;
            }
        }
        Ok(Self {
            objects,
            statistics,
            has_descending: pager.header().schema_format >= MAX_SCHEMA_FORMAT,
        })
    }
}

/// Reads the rows of `sqlite_schema`.
pub(crate) fn read_objects(pager: &Pager) -> Result<Vec<SchemaObject>> {
    let mut objects = Vec::new();
    let mut cursor = TableCursor::with_snapshot(pager.snapshot()?, PageNo::FIRST);
    cursor.first()?;
    while let Some(record) = cursor.record()? {
        objects.push(SchemaObject::from_row(record::decode(&record)?)?);
        cursor.advance()?;
    }
    Ok(objects)
}

/// Returns a cursor over the rows of a table.
pub(crate) fn open_table<'db>(
    pager: &'db Pager,
    object: &SchemaObject,
) -> Result<TableCursor<'db>> {
    let root = match (object.kind, object.root) {
        (ObjectKind::Table, Some(root)) => root,
        (ObjectKind::Table, None) => return Err(Error::Unsupported("the table is virtual")),
        _ => return Err(Error::Unsupported("only tables store rows of their own")),
    };
    let snapshot = pager.snapshot()?;
    let header = PageHeader::parse(root, &pager.read_page(root)?)?;
    if !header.kind.is_table() {
        return Err(Error::Unsupported("the table is WITHOUT ROWID"));
    }
    Ok(TableCursor::with_snapshot(snapshot, root))
}

/// One row of `sqlite_stat1`.
#[derive(Debug)]
pub(crate) struct Statistics {
    pub(crate) table: String,
    /// The index that was counted, or `None` for a table without an index.
    pub(crate) index: Option<String>,
    /// The number of rows. Then, for each number of columns, how many entries have the same
    /// values there on average.
    pub(crate) counts: Vec<f64>,
}

impl Statistics {
    /// Converts a row of `sqlite_stat1`, or returns `None` if it makes no sense.
    ///
    /// Anybody can change this table. SQLite also ignores what it cannot read.
    pub(crate) fn from_row(row: Vec<Value>) -> Option<Self> {
        let row: [Value; 3] = row.try_into().ok()?;
        let [Value::Text(table), index, Value::Text(counts)] = row else {
            return None;
        };
        let index = match index {
            Value::Text(index) => Some(index),
            _ => None,
        };
        // Words such as `unordered` can follow the numbers.
        let counts = counts
            .split(' ')
            .map_while(|count| count.parse::<u32>().ok());
        Some(Self {
            table,
            index,
            counts: counts.map(f64::from).collect(),
        })
    }
}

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
