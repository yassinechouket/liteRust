//! A database file, seen as a set of named tables.

use std::path::Path;
use std::sync::Arc;

use crate::btree::{IndexCursor, TableCursor};
use crate::compile::compile;
use crate::format::header::{JournalMode, TextEncoding};
use crate::format::page::PageNo;
use crate::mvcc::{self, Connection, VersionStore};
use crate::pager::{CacheStats, Pager};
use crate::schema::{
    OLD_SCHEMA_TABLE, ObjectKind, SCHEMA_TABLE, Schema, SchemaObject, open_table, read_objects,
};
use crate::sql;
use crate::sql::ast::{Statement, TransactionMode};
use crate::vdbe::{self, Reader, Rows, Undo};
use crate::{Error, Result};

/// An open database.
///
/// Many connections can read the same file while one of them changes it. Each query sees the
/// state from its start, even if another connection commits while the query runs.
///
/// Do not use the same file with SQLite at the same time. On Windows, only one of them can write,
/// and a checkpoint of SQLite fails while liteRust is reading. On Linux and macOS, they do not see
/// each other's locks at all, so a query can fail or see changes that are too new.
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
    /// The connection to a version store, if many transactions can write at the same time.
    connection: Option<Connection>,
}

impl Database {
    /// Opens a database file. Without the permission to write, you can still read it.
    ///
    /// The only exception is a database after a crash with a [`VersionStore`]. Its newest rows are
    /// not in the file yet, and somebody with the permission must open it first.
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
        let mut pager = check_encoding(pager)?;
        if pager.header().journal_mode == JournalMode::Versions {
            mvcc::recover(&mut pager)?;
        }
        drop(pager.snapshot()?); // this finds an unfinished transaction
        Ok(Self {
            pager,
            connection: None,
        })
    }

    /// Opens a database file whose transactions share a [`VersionStore`].
    ///
    /// Many of them can then change rows at the same time, if they start with
    /// `BEGIN CONCURRENT`. A statement outside of a transaction does this too.
    ///
    /// `BEGIN` without this word starts a transaction that does not use the store. It can also
    /// change tables and indexes, but nobody else can commit before it ends.
    ///
    /// Each thread needs its own connection. SQLite cannot read the file until the last one is
    /// closed. If SQLite has the file open at that moment, liteRust must open it once more later,
    /// because the newest rows are still in the log of the store.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Locked`] if somebody writes to the database without this store, or while
    /// a transaction that has started with a plain `BEGIN` is running. The other errors are those
    /// of [`open`](Self::open).
    pub fn open_shared(path: impl AsRef<Path>, store: &Arc<VersionStore>) -> Result<Self> {
        Self::join(store, || Pager::open(path.as_ref()))
    }

    /// The same as [`open_shared`](Self::open_shared) for the pages of a pager.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`open_shared`](Self::open_shared).
    pub fn with_store(pager: Pager, store: &Arc<VersionStore>) -> Result<Self> {
        Self::join(store, || Ok(pager))
    }

    fn join(store: &Arc<VersionStore>, open: impl FnOnce() -> Result<Pager>) -> Result<Self> {
        let (pager, connection) = Connection::join(store, || check_encoding(open()?))?;
        Ok(Self {
            pager,
            connection: Some(connection),
        })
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
        let (reader, snapshot) = match &self.connection {
            Some(connection) if !self.pager.in_transaction() => {
                let (transaction, snapshot) = connection.begin_query(&self.pager)?;
                (Reader::Owned(transaction), snapshot)
            }
            connection => {
                let transaction = connection.as_ref().and_then(Connection::transaction);
                let reader = transaction.map_or(Reader::None, Reader::Shared);
                (reader, self.pager.snapshot()?)
            }
        };
        // The program is only right for the schema of the same state.
        let program = compile(statement, &Schema::read(&self.pager)?)?;
        Ok(Rows::new(snapshot, reader, program))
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
            Statement::Commit => self.commit()?,
            Statement::Rollback => self.rollback(),
            _ if statement.is_query() => {
                for row in self.run(statement)? {
                    row?; // nobody wants the rows
                }
            }
            _ if self.connection.is_some() && !self.pager.in_transaction() => {
                return self.change_alone(statement);
            }
            _ => return self.change_rows(statement),
        }
        Ok(0)
    }

    fn commit(&mut self) -> Result<()> {
        let result = match &mut self.connection {
            Some(connection) => connection.commit(&mut self.pager),
            None => self.pager.commit(),
        };
        // If somebody is only in the way, the same COMMIT can work later.
        if !matches!(result, Ok(()) | Err(Error::Locked)) {
            self.rollback();
        }
        result
    }

    fn rollback(&mut self) {
        match &mut self.connection {
            Some(connection) => connection.rollback(&mut self.pager),
            None => self.pager.rollback(),
        }
    }

    fn begin(&mut self, mode: TransactionMode) -> Result<()> {
        let is_nested = self.pager.in_transaction();
        match &mut self.connection {
            Some(connection) if !is_nested => {
                return match mode {
                    TransactionMode::Concurrent => connection.begin_concurrent(&self.pager),
                    _ => connection.begin_exclusive(&mut self.pager),
                };
            }
            None if mode == TransactionMode::Concurrent => {
                let message = "BEGIN CONCURRENT needs a database with a version store";
                return Err(Error::Invalid(message.to_owned()));
            }
            // With a log, readers never wait for a writer. So `EXCLUSIVE` has nothing to add.
            None if mode != TransactionMode::Deferred => self.pager.begin_write()?,
            _ => {}
        }
        if is_nested {
            let message = "cannot start a transaction within a transaction";
            return Err(Error::Invalid(message.to_owned()));
        }
        self.pager.begin();
        Ok(())
    }

    /// Runs a statement in its own transaction of the version store.
    fn change_alone(&mut self, statement: &Statement) -> Result<u64> {
        let mode = if statement.changes_rows() {
            TransactionMode::Concurrent
        } else {
            TransactionMode::Immediate
        };
        loop {
            self.begin(mode)?;
            let result = self.change_rows(statement);
            // After an error, only the rows that `OR FAIL` keeps are still there.
            let committed = if self.pager.in_transaction() {
                self.commit()
            } else {
                Ok(())
            };
            match committed {
                // Nobody has seen a result yet, so the statement can start again.
                Err(Error::Conflict) => {}
                Err(error) => {
                    self.rollback();
                    return Err(error);
                }
                Ok(()) => return result,
            }
        }
    }

    fn change_rows(&mut self, statement: &Statement) -> Result<u64> {
        let transaction = self.connection.as_mut();
        if let Some(transaction) = transaction.and_then(Connection::transaction_mut) {
            if !statement.changes_rows() {
                let message = "changing the schema inside BEGIN CONCURRENT";
                return Err(Error::Unsupported(message));
            }
            let program = compile(statement, &Schema::read(&self.pager)?)?;
            let (result, undo) = vdbe::execute_concurrent(program, &self.pager, transaction);
            if result.is_err() && undo == Undo::Transaction {
                self.rollback();
            }
            return result;
        }

        let prepare = |db: &Self| compile(statement, &Schema::read(&db.pager)?);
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
        let result = vdbe::execute(program, &mut self.pager);
        if !self.pager.in_transaction() && self.connection.is_some() {
            self.rollback(); // `OR ROLLBACK` has ended the transaction, and the store must know
        }
        result
    }

    /// Moves all changes from the `-wal` file into the database file.
    ///
    /// This also happens on its own when the log is large, and when the database closes.
    /// Returns false if another connection uses the database, because then it is not possible.
    pub fn checkpoint(&mut self) -> Result<bool> {
        match &mut self.connection {
            Some(connection) if !self.pager.in_transaction() => {
                connection.checkpoint(&mut self.pager)
            }
            _ => self.pager.checkpoint(),
        }
    }

    /// Reads the list of tables, indexes, views, and triggers.
    pub fn schema(&self) -> Result<Vec<SchemaObject>> {
        read_objects(&self.pager)
    }

    /// Finds an index by its name and returns a cursor over its entries.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Invalid`] if the database has no index with this name.
    pub fn index(&self, name: &str) -> Result<IndexCursor<'_>> {
        self.check_has_no_store()?;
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
        self.check_has_no_store()?;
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
        self.check_has_no_store()?;
        open_table(&self.pager, object)
    }

    /// These cursors only see the B-trees, and a store has newer rows.
    fn check_has_no_store(&self) -> Result<()> {
        if self.connection.is_some() {
            return Err(Error::Unsupported(
                "a cursor on a database with a version store",
            ));
        }
        Ok(())
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            connection.leave(&mut self.pager);
        }
    }
}

fn check_encoding(pager: Pager) -> Result<Pager> {
    if pager.header().text_encoding != TextEncoding::Utf8 {
        return Err(Error::Unsupported("the database stores text as UTF-16"));
    }
    Ok(pager)
}
