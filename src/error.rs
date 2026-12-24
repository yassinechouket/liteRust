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
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "{err}"),
            Self::NotADatabase(why) => write!(f, "file is not a database: {why}"),
            Self::Corrupt(why) => write!(f, "database is corrupt: {why}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::NotADatabase(_) | Self::Corrupt(_) => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}
