//! Reads pages from the database file.
//!
//! This version reads the file every time. Step 3 adds a cache behind the same calls.

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::Path;

use crate::format::header::{self, DatabaseHeader};
use crate::format::page::PageNo;
use crate::{Error, Result};

/// A file beside the database that holds a part of its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideFile {
    /// The `-wal` file has data. It may hold changes that the database lacks.
    Wal,
    /// The `-journal` file holds old pages of a transaction that did not finish.
    HotJournal,
}

/// Gives access to the pages of one database file.
#[derive(Debug)]
pub struct Pager {
    /// Each read first moves the position in the file. If two threads did this at
    /// the same time, one could get the page of the other. `RefCell` is not `Sync`,
    /// so the compiler rejects a pager that threads share.
    file: RefCell<File>,
    header: DatabaseHeader,
    page_count: u64,
    side_file: Option<SideFile>,
}

impl Pager {
    /// Opens a database file and checks its header.
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();

        if file_len == 0 {
            return Err(Error::Unsupported(
                "the file is empty, which SQLite reads as a database without tables",
            ));
        }

        let mut start = [0; header::LEN];
        file.read_exact(&mut start)
            .map_err(|err| match err.kind() {
                ErrorKind::UnexpectedEof => Error::NotADatabase("it is shorter than 100 bytes"),
                _ => Error::Io(err),
            })?;
        let header = DatabaseHeader::parse(&start)?;

        let side_file = find_side_file(path)?;
        // A side file can hold the missing pages, or undo the change that needed them.
        if header.is_truncated(file_len) && side_file.is_none() {
            return Err(Error::Corrupt(
                "the file has fewer pages than its header says",
            ));
        }
        Ok(Self {
            page_count: header.pages_in_file(file_len),
            file: RefCell::new(file),
            header,
            side_file,
        })
    }

    /// Returns the database header.
    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    /// Returns the number of pages in the database.
    pub fn page_count(&self) -> u64 {
        self.page_count
    }

    /// Returns the file beside the database that holds a part of its state, if any.
    pub fn side_file(&self) -> Option<SideFile> {
        self.side_file
    }

    /// Reads one page, without the reserved space at its end.
    pub fn read_page(&self, number: PageNo) -> Result<Vec<u8>> {
        if u64::from(number.get()) > self.page_count {
            return Err(Error::Corrupt("a page number is past the end of the file"));
        }
        let page_size = self.header.page_size.get();
        let mut page = vec![0; page_size as usize];

        let mut file = self.file.borrow_mut();
        file.seek(SeekFrom::Start(
            u64::from(number.get() - 1) * u64::from(page_size),
        ))?;
        file.read_exact(&mut page).map_err(|err| match err.kind() {
            ErrorKind::UnexpectedEof => Error::Corrupt("the file ends inside a page"),
            _ => Error::Io(err),
        })?;
        page.truncate(page.len() - usize::from(self.header.reserved_space));
        Ok(page)
    }
}

fn find_side_file(path: &Path) -> Result<Option<SideFile>> {
    // For a symbolic link, SQLite looks beside the target on Unix, and beside the
    // link on Windows. Looking in both places finds every change.
    for path in [path.to_owned(), fs::canonicalize(path)?] {
        let beside = |suffix: &str| {
            let mut path = OsString::from(&path);
            path.push(suffix);
            path
        };
        if first_byte(beside("-wal"))?.is_some() {
            return Ok(Some(SideFile::Wal));
        }
        // SQLite ends a transaction by deleting the journal, or by clearing its start.
        if first_byte(beside("-journal"))?.is_some_and(|byte| byte != 0) {
            return Ok(Some(SideFile::HotJournal));
        }
    }
    Ok(None)
}

/// Returns the first byte of a file, or `None` if the file is missing or empty.
fn first_byte(path: impl AsRef<Path>) -> Result<Option<u8>> {
    let mut byte = [0];
    match File::open(path) {
        Ok(mut file) => Ok((file.read(&mut byte)? > 0).then_some(byte[0])),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}
