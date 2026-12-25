//! A database file, seen as a set of named tables.

use std::path::Path;

use crate::btree::TableCursor;
use crate::compile::compile;
use crate::format::header::TextEncoding;
use crate::format::page::{PageHeader, PageNo};
use crate::format::record;
use crate::pager::{Pager, SideFile};
use crate::schema::{OLD_SCHEMA_TABLE, ObjectKind, SCHEMA_TABLE, SchemaObject};
use crate::sql;
use crate::sql::ast::Statement;
use crate::vdbe::{self, Rows};
use crate::{Error, Result};

/// An open database.
///
/// It shows the file as it was when you opened it. If another program changes the file, open it
/// again. Step 8 adds locks, which also protect a query that is still running.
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
    /// Opens a database file. Without the permission to write, you can still read it.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if we could show wrong data. This happens for
    /// UTF-16 text, and when a part of the data is in a `-wal` or `-journal` file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::new(Pager::open(path.as_ref())?)
    }

    /// Uses the pages of a pager, whose file can also be in memory.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`open`](Self::open).
    pub fn new(pager: Pager) -> Result<Self> {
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

    /// Starts a query. The rows come one at a time, while the program runs.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Syntax`] if the text is not SQL, and the errors of [`run`](Self::run).
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let db = literust::Database::open("people.db")?;
    /// for row in db.query("SELECT name FROM users WHERE age > 50")? {
    ///     println!("{}", row?[0]);
    /// }
    /// # Ok::<(), literust::Error>(())
    /// ```
    pub fn query(&self, sql: &str) -> Result<Rows<'_>> {
        match sql::parse(sql)?.as_slice() {
            [statement] => self.run(statement),
            statements => Err(Error::Invalid(format!(
                "expected one statement, but found {}",
                statements.len()
            ))),
        }
    }

    /// Starts a query that is already parsed. `EXPLAIN` is a query for every statement.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if liteRust cannot run the statement yet, and other errors
    /// if a table, a column, or a function does not exist.
    pub fn run(&self, statement: &Statement) -> Result<Rows<'_>> {
        if !statement.is_query() {
            let message = "this statement changes the database, so it needs `execute`";
            return Err(Error::Invalid(message.to_owned()));
        }
        Ok(Rows::new(&self.pager, compile(statement, &self.schema()?)?))
    }

    /// Runs one or more statements, and returns how many rows they changed.
    ///
    /// Each statement saves its own changes. After an error, the changes of the earlier
    /// statements stay, and the later statements do not run.
    ///
    /// Nothing protects the file yet if the computer stops during a change, or if two programs
    /// change it at the same time. Step 8 adds this.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Constraint`] if a row breaks a rule of its table, [`Error::Syntax`] if
    /// the text is not SQL, and the errors of [`run`](Self::run). After a syntax error, no
    /// statement has run.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// let mut db = literust::Database::open("people.db")?;
    /// db.execute("CREATE TABLE pets(name TEXT NOT NULL, age INT)")?;
    /// let count = db.execute("INSERT INTO pets VALUES ('Rex', 3), ('Tom', 5)")?;
    /// assert_eq!(count, 2);
    /// # Ok::<(), literust::Error>(())
    /// ```
    pub fn execute(&mut self, sql: &str) -> Result<u64> {
        let mut count = 0;
        for statement in sql::parse(sql)? {
            count += self.change(&statement)?;
        }
        Ok(count)
    }

    /// Runs a statement that is already parsed, and returns how many rows it changed.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`execute`](Self::execute).
    pub fn change(&mut self, statement: &Statement) -> Result<u64> {
        let program = compile(statement, &self.schema()?)?;
        vdbe::execute(program, &mut self.pager)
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
