//! The files that hold a database.
//!
//! The pager only uses the traits [`Disk`] and [`File`]. It does not know whether the bytes are
//! on a real disk, in memory, or in a test that makes reads and writes fail.
//!
//! A file can also read in the background. [`File::start_read`] then returns at once, and the
//! caller asks the [`Completion`] for the bytes later.

mod simulated;

pub use simulated::{ReadEvent, SimulatedDisk};

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::fmt::Debug;
use std::fs::{self, OpenOptions, TryLockError};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::task::Poll;

use crate::{Error, Result};

/// The files that belong to one database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FileName {
    /// The database itself.
    Database,
    /// The write-ahead log, which ends in `-wal`.
    Log,
    /// The log of rows that belongs to a [`VersionStore`](crate::VersionStore). It ends in `-log`.
    RowLog,
    /// The rollback journal of SQLite, which ends in `-journal`. We only look at it.
    Journal,
    /// The file that a writer locks. It ends in `-shm`, which is also where SQLite puts locks.
    Lock,
    /// The file that the connections of a [`VersionStore`](crate::VersionStore) lock. It ends in
    /// `-lock`. SQLite does not know it, so it never deletes it.
    StoreLock,
}

/// A place with the files of one database.
pub trait Disk: Debug {
    /// Opens a file, or returns `None` if it does not exist.
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>>;

    /// Opens a file, and creates it if it does not exist.
    fn create(&self, name: FileName) -> io::Result<Box<dyn File>>;

    /// Creates an empty file that nobody else can find. It is gone as soon as it is closed.
    fn create_temporary(&self) -> io::Result<Box<dyn File>>;

    /// Waits until one more of the reads in the background is finished.
    ///
    /// # Errors
    ///
    /// Returns an error if no read is running, because the caller would wait forever.
    fn wait(&self) -> io::Result<()> {
        Err(io::Error::other("no read is running"))
    }

    /// Returns a random number. A simulation needs a disk that always chooses the same ones.
    fn random(&self) -> u64 {
        random()
    }
}

/// A read that a [`File`] has started.
///
/// The disk keeps one clone and puts the bytes into it. The reader keeps another one and asks for
/// them. The bytes belong to the read and not to the reader, so a reader that does not need them
/// any more can simply go away.
///
/// # Examples
///
/// ```
/// use literust::io::Completion;
///
/// let reader = Completion::default();
/// let disk = reader.clone();
/// assert!(reader.poll().is_pending());
/// disk.finish(Ok([1, 2, 3].into()));
/// assert!(reader.poll().is_ready());
/// assert!(reader.poll().is_pending(), "the bytes are gone");
/// ```
#[derive(Debug, Clone, Default)]
pub struct Completion(Rc<RefCell<Option<ReadResult>>>);

type ReadResult = io::Result<Rc<[u8]>>;

impl Completion {
    /// Ends the read.
    pub fn finish(&self, result: io::Result<Rc<[u8]>>) {
        *self.0.borrow_mut() = Some(result);
    }

    /// Takes the bytes, or returns [`Poll::Pending`] while the disk is still working.
    ///
    /// Only the first call after the end of the read gets them.
    pub fn poll(&self) -> Poll<io::Result<Rc<[u8]>>> {
        self.0.take().map_or(Poll::Pending, Poll::Ready)
    }

    /// Returns true if the bytes are here, and nobody has taken them yet.
    pub(crate) fn is_finished(&self) -> bool {
        self.0.borrow().is_some()
    }
}

/// How many others can have a lock at the same time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// Any number of others can also have a shared lock.
    Shared,
    /// Nobody else can have a lock.
    Exclusive,
}

/// A file that is read and written at given positions.
///
/// Every method takes `&mut self`, because a file on a disk has one position that all
/// reads and writes share. Only reads in the background can run at the same time, and the disk
/// must take care that they do not disturb each other.
pub trait File: Debug {
    /// Returns the size in bytes.
    fn size(&mut self) -> io::Result<u64>;

    /// Fills `bytes` from the file, starting at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::UnexpectedEof`] if the file ends too early.
    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()>;

    /// Starts to read `len` bytes at `offset`, and does not wait for them.
    ///
    /// [`Disk::wait`] waits for one of the running reads. A file that cannot read in the
    /// background does the whole work here, and its reads are always finished.
    fn start_read(&mut self, offset: u64, len: usize) -> Completion {
        let mut bytes: Rc<[u8]> = vec![0; len].into();
        let result = self.read_at(offset, Rc::make_mut(&mut bytes));
        let completion = Completion::default();
        completion.finish(result.map(|()| bytes));
        completion
    }

    /// Writes all of `bytes`, starting at `offset`.
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;

    /// Cuts the file, or extends it with zeros.
    fn set_size(&mut self, size: u64) -> io::Result<()>;

    /// Waits until all earlier writes are on the disk.
    ///
    /// Without this call, the operating system may keep them in memory for a while. They
    /// are then lost if the power fails.
    fn sync(&mut self) -> io::Result<()>;

    /// Returns true if the operating system does not let us write.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Locks the whole file, or returns false if somebody else has a lock that forbids it.
    ///
    /// A lock belongs to an open file. Two connections of one program exclude each other too.
    fn try_lock(&mut self, lock: Lock) -> io::Result<bool>;

    /// Gives the lock back. Closing the file does the same.
    fn unlock(&mut self) -> io::Result<()>;
}

/// The files beside a path of the operating system.
#[derive(Debug)]
pub(crate) struct RealDisk {
    path: PathBuf,
    /// Whether the names of all files are safe on the disk, as far as we know.
    has_synced_names: Cell<bool>,
}

impl RealDisk {
    /// Finds the files for a path, which can be a symbolic link.
    ///
    /// Everybody must use the same log, so we look beside the target of a link.
    pub(crate) fn new(path: &Path) -> Result<Self> {
        let mut disk = Self {
            path: path.to_owned(),
            has_synced_names: Cell::new(false),
        };
        if !path.is_symlink() {
            return Ok(disk);
        }
        // On Windows, SQLite looks beside the link.
        for name in [FileName::Log, FileName::Journal] {
            if fs::metadata(disk.path(name)).is_ok_and(|file| file.len() > 0) {
                return Err(Error::Unsupported(
                    "there is a -wal or -journal file beside the link to the database",
                ));
            }
        }
        disk.path = fs::canonicalize(path)?;
        Ok(disk)
    }

    /// Makes the names of new files safe. On Unix, a sync of the file does not do this.
    fn sync_names(&self) -> io::Result<()> {
        if cfg!(unix) && !self.has_synced_names.get() {
            let directory = match self.path.parent() {
                Some(directory) if directory != Path::new("") => directory,
                _ => Path::new("."),
            };
            fs::File::open(directory)?.sync_all()?;
        }
        self.has_synced_names.set(true);
        Ok(())
    }

    fn path(&self, name: FileName) -> PathBuf {
        let mut path = OsString::from(&self.path);
        path.push(match name {
            FileName::Database => "",
            FileName::Log => "-wal",
            FileName::RowLog => "-log",
            FileName::Journal => "-journal",
            FileName::Lock => "-shm",
            FileName::StoreLock => "-lock",
        });
        path.into()
    }
}

impl Disk for RealDisk {
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>> {
        let path = self.path(name);
        let mut is_read_only = false;
        let mut result = OpenOptions::new().read(true).write(true).open(&path);
        if let Err(err) = &result
            && matches!(
                err.kind(),
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
            )
        {
            is_read_only = true;
            result = fs::File::open(&path);
        }
        match result {
            Ok(file) => Ok(Some(Box::new(RealFile { file, is_read_only }))),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn create(&self, name: FileName) -> io::Result<Box<dyn File>> {
        if let Some(file) = self.open(name)? {
            // Another program can have created it, and stopped before it made the name safe.
            self.sync_names()?;
            return Ok(file);
        }
        self.has_synced_names.set(false);
        let path = self.path(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        let file = options.open(&path)?;
        self.sync_names()?;
        Ok(Box::new(RealFile {
            file,
            is_read_only: false,
        }))
    }

    fn create_temporary(&self) -> io::Result<Box<dyn File>> {
        let name = format!("literust-{:016x}.tmp", random());
        let path = env::temp_dir().join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        // The directory belongs to all users, but the rows do not.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&path)?;
        // An open file can lose its name, and we can still use it. So the operating system frees
        // the space when we close the file, and even when the program crashes.
        fs::remove_file(&path)?;
        Ok(Box::new(RealFile {
            file,
            is_read_only: false,
        }))
    }
}

/// Returns a random number.
///
/// The standard library has no function for this, but it chooses random keys for its hashes.
fn random() -> u64 {
    RandomState::new().build_hasher().finish()
}

#[derive(Debug)]
struct RealFile {
    file: fs::File,
    is_read_only: bool,
}

impl File for RealFile {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(bytes)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.file.set_len(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }

    fn is_read_only(&self) -> bool {
        self.is_read_only
    }

    fn try_lock(&mut self, lock: Lock) -> io::Result<bool> {
        let result = match lock {
            Lock::Shared => self.file.try_lock_shared(),
            Lock::Exclusive => self.file.try_lock(),
        };
        match result {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }

    fn unlock(&mut self) -> io::Result<()> {
        self.file.unlock()
    }
}

/// Files that exist only in memory. A clone shows the same files.
///
/// As on a real disk, an open file stays usable after somebody has [removed](Self::remove) it.
#[derive(Debug, Clone, Default)]
pub struct MemoryDisk {
    files: Rc<RefCell<BTreeMap<FileName, Rc<RefCell<StoredFile>>>>>,
}

#[derive(Debug, Default)]
struct StoredFile {
    bytes: Vec<u8>,
    shared_locks: usize,
    is_locked: bool,
}

impl MemoryDisk {
    /// Returns a disk that has only a database.
    pub fn with_database(bytes: Vec<u8>) -> Self {
        let disk = Self::default();
        disk.write(FileName::Database, bytes);
        disk
    }

    /// Returns the content of a file. A missing file is empty.
    pub fn read(&self, name: FileName) -> Vec<u8> {
        let files = self.files.borrow();
        files
            .get(&name)
            .map_or_else(Vec::new, |file| file.borrow().bytes.clone())
    }

    /// Replaces the content of a file.
    pub fn write(&self, name: FileName, bytes: Vec<u8>) {
        self.stored(name).borrow_mut().bytes = bytes;
    }

    /// Deletes a file. Whoever has it open can go on, but nobody else can find it.
    pub fn remove(&self, name: FileName) {
        self.files.borrow_mut().remove(&name);
    }

    /// Opens a file, and creates it if it does not exist.
    pub fn file(&self, name: FileName) -> MemoryFile {
        MemoryFile {
            stored: self.stored(name),
            lock: None,
        }
    }

    fn stored(&self, name: FileName) -> Rc<RefCell<StoredFile>> {
        Rc::clone(self.files.borrow_mut().entry(name).or_default())
    }
}

impl Disk for MemoryDisk {
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>> {
        Ok(if self.files.borrow().contains_key(&name) {
            Some(Box::new(self.file(name)))
        } else {
            None
        })
    }

    fn create(&self, name: FileName) -> io::Result<Box<dyn File>> {
        Ok(Box::new(self.file(name)))
    }

    fn create_temporary(&self) -> io::Result<Box<dyn File>> {
        // The name does not matter, because the file is alone on its own disk.
        Self::default().create(FileName::Database)
    }
}

/// One file of a [`MemoryDisk`].
#[derive(Debug)]
pub struct MemoryFile {
    stored: Rc<RefCell<StoredFile>>,
    lock: Option<Lock>,
}

impl Drop for MemoryFile {
    fn drop(&mut self) {
        let _ = self.unlock();
    }
}

impl File for MemoryFile {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.stored.borrow().bytes.len() as u64)
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let stored = &self.stored.borrow().bytes;
        let stored = usize::try_from(offset)
            .ok()
            .and_then(|start| stored.get(start..)?.get(..bytes.len()))
            .ok_or(ErrorKind::UnexpectedEof)?;
        bytes.copy_from_slice(stored);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| ErrorKind::FileTooLarge)?;
        let end = start + bytes.len();
        let stored = &mut self.stored.borrow_mut().bytes;
        if end > stored.len() {
            stored.resize(end, 0);
        }
        stored[start..end].copy_from_slice(bytes);
        Ok(())
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        let size = usize::try_from(size).map_err(|_| ErrorKind::FileTooLarge)?;
        self.stored.borrow_mut().bytes.resize(size, 0);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn try_lock(&mut self, lock: Lock) -> io::Result<bool> {
        debug_assert_eq!(self.lock, None, "a file has only one lock");
        let mut file = self.stored.borrow_mut();
        let is_free = match lock {
            Lock::Shared if !file.is_locked => {
                file.shared_locks += 1;
                true
            }
            Lock::Exclusive if !file.is_locked && file.shared_locks == 0 => {
                file.is_locked = true;
                true
            }
            _ => false,
        };
        self.lock = is_free.then_some(lock);
        Ok(is_free)
    }

    fn unlock(&mut self) -> io::Result<()> {
        let mut file = self.stored.borrow_mut();
        match self.lock.take() {
            Some(Lock::Shared) => file.shared_locks -= 1,
            Some(Lock::Exclusive) => file.is_locked = false,
            None => {}
        }
        Ok(())
    }
}
