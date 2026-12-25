//! Gives access to the pages of a database, and keeps the pages in use in memory.
//!
//! Changes stay in memory until [`Pager::commit`] writes them into the file. This step
//! has no protection against a crash during a commit. Step 8 adds it.

mod cache;
mod freelist;

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::rc::Rc;

use crate::format::header::{self, AutoVacuum, DatabaseHeader, JournalMode, PageSize};
use crate::format::page::{self, PageKind, PageNo};
use crate::io::File;
use crate::{Error, Result};
use cache::PageCache;

/// The cache may use about this many bytes. SQLite has the same default.
const CACHE_BYTES: u32 = 2000 * 1024;

/// The bytes of one page, without the reserved space at its end.
///
/// The bytes stay the same for as long as you keep them, even if the page changes.
pub type Page = Rc<[u8]>;

/// A file beside the database that holds a part of its state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideFile {
    /// The `-wal` file has data. It may hold changes that the database lacks.
    Wal,
    /// The `-journal` file holds old pages of a transaction that did not finish.
    HotJournal,
}

/// How often the pager found a page in the cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// The page was in memory.
    pub hits: u64,
    /// The page had to be read from the file.
    pub misses: u64,
}

/// Gives access to the pages of one database file.
///
/// Many cursors can read at the same time, because reading needs only `&self`. A change
/// needs `&mut self`, so the compiler makes sure that no cursor is open during a change.
#[derive(Debug)]
pub struct Pager {
    /// Reading a page changes the cache and the position in the file. `RefCell` allows
    /// that with `&self`, and it also stops the pager from being shared between threads.
    state: RefCell<State>,
    header: DatabaseHeader,
    page_count: u64,
    /// The header and the page count after the last commit, or `None` for a new database.
    committed: Option<(DatabaseHeader, u64)>,
    side_file: Option<SideFile>,
    /// True if the operating system does not let us write to the file.
    is_read_only: bool,
    commit_state: CommitState,
}

/// What we know about the content of the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommitState {
    /// The file has all pages of the last commit.
    Complete,
    /// A commit failed. The cache still has all of its pages, so it can run again.
    Failed,
    /// The pages of a failed commit are forgotten. Nobody knows what is in the file.
    Lost,
}

#[derive(Debug)]
struct State {
    file: Box<dyn File>,
    cache: PageCache,
    stats: CacheStats,
}

impl Pager {
    /// Opens a database file, and looks for files beside it.
    ///
    /// Without the permission to write, the file can still be read. Changes are then an error.
    pub fn open(path: &Path) -> Result<Self> {
        let (file, is_read_only) = match fs::File::options().read(true).write(true).open(path) {
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                (fs::File::open(path)?, true)
            }
            file => (file?, false),
        };
        let mut pager = Self::with_side_file(Box::new(file), find_side_file(path)?)?;
        pager.is_read_only = is_read_only;
        Ok(pager)
    }

    /// Reads a database from any kind of file.
    ///
    /// The caller must make sure that the file has no `-wal` or `-journal` file with data.
    pub fn new(file: Box<dyn File>) -> Result<Self> {
        Self::with_side_file(file, None)
    }

    /// Starts a new database in a new file.
    ///
    /// The file must not exist yet. It stays empty until [`commit`](Self::commit).
    pub fn create_file(path: &Path, page_size: PageSize) -> Result<Self> {
        // SQLite would copy the old pages from such a file into the new database.
        if find_side_file(path)?.is_some() {
            return Err(Error::Unsupported(
                "the -wal or -journal file of an older database is in the same place",
            ));
        }
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create_new(true) // never overwrite a file
            .open(path)?;
        Self::create(Box::new(file), page_size)
    }

    /// Starts a new database in an empty file.
    ///
    /// The file stays empty until [`commit`](Self::commit).
    pub fn create(mut file: Box<dyn File>, page_size: PageSize) -> Result<Self> {
        if file.size()? > 0 {
            return Err(Error::Unsupported(
                "a new database needs an empty file, and this one has data",
            ));
        }
        let mut pager = Self::from_parts(file, DatabaseHeader::new(page_size), 1, None);
        pager.start_new_database();
        Ok(pager)
    }

    fn start_new_database(&mut self) {
        self.header = DatabaseHeader::new(self.header.page_size);
        self.page_count = 1;
        let root = self.insert_new_page(PageNo::FIRST);
        page::write(PageNo::FIRST, root, PageKind::TableLeaf, &[]);
    }

    fn with_side_file(mut file: Box<dyn File>, side_file: Option<SideFile>) -> Result<Self> {
        let file_len = file.size()?;
        if file_len == 0 {
            return Err(Error::Unsupported(
                "the file is empty, which SQLite reads as a database without tables",
            ));
        }

        let mut start = [0; header::LEN];
        file.read_at(0, &mut start)
            .map_err(|err| match err.kind() {
                ErrorKind::UnexpectedEof => Error::NotADatabase("it is shorter than 100 bytes"),
                _ => Error::Io(err),
            })?;
        let header = DatabaseHeader::parse(&start)?;

        // A side file can hold the missing pages, or undo the change that needed them.
        if header.is_truncated(file_len) && side_file.is_none() {
            return Err(Error::Corrupt(
                "the file has fewer pages than its header says",
            ));
        }
        let page_count = header.pages_in_file(file_len);
        let committed = Some((header.clone(), page_count));
        let mut pager = Self::from_parts(file, header, page_count, side_file);
        pager.committed = committed;
        Ok(pager)
    }

    fn from_parts(
        file: Box<dyn File>,
        header: DatabaseHeader,
        page_count: u64,
        side_file: Option<SideFile>,
    ) -> Self {
        let cache_pages = CACHE_BYTES / header.page_size.get();
        Self {
            state: RefCell::new(State {
                file,
                cache: PageCache::new(cache_pages as usize),
                stats: CacheStats::default(),
            }),
            header,
            page_count,
            committed: None,
            side_file,
            is_read_only: false,
            commit_state: CommitState::Complete,
        }
    }

    /// Returns the database header.
    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    /// Returns the number of pages in the database.
    pub fn page_count(&self) -> u64 {
        self.page_count
    }

    /// Returns the number of bytes on each page, without the reserved space.
    pub(crate) fn page_len(&self) -> usize {
        self.header.page_size.get() as usize - usize::from(self.header.reserved_space)
    }

    /// Returns the file beside the database that holds a part of its state, if any.
    pub fn side_file(&self) -> Option<SideFile> {
        self.side_file
    }

    /// Returns how often a page was found in the cache.
    pub fn cache_stats(&self) -> CacheStats {
        self.state.borrow().stats
    }

    /// Sets how many unchanged pages the cache may keep. Changed pages come on top.
    pub fn set_cache_pages(&mut self, pages: usize) {
        self.state.get_mut().cache.set_capacity(pages);
    }

    /// Returns a page from the cache, or reads it from the file.
    ///
    /// # Errors
    ///
    /// After a failed commit and a [`rollback`](Self::rollback), every call fails.
    pub fn read_page(&self, number: PageNo) -> Result<Page> {
        if self.commit_state == CommitState::Lost {
            let message = "an earlier commit failed, so the database must be opened again";
            return Err(Error::Invalid(message.to_owned()));
        }
        if u64::from(number.get()) > self.page_count {
            return Err(Error::Corrupt("a page number is past the end of the file"));
        }
        let mut state = self.state.borrow_mut();
        if let Some(page) = state.cache.get(number) {
            state.stats.hits += 1;
            return Ok(page);
        }
        state.stats.misses += 1;

        let mut page = self.empty_page();
        let bytes = Rc::make_mut(&mut page);
        state
            .file
            .read_at(self.header.page_size.offset_of(number), bytes)
            .map_err(|err| match err.kind() {
                ErrorKind::UnexpectedEof => Error::Corrupt("the file ends inside a page"),
                _ => Error::Io(err),
            })?;
        state.cache.insert(number, Rc::clone(&page));
        Ok(page)
    }

    /// Returns the bytes of a page, so that you can change them.
    ///
    /// The database header, in the first 100 bytes of page 1, belongs to the pager. Do not
    /// change it here, because a commit writes the pager's own header.
    pub fn change_page(&mut self, number: PageNo) -> Result<&mut [u8]> {
        self.check_writable()?;
        let page = self.read_page(number)?;
        Ok(self.state.get_mut().cache.change(number, page))
    }

    /// Writes all changes into the file.
    ///
    /// # Errors
    ///
    /// After an error, the file may have only a part of the changes. The pager still has
    /// all of them, so you can call this function again.
    pub fn commit(&mut self) -> Result<()> {
        if self.state.get_mut().cache.changed().is_empty() {
            return Ok(());
        }
        let mut header = self.header.clone();
        header.change_counter = header.change_counter.wrapping_add(1);
        header.page_count = u32::try_from(self.page_count).ok();
        header.sqlite_version = header::SQLITE_VERSION;
        header.write(self.change_page(PageNo::FIRST)?);

        self.commit_state = CommitState::Failed; // until the end of this function
        let file_len = self.page_count * u64::from(header.page_size.get());
        let State { file, cache, .. } = self.state.get_mut();
        // Free pages and reserved space are not written, so the file may need to grow.
        if file.size()? < file_len {
            file.set_size(file_len)?;
        }
        for (number, page) in cache.changed() {
            file.write_at(header.page_size.offset_of(*number), page)?;
        }
        file.sync()?;
        cache.mark_unchanged();
        self.commit_state = CommitState::Complete;
        self.committed = Some((header.clone(), self.page_count));
        self.header = header;
        Ok(())
    }

    /// Forgets all changes since the last commit.
    ///
    /// This cannot undo a commit that failed, because the file may already have a part of
    /// the changes. The pager then refuses all further work. With the old page count, it could
    /// use a page twice and damage a file that is still good.
    pub fn rollback(&mut self) {
        if self.commit_state == CommitState::Failed {
            self.commit_state = CommitState::Lost;
        }
        self.state.get_mut().cache.forget_changes();
        match self.committed.clone() {
            Some((header, page_count)) => {
                self.header = header;
                self.page_count = page_count;
            }
            None => self.start_new_database(),
        }
    }

    /// Notes that the list of tables has changed, so that other programs read it again.
    pub(crate) fn mark_schema_changed(&mut self) -> Result<()> {
        self.check_writable()?;
        self.header.schema_cookie = self.header.schema_cookie.wrapping_add(1);
        if self.header.schema_format == 0 {
            // The database had no table until now.
            self.header.schema_format = header::MAX_SCHEMA_FORMAT;
        }
        Ok(())
    }

    /// Returns an error if a change could damage this file.
    pub(crate) fn check_writable(&self) -> Result<()> {
        let reason = if self.is_read_only {
            "changing a file without the permission to write"
        } else if self.header.read_only {
            "a newer version of SQLite allows only reading this file"
        } else if self.header.journal_mode == JournalMode::Wal || self.side_file.is_some() {
            "changing a database that uses a -wal or -journal file"
        } else if self.header.auto_vacuum != AutoVacuum::None {
            "changing a database that shrinks by itself (auto_vacuum)"
        } else if !matches!(self.header.schema_format, 0 | header::MAX_SCHEMA_FORMAT) {
            // Records need the types for 0 and 1, which use no bytes.
            "changing a database with an old schema format"
        } else {
            return Ok(());
        };
        Err(Error::Unsupported(reason))
    }

    /// Adds a page of zeros to the cache, without reading the old content from the file.
    fn insert_new_page(&mut self, number: PageNo) -> &mut [u8] {
        let page = self.empty_page();
        let cache = &mut self.state.get_mut().cache;
        cache.remove(number);
        cache.change(number, page)
    }

    fn empty_page(&self) -> Page {
        vec![0; self.page_len()].into()
    }
}

fn find_side_file(path: &Path) -> Result<Option<SideFile>> {
    // For a symbolic link, SQLite looks beside the target on Unix, and beside the
    // link on Windows. Looking in both places finds every change.
    let mut paths = vec![path.to_owned()];
    match fs::canonicalize(path) {
        Ok(target) => paths.push(target),
        Err(err) if err.kind() == ErrorKind::NotFound => {} // a file that we will create
        Err(err) => return Err(err.into()),
    }
    for path in paths {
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
    match fs::File::open(path) {
        Ok(mut file) => Ok((file.read(&mut byte)? > 0).then_some(byte[0])),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}
