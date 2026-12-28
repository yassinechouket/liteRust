//! The error type that every layer returns.

use std::fmt;
use std::io;

/// A `Result` whose error is [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

/// What can go wrong, grouped like SQLite's own error codes.
#[derive(Debug)]
pub enum Error {
    /// The operating system could not read or write the file (`SQLITE_IOERR`).
    Io(io::Error),
    /// The first 100 bytes are not a SQLite header that we can read (`SQLITE_NOTADB`).
    NotADatabase(&'static str),
    /// The header is valid, but the rest of the file does not match it (`SQLITE_CORRUPT`).
    Corrupt(&'static str),
    /// The file is valid, but it uses something that liteRust cannot read.
    Unsupported(&'static str),
    /// The database has no table with this name.
    NoSuchTable(String),
    /// The query has no table with this column.
    NoSuchColumn(String),
    /// There is no function with this name.
    NoSuchFunction(String),
    /// The SQL follows the grammar, but it has no result, for example after an overflow.
    Invalid(String),
    /// Another connection uses the database in a way that forbids this (`SQLITE_BUSY`).
    Locked,
    /// Another transaction has changed the same row and was faster, so this one is gone.
    ///
    /// Run it again from its `BEGIN CONCURRENT`. It then sees the new row
    /// (`SQLITE_BUSY_SNAPSHOT`).
    Conflict,
    /// A row breaks a rule of its table, such as `NOT NULL` (`SQLITE_CONSTRAINT`).
    Constraint(String),
    /// The SQL text does not follow the grammar (`SQLITE_ERROR`).
    Syntax {
        /// What is wrong.
        message: String,
        /// Where it is wrong, in bytes from the start of the text.
        position: usize,
    },
}

impl Error {
    pub(crate) fn syntax(message: impl Into<String>, position: usize) -> Self {
        Self::Syntax {
            message: message.into(),
            position,
        }
    }
}

impl Error {
    /// Nobody knows what is in the files after a failed write that we could not undo.
    pub(crate) fn must_open_again() -> Self {
        let message = "an earlier error means that the database must be opened again";
        Self::Invalid(message.to_owned())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::NotADatabase(why) => write!(f, "file is not a database: {why}"),
            Self::Corrupt(why) => write!(f, "database is corrupt: {why}"),
            Self::Unsupported(why) => write!(f, "not supported: {why}"),
            Self::Locked => f.write_str("database is locked"),
            Self::Conflict => f.write_str("another transaction has changed the same row"),
            Self::NoSuchTable(name) => write!(f, "no such table: {name}"),
            Self::NoSuchColumn(name) => write!(f, "no such column: {name}"),
            Self::NoSuchFunction(name) => write!(f, "no such function: {name}"),
            Self::Invalid(message) | Self::Constraint(message) => f.write_str(message),
            Self::Syntax { message, .. } => write!(f, "syntax error: {message}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
