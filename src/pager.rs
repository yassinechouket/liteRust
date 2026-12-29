//! Gives access to the pages of a database, and keeps the pages in use in memory.
//!
//! Changes stay in memory until [`Pager::commit`] writes them into the log. The log is a second
//! file, and a crash cannot damage the pages that are already in either of them.

mod cache;
mod freelist;
mod transaction;
mod wal;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::rc::Rc;
use std::task::Poll;

pub use transaction::Snapshot;

use crate::format::header::{self, AutoVacuum, DatabaseHeader, JournalMode, PageSize};
use crate::format::page::{self, PageKind, PageNo};
use crate::io::{Completion, Disk, File, FileName, Lock, RealDisk};
use crate::{Error, Result};
use cache::PageCache;
use transaction::{Access, Mark};
use wal::Wal;

/// The cache may use about this many bytes. SQLite has the same default.
const CACHE_BYTES: u32 = 2000 * 1024;

/// The bytes of one page, without the reserved space at its end.
///
/// The bytes stay the same for as long as you keep them, even if the page changes.
pub type Page = Rc<[u8]>;

/// How often the pager found a page in the cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// The page was in memory.
    pub hits: u64,
    /// The page had to be read from the log or from the database file.
    pub misses: u64,
}

/// Gives access to the pages of one database.
///
/// Many cursors can read at the same time, because reading needs only `&self`. A change
/// needs `&mut self`, so the compiler makes sure that no cursor is open during a change.
///
/// Other connections can change the files at any time. Take a [`snapshot`](Self::snapshot)
/// before you read. Without one, you see the pages of the last transaction of this connection,
/// and nobody makes sure that they are still there.
#[derive(Debug)]
pub struct Pager {
    /// Reading a page changes the cache and the position in the file. `RefCell` allows
    /// that with `&self`, and it also stops the pager from being shared between threads.
    state: RefCell<State>,
    header: Cell<DatabaseHeader>,
    page_count: Cell<u64>,
}

#[derive(Debug)]
struct State {
    disk: Box<dyn Disk>,
    /// The database file.
    file: Box<dyn File>,
    wal: Wal,
    cache: PageCache,
    /// The pages that are on their way from the disk. They belong to the current snapshot.
    reads: HashMap<PageNo, Completion>,
    stats: CacheStats,
    access: Access,
    /// How many [`Snapshot`]s exist.
    readers: usize,
    /// The locked `-lock` file, if this connection belongs to a version store.
    ///
    /// The store then decides who may write, and no other program can.
    store_lock: Option<Box<dyn File>>,
    /// True between `BEGIN` and `COMMIT`.
    in_transaction: bool,
    /// The state after the last commit, or `None` for a new database.
    committed: Option<Mark>,
    /// The state before the current statement of a longer transaction.
    statement: Option<Mark>,
    condition: Condition,
    /// This connection has saved something, so it should also clean up.
    has_committed: bool,
}

/// Whether we can use the files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Condition {
    Good,
    /// A `-journal` file holds old pages of a transaction that SQLite did not finish.
    HotJournal,
    /// A commit failed, and its frames could not be removed. Nobody knows what is in the log.
    Lost,
}

impl Pager {
    /// Opens a database file and its log.
    ///
    /// Without the permission to write, the database can still be read. Changes are then an
    /// error.
    pub fn open(path: &Path) -> Result<Self> {
        Self::new(Box::new(RealDisk::new(path)?))
    }

    /// Opens a database from any kind of disk.
    pub fn new(disk: Box<dyn Disk>) -> Result<Self> {
        let Some(file) = disk.open(FileName::Database)? else {
            let err = std::io::Error::new(ErrorKind::NotFound, "the database file does not exist");
            return Err(err.into());
        };
        // We do not know the real header yet.
        let pager = Self::from_parts(disk, file, DatabaseHeader::new(PageSize::DEFAULT));
        pager.load_header()?;
        Ok(pager)
    }

    /// Creates a database without tables in a new file. The file must not exist yet.
    pub fn create_file(path: &Path, page_size: PageSize) -> Result<Self> {
        let disk = RealDisk::new(path)?;
        // SQLite would copy the old pages from such a file into the new database.
        if has_data(&disk, FileName::Log)? || has_hot_journal(&disk)? {
            return Err(Error::Unsupported(
                "the -wal or -journal file of an older database is in the same place",
            ));
        }
        fs::File::options()
            .write(true)
            .create_new(true) // never overwrite a file
            .open(path)?;
        Self::create(Box::new(disk), page_size)
    }

    /// Creates a database without tables in an empty file.
    ///
    /// The file is a complete database when this function returns. So the first transaction needs
    /// no special case. It uses the log, like all others.
    pub fn create(disk: Box<dyn Disk>, page_size: PageSize) -> Result<Self> {
        let mut file = disk.create(FileName::Database)?;
        // SQLite could be using the empty file already.
        if !file.try_lock(Lock::Exclusive)? {
            return Err(Error::Locked);
        }
        if file.size()? > 0 {
            return Err(Error::Unsupported(
                "a new database needs an empty file, and this one has data",
            ));
        }
        let mut root = vec![0; page_size.get() as usize];
        page::write(PageNo::FIRST, &mut root, PageKind::TableLeaf, &[]);
        let header = DatabaseHeader {
            change_counter: 1,
            page_count: Some(1),
            sqlite_version: header::SQLITE_VERSION,
            journal_mode: JournalMode::Wal,
            ..DatabaseHeader::new(page_size)
        };
        header.write(&mut root);
        file.write_at(0, &root)?;
        file.sync()?;
        drop(file);
        Self::new(disk)
    }

    fn from_parts(disk: Box<dyn Disk>, file: Box<dyn File>, header: DatabaseHeader) -> Self {
        Self {
            state: RefCell::new(State {
                disk,
                file,
                wal: Wal::default(),
                cache: PageCache::new((CACHE_BYTES / header.page_size.get()) as usize),
                reads: HashMap::new(),
                stats: CacheStats::default(),
                access: Access::None,
                readers: 0,
                store_lock: None,
                in_transaction: false,
                committed: None,
                statement: None,
                condition: Condition::Good,
                has_committed: false,
            }),
            header: Cell::new(header),
            page_count: Cell::new(1),
        }
    }

    /// Returns the database header.
    pub fn header(&self) -> DatabaseHeader {
        self.header.get()
    }

    /// Returns the number of pages in the database.
    pub fn page_count(&self) -> u64 {
        self.page_count.get()
    }

    /// Returns the number of bytes on each page, without the reserved space.
    pub(crate) fn page_len(&self) -> usize {
        let header = self.header.get();
        header.page_size.get() as usize - usize::from(header.reserved_space)
    }

    /// Returns the number of frames that the log had when we last looked.
    pub fn log_frames(&self) -> u64 {
        self.state.borrow().wal.frames()
    }

    /// Returns true if SQLite must first undo an unfinished transaction.
    ///
    /// The old pages are in a `-journal` file. We cannot read them, so we refuse to read the
    /// database at all.
    pub fn has_hot_journal(&self) -> bool {
        self.state.borrow().condition == Condition::HotJournal
    }

    /// Returns how often a page was found in the cache.
    pub fn cache_stats(&self) -> CacheStats {
        self.state.borrow().stats
    }

    /// Sets how many unchanged pages the cache may keep. Changed pages come on top.
    pub fn set_cache_pages(&mut self, pages: usize) {
        self.state.get_mut().cache.set_capacity(pages);
    }

    /// Returns a page from the cache, or reads it from the log or the database file.
    ///
    /// # Errors
    ///
    /// Every call fails after a failed commit that could not be undone.
    pub fn read_page(&self, number: PageNo) -> Result<Page> {
        self.wait_for(|| self.poll_page(number))
    }

    /// Calls a function until it does not have to wait for the disk any more.
    pub(crate) fn wait_for<T>(&self, mut poll: impl FnMut() -> Poll<T>) -> T {
        loop {
            match poll() {
                Poll::Ready(result) => return result,
                Poll::Pending => self.wait(),
            }
        }
    }

    /// Like [`read_page`](Self::read_page), but does not wait for the disk.
    ///
    /// Returns [`Poll::Pending`] if the page is not here yet. Call the function again after
    /// [`wait`](Self::wait). Many callers can want the same page, and it is still read only once.
    /// If the read fails, the first one who asks gets the error, and the next one starts again.
    pub(crate) fn poll_page(&self, number: PageNo) -> Poll<Result<Page>> {
        let mut state = self.state.borrow_mut();
        state.check_usable()?;
        if u64::from(number.get()) > self.page_count.get() {
            let message = "a page number is past the end of the file";
            return Poll::Ready(Err(Error::Corrupt(message)));
        }
        if let Some(page) = state.cache.get(number) {
            state.stats.hits += 1;
            return Poll::Ready(Ok(page));
        }
        let read = state.reads.remove(&number).unwrap_or_else(|| {
            state.stats.misses += 1;
            let offset = self.header.get().page_size.offset_of(number);
            let from_log = state.wal.start_read(number);
            from_log.unwrap_or_else(|| state.file.start_read(offset, self.page_len()))
        });
        let Poll::Ready(result) = read.poll() else {
            state.reads.insert(number, read);
            return Poll::Pending;
        };
        if !state.wal.check_read(number, &result)? {
            drop(state);
            return self.poll_page(number);
        }
        let mut page = result.map_err(|err| match err.kind() {
            ErrorKind::UnexpectedEof => Error::Corrupt("the file ends inside a page"),
            _ => Error::Io(err),
        })?;
        if page.len() > self.page_len() {
            page = page[..self.page_len()].into(); // the log has the reserved bytes too
        }
        state.cache.insert(number, Rc::clone(&page));
        Poll::Ready(Ok(page))
    }

    /// Waits until the disk has finished one more read.
    ///
    /// Returns at once if no page is on its way any more. A query that blocks also finishes the
    /// reads of the others, so all of them can be over before somebody calls this function.
    ///
    /// If the disk cannot wait, the reads have failed, and their readers get the error.
    pub(crate) fn wait(&self) {
        let state = self.state.borrow();
        let reads = state.reads.values();
        let running: Vec<&Completion> = reads.filter(|read| !read.is_finished()).collect();
        if !running.is_empty()
            && let Err(err) = state.disk.wait()
        {
            for read in running {
                read.finish(Err(io::Error::new(err.kind(), err.to_string())));
            }
        }
    }

    /// Returns a random number from the disk, so that a simulation can repeat it.
    pub(crate) fn random(&self) -> u64 {
        self.state.borrow().disk.random()
    }

    /// Creates a file for data that does not fit into memory and that nobody needs later.
    pub(crate) fn create_temporary_file(&self) -> Result<Box<dyn File>> {
        Ok(self.state.borrow().disk.create_temporary()?)
    }

    /// Opens the log of the version store.
    pub(crate) fn open_row_log(&self) -> Result<Box<dyn File>> {
        Ok(self.state.borrow().disk.create(FileName::RowLog)?)
    }

    /// Returns the bytes of a page, so that you can change them.
    ///
    /// The database header, in the first 100 bytes of page 1, belongs to the pager. Do not
    /// change it here, because a commit writes the pager's own header.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`begin_write`](Self::begin_write), and those of
    /// [`read_page`](Self::read_page).
    pub fn change_page(&mut self, number: PageNo) -> Result<&mut [u8]> {
        self.begin_write()?;
        let page = self.read_page(number)?;
        Ok(self.state.get_mut().cache.change(number, page))
    }

    /// Notes that the list of tables has changed, so that other programs read it again.
    pub(crate) fn mark_schema_changed(&mut self) -> Result<()> {
        self.begin_write()?;
        let header = self.header.get_mut();
        header.schema_cookie = header.schema_cookie.wrapping_add(1);
        if header.schema_format == 0 {
            // The database had no table until now.
            header.schema_format = header::MAX_SCHEMA_FORMAT;
        }
        Ok(())
    }

    /// Changes how the next commit marks the database.
    pub(crate) fn set_journal_mode(&mut self, mode: JournalMode) -> Result<()> {
        self.change_page(PageNo::FIRST)?;
        self.header.get_mut().journal_mode = mode;
        Ok(())
    }

    /// Returns an error if a change could damage a database like this one.
    fn check_supports_changes(&self) -> Result<()> {
        let header = self.header.get();
        let reason = if header.read_only {
            "a newer version of SQLite allows only reading this file"
        } else if header.auto_vacuum != AutoVacuum::None {
            "changing a database that shrinks by itself (auto_vacuum)"
        } else if !matches!(header.schema_format, 0 | header::MAX_SCHEMA_FORMAT) {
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

impl State {
    /// Reads the header and the number of pages from the newest state.
    fn read_mark(&mut self) -> Result<Mark> {
        let file_len = self.file.size()?;
        if file_len == 0 {
            return Err(Error::Unsupported(
                "the file is empty, which SQLite reads as a database without tables",
            ));
        }
        let mut start = [0; header::LEN];
        if let Some(page) = self.wal.read_page(PageNo::FIRST)? {
            start.copy_from_slice(&page[..header::LEN]);
        } else {
            self.file
                .read_at(0, &mut start)
                .map_err(|err| match err.kind() {
                    ErrorKind::UnexpectedEof => Error::NotADatabase("it is shorter than 100 bytes"),
                    _ => Error::Io(err),
                })?;
        }
        let header = DatabaseHeader::parse(&start)?;
        let page_count = match self.wal.database_size() {
            Some((page_size, _)) if page_size != header.page_size => {
                return Err(Error::Corrupt("the log has pages of another size"));
            }
            Some((_, page_count)) => page_count.into(),
            // A journal can undo the change that needed the missing pages.
            None if header.is_truncated(file_len) && self.condition == Condition::Good => {
                return Err(Error::Corrupt(
                    "the file has fewer pages than its header says",
                ));
            }
            None => header.pages_in_file(file_len),
        };
        Ok(Mark { header, page_count })
    }

    /// Reads the bytes at the end of a page that do not belong to us. A new page has zeros.
    fn read_reserved(&mut self, header: &DatabaseHeader, number: PageNo) -> Result<Vec<u8>> {
        let mut bytes = vec![0; header.reserved_space.into()];
        let page_len = header.page_size.get() as usize - bytes.len();
        if let Some(page) = self.wal.read_page(number)? {
            bytes.copy_from_slice(&page[page_len..]);
        } else {
            let offset = header.page_size.offset_of(number) + page_len as u64;
            match self.file.read_at(offset, &mut bytes) {
                Err(err) if err.kind() != ErrorKind::UnexpectedEof => return Err(err.into()),
                _ => {}
            }
        }
        Ok(bytes)
    }
}

fn has_data(disk: &dyn Disk, name: FileName) -> Result<bool> {
    Ok(match disk.open(name)? {
        Some(mut file) => file.size()? > 0,
        None => false,
    })
}

/// SQLite ends a transaction by deleting the journal, or by clearing its start.
fn has_hot_journal(disk: &dyn Disk) -> Result<bool> {
    let mut byte = [0];
    if let Some(mut file) = disk.open(FileName::Journal)?
        && file.size()? > 0
    {
        file.read_at(0, &mut byte)?;
    }
    Ok(byte[0] != 0)
}
