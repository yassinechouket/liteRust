//! A database file, seen as a set of named tables.

use std::path::Path;

use crate::btree::{IndexCursor, TableCursor};
use crate::compile::compile;
use crate::format::header::{MAX_SCHEMA_FORMAT, TextEncoding};
use crate::format::page::{PageHeader, PageNo};
use crate::format::record;
use crate::pager::{CacheStats, Pager};
use crate::schema::{
    OLD_SCHEMA_TABLE, ObjectKind, SCHEMA_TABLE, STATISTICS_TABLE, Schema, SchemaObject, Statistics,
};
use crate::sql;
use crate::sql::ast::{Statement, TransactionMode};
use crate::vdbe::{self, Rows};
use crate::{Error, Result};

/// An open database.
///
/// Many connections can read the same file while one of them changes it. Each query sees the
/// state from its start, even if another connection commits while the query runs.
///
/// Do not use the same file with SQLite at the same time. On Windows, the locks of both exclude
/// each other. On Linux and macOS, they do not.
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
    /// UTF-16 text, and when SQLite must first undo a transaction from a `-journal` file.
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
        drop(pager.snapshot()?); // this finds an unfinished transaction
        Ok(Self { pager })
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
        // The program is only right for the schema of the same state.
        let snapshot = self.pager.snapshot()?;
        let program = compile(statement, &self.full_schema()?)?;
        Ok(Rows::new(snapshot, program))
    }

    /// Waits until the disk has finished one more read.
    ///
    /// Call it when [`Rows::poll_next`] returns [`Poll::Pending`](std::task::Poll::Pending) for
    /// all queries that run at the same time, and then ask all of them again. It returns at once
    /// if they do not have to wait any more. An error of the disk goes to the queries.
    pub fn wait(&self) {
        self.pager.wait();
    }

    /// Runs one or more statements, and returns how many rows they changed.
    ///
    /// After an error, the later statements do not run. The changes of the earlier ones stay.
    ///
    /// Each statement saves its own changes, except between `BEGIN` and `COMMIT`. When this
    /// function returns, the saved changes survive a crash.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Constraint`] if a row breaks a rule of its table, [`Error::Locked`] if
    /// another connection is changing the database, [`Error::Syntax`] if the text is not SQL,
    /// and the errors of [`run`](Self::run). After a syntax error, no statement has run.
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
        match statement {
            Statement::Begin(mode) => self.begin(*mode)?,
            Statement::Commit | Statement::Rollback if !self.pager.in_transaction() => {
                let action = match statement {
                    Statement::Commit => "commit",
                    _ => "rollback",
                };
                let message = format!("cannot {action} - no transaction is active");
                return Err(Error::Invalid(message));
            }
            Statement::Commit => {
                let result = self.pager.commit().map(|()| 0);
                // If somebody is only in the way, the same COMMIT can work later.
                if !matches!(result, Ok(_) | Err(Error::Locked)) {
                    self.pager.rollback();
                }
                return result;
            }
            Statement::Rollback => self.pager.rollback(),
            _ if statement.is_query() => {
                for row in self.run(statement)? {
                    row?; // nobody wants the rows
                }
            }
            _ => return self.change_rows(statement),
        }
        Ok(0)
    }

    fn begin(&mut self, mode: TransactionMode) -> Result<()> {
        // With a log, readers never wait for a writer. So `EXCLUSIVE` has nothing to add.
        if mode != TransactionMode::Deferred {
            self.pager.begin_write()?;
        }
        if self.pager.in_transaction() {
            let message = "cannot start a transaction within a transaction";
            return Err(Error::Invalid(message.to_owned()));
        }
        self.pager.begin();
        Ok(())
    }

    fn change_rows(&mut self, statement: &Statement) -> Result<u64> {
        let prepare = |db: &Self| compile(statement, &db.full_schema()?);
        let had_snapshot = self.pager.has_snapshot();
        let result = prepare(self);
        if !had_snapshot {
            // To read the schema is not yet the first read of a transaction.
            self.pager.end_snapshot();
        }
        // A statement with a mistake, or one that has nothing to do, does not need the lock.
        let mut program = result?;
        if !had_snapshot && program.is_change() {
            let cookie = self.pager.header().schema_cookie;
            self.pager.begin_write()?;
            if self.pager.header().schema_cookie != cookie {
                // Somebody has changed a table between our two looks at the database.
                program = prepare(self).inspect_err(|_| {
                    if !self.pager.in_transaction() {
                        self.pager.rollback();
                    }
                })?;
            }
        }
        vdbe::execute(program, &mut self.pager)
    }

    /// Moves all changes from the `-wal` file into the database file.
    ///
    /// This also happens on its own when the log is large, and when the database closes.
    /// Returns false if another connection uses the database, because then it is not possible.
    pub fn checkpoint(&mut self) -> Result<bool> {
        self.pager.checkpoint()
    }

    /// Reads the list of tables, indexes, views, and triggers.
    pub fn schema(&self) -> Result<Vec<SchemaObject>> {
        let mut objects = Vec::new();
        let mut cursor = TableCursor::with_snapshot(self.pager.snapshot()?, PageNo::FIRST);
        cursor.first()?;
        while let Some(record) = cursor.record()? {
            objects.push(SchemaObject::from_row(record::decode(&record)?)?);
            cursor.advance()?;
        }
        Ok(objects)
    }

    /// Reads the schema, and what `ANALYZE` has counted.
    fn full_schema(&self) -> Result<Schema> {
        let _snapshot = self.pager.snapshot()?;
        let objects = self.schema()?;
        let mut statistics = Vec::new();
        let is_statistics = |object: &&SchemaObject| {
            object.kind == ObjectKind::Table && object.name.eq_ignore_ascii_case(STATISTICS_TABLE)
        };
        if let Some(object) = objects.iter().find(is_statistics) {
            let mut cursor = self.rows(object)?;
            cursor.first()?;
            while let Some(record) = cursor.record()? {
                statistics.extend(Statistics::from_row(record::decode(&record)?));
                cursor.advance()?;
            }
        }
        Ok(Schema {
            objects,
            statistics,
            has_descending: self.pager.header().schema_format >= MAX_SCHEMA_FORMAT,
        })
    }

    /// Finds an index by its name and returns a cursor over its entries.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Invalid`] if the database has no index with this name.
    pub fn index(&self, name: &str) -> Result<IndexCursor<'_>> {
        let snapshot = self.pager.snapshot()?;
        let is_index = |object: &SchemaObject| {
            object.kind == ObjectKind::Index && object.name.eq_ignore_ascii_case(name)
        };
        let object = self.schema()?.into_iter().find(is_index);
        let object = object.ok_or_else(|| Error::Invalid(format!("no such index: {name}")))?;
        let root = object.root.ok_or(Error::Corrupt("an index has no tree"))?;
        Ok(IndexCursor::new(snapshot, root))
    }

    /// Returns how many pages this connection has read since it was opened.
    pub fn cache_stats(&self) -> CacheStats {
        self.pager.cache_stats()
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
        let snapshot = self.pager.snapshot()?;
        if is_name(SCHEMA_TABLE) || is_name(OLD_SCHEMA_TABLE) {
            return Ok(TableCursor::with_snapshot(snapshot, PageNo::FIRST));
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
        let snapshot = self.pager.snapshot()?;
        let header = PageHeader::parse(root, &self.pager.read_page(root)?)?;
        if !header.kind.is_table() {
            return Err(Error::Unsupported("the table is WITHOUT ROWID"));
        }
        Ok(TableCursor::with_snapshot(snapshot, root))
    }
}
