use std::cell::{Cell, RefCell};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread;
use std::time::Duration;

use literust::format::page::PageNo;
use literust::format::record;
use literust::io::{Completion, Disk, File, FileName, Lock, MemoryDisk, MemoryFile};
use literust::pager::Pager;
use literust::{Database, Value};
use rusqlite::types::{FromSql, ValueRef};
use rusqlite::{Connection, Params};

/// A database file that is deleted when the test ends.
#[derive(Debug)]
pub struct TempDb(PathBuf);

impl TempDb {
    /// `name` must be unique among all tests, because tests run at the same time.
    pub fn new(name: &str) -> Self {
        let db = Self(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.db")));
        db.remove_files();
        db
    }

    /// Runs `sql` in real SQLite and closes the connection, so the file is complete.
    pub fn create(name: &str, sql: &str) -> Self {
        let db = Self::new(name);
        db.connect().execute_batch(sql).unwrap();
        db
    }

    /// Creates a database without tables that has this page size.
    pub fn with_page_size(name: &str, page_size: usize) -> Self {
        // SQLite forgets the page size if the connection closes before the first write.
        let sql = format!("PRAGMA page_size = {page_size}; PRAGMA user_version = 1");
        let db = Self::create(name, &sql);
        assert_eq!(db.read().len(), page_size);
        db
    }

    /// Creates a database that reserves space at the end of every page.
    pub fn with_reserved_space(name: &str, page_size: u16, reserved: u8) -> Self {
        let db = Self::with_page_size(name, page_size.into());
        let mut file = db.read();
        file[20] = reserved;
        // The empty cell area of page 1 must start where the reserved space starts.
        file[105..107].copy_from_slice(&(page_size - u16::from(reserved)).to_be_bytes());
        db.write(&file);
        db
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn wal_path(&self) -> PathBuf {
        self.0.with_extension("db-wal")
    }

    pub fn journal_path(&self) -> PathBuf {
        self.0.with_extension("db-journal")
    }

    pub fn connect(&self) -> Connection {
        Connection::open(&self.0).unwrap()
    }

    pub fn read(&self) -> Vec<u8> {
        fs::read(&self.0).unwrap()
    }

    pub fn write(&self, bytes: &[u8]) {
        /// `ERROR_USER_MAPPED_FILE`: Windows cannot cut a file that a program has mapped. Virus
        /// scanners do that for a moment with new files.
        const IS_MAPPED: i32 = 1224;
        for _ in 0..100 {
            match fs::write(&self.0, bytes) {
                Err(err) if cfg!(windows) && err.raw_os_error() == Some(IS_MAPPED) => {
                    thread::sleep(Duration::from_millis(20));
                }
                result => return result.unwrap(),
            }
        }
        panic!("another program keeps {} open", self.0.display());
    }

    fn remove_files(&self) {
        for suffix in ["", "-wal", "-log", "-lock", "-shm", "-journal"] {
            let mut path = self.0.clone().into_os_string();
            path.push(suffix);
            // Most of these files do not exist.
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        self.remove_files();
    }
}

pub fn number(number: u32) -> PageNo {
    PageNo::new(number).unwrap()
}

pub fn assert_healthy(db: &TempDb) {
    assert_eq!(pragma::<String>(&db.connect(), "integrity_check"), "ok");
}

/// Files in memory that the test can look into while the pager uses them.
#[derive(Debug, Clone, Default)]
pub struct TestDisk(Rc<TestDiskState>);

#[derive(Debug, Default)]
struct TestDiskState {
    files: MemoryDisk,
    log: RefCell<Vec<(FileName, Operation)>>,
    /// The number of changes that still work before the disk fails.
    changes_left: Cell<Option<usize>>,
    /// The disk works again after one error.
    recovers: Cell<bool>,
    /// The number of reads that still work before the disk fails.
    reads_left: Cell<Option<usize>>,
    loses_reads: Cell<bool>,
    is_read_only: Cell<bool>,
    /// Giving back a lock is an error. Closing the file still works.
    keeps_locks: Cell<bool>,
    cannot_open: Cell<bool>,
    /// The files that somebody has looked for, from the oldest to the newest.
    opened: RefCell<Vec<(FileName, Wish)>>,
    /// The number of operations on temporary files that still work before the disk fails.
    temporary_left: Cell<Option<usize>>,
    /// Another connection runs this SQL just before somebody opens the file for the write lock.
    sql_before_lock: RefCell<Option<String>>,
    /// Somebody writes this file just before the next exclusive lock on the database.
    file_before_exclusive: RefCell<Option<(FileName, Vec<u8>)>>,
    before_lock: RefCell<Option<(FileName, Lock, Story)>>,
}

/// What to do if a file does not exist.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Wish {
    Open,
    Create,
}

/// Something that happens in the middle of somebody else's work.
struct Story(Box<dyn FnOnce()>);

impl fmt::Debug for Story {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Story")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Write { offset: u64, bytes: Vec<u8> },
    SetSize(u64),
    Sync,
}

impl TestDisk {
    pub fn with_database(bytes: Vec<u8>) -> Self {
        let disk = Self::default();
        disk.0.files.write(FileName::Database, bytes);
        disk
    }

    /// Uses the files of another disk, and changes them.
    pub fn with_files(files: MemoryDisk) -> Self {
        Self(Rc::new(TestDiskState {
            files,
            ..TestDiskState::default()
        }))
    }

    /// Returns the database file.
    pub fn bytes(&self) -> Vec<u8> {
        self.0.files.read(FileName::Database)
    }

    /// Replaces the database file, but not its log.
    pub fn set_bytes(&self, bytes: Vec<u8>) {
        self.0.files.write(FileName::Database, bytes);
    }

    /// Returns the database file with all commits, also those that are still in the log.
    pub fn saved_bytes(&self) -> Vec<u8> {
        let copy = MemoryDisk::with_database(self.bytes());
        copy.write(FileName::Log, self.log_bytes());
        if !self.log_bytes().is_empty() {
            let mut pager = Pager::new(Box::new(copy.clone())).unwrap();
            assert!(pager.checkpoint().unwrap());
        }
        copy.read(FileName::Database)
    }

    pub fn log_bytes(&self) -> Vec<u8> {
        self.0.files.read(FileName::Log)
    }

    pub fn set_log(&self, bytes: Vec<u8>) {
        self.0.files.write(FileName::Log, bytes);
    }

    /// Returns all changes of the files, from the oldest to the newest.
    pub fn operations(&self) -> Vec<(FileName, Operation)> {
        self.0.log.borrow().clone()
    }

    /// Returns how often somebody has looked for this file.
    pub fn times_opened(&self, name: FileName) -> usize {
        let opened = self.0.opened.borrow();
        opened.iter().filter(|(other, _)| *other == name).count()
    }

    /// Returns how often somebody has called [`Disk::create`] for this file.
    pub fn times_created(&self, name: FileName) -> usize {
        let opened = self.0.opened.borrow();
        let wanted = (name, Wish::Create);
        opened.iter().filter(|other| **other == wanted).count()
    }

    /// Does what SQLite does when its last connection closes.
    pub fn move_log_and_delete_it(&self) {
        self.set_bytes(self.saved_bytes());
        self.0.files.remove(FileName::Log);
    }

    pub fn fail_after(&self, changes: Option<usize>) {
        self.0.changes_left.set(changes);
    }

    pub fn recover_after_error(&self, recovers: bool) {
        self.0.recovers.set(recovers);
    }

    pub fn fail_to_unlock(&self, fails: bool) {
        self.0.keeps_locks.set(fails);
    }

    pub fn fail_to_open(&self, fails: bool) {
        self.0.cannot_open.set(fails);
    }

    /// Lets another connection change the database just before the next one becomes the writer.
    pub fn run_before_next_lock(&self, sql: &str) {
        *self.0.sql_before_lock.borrow_mut() = Some(sql.to_owned());
    }

    /// Lets SQLite change a file when we have given back one lock and do not have the next one.
    pub fn write_before_exclusive_lock(&self, name: FileName, bytes: Vec<u8>) {
        *self.0.file_before_exclusive.borrow_mut() = Some((name, bytes));
    }

    /// Runs `story` just before somebody tries to lock this file in this way.
    pub fn run_before_lock(&self, name: FileName, lock: Lock, story: impl FnOnce() + 'static) {
        *self.0.before_lock.borrow_mut() = Some((name, lock, Story(Box::new(story))));
    }

    pub fn fail_after_temporary(&self, operations: Option<usize>) {
        self.0.temporary_left.set(operations);
    }

    pub fn temporary_left(&self) -> Option<usize> {
        self.0.temporary_left.get()
    }

    pub fn fail_after_reads(&self, reads: Option<usize>) {
        self.0.reads_left.set(reads);
    }

    pub fn make_read_only(&self) {
        self.0.is_read_only.set(true);
    }

    /// Reads that start while this is on never end.
    pub fn lose_reads(&self, loses: bool) {
        self.0.loses_reads.set(loses);
    }
}

fn count_down(left: &Cell<Option<usize>>, error: io::ErrorKind) -> io::Result<()> {
    if let Some(count) = left.get() {
        left.set(Some(count.checked_sub(1).ok_or(error)?));
    }
    Ok(())
}

impl Disk for TestDisk {
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>> {
        if self.0.cannot_open.get() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.0.opened.borrow_mut().push((name, Wish::Open));
        let file = self.0.files.open(name)?;
        Ok(file.map(|_| -> Box<dyn File> { Box::new(self.file(name)) }))
    }

    fn create(&self, name: FileName) -> io::Result<Box<dyn File>> {
        if name == FileName::Lock {
            let sql = self.0.sql_before_lock.borrow_mut().take();
            if let Some(sql) = sql {
                let pager = Pager::new(Box::new(self.clone())).unwrap();
                Database::new(pager).unwrap().execute(&sql).unwrap();
            }
        }
        self.0.opened.borrow_mut().push((name, Wish::Create));
        Ok(Box::new(self.file(name)))
    }

    fn create_temporary(&self) -> io::Result<Box<dyn File>> {
        count_down(&self.0.temporary_left, io::ErrorKind::StorageFull)?;
        Ok(Box::new(TemporaryFile {
            disk: self.clone(),
            file: self.0.files.create_temporary()?,
        }))
    }
}

/// A file for a sort that is too large for the memory.
#[derive(Debug)]
struct TemporaryFile {
    disk: TestDisk,
    file: Box<dyn File>,
}

impl TemporaryFile {
    fn count_down(&self) -> io::Result<()> {
        count_down(&self.disk.0.temporary_left, io::ErrorKind::StorageFull)
    }
}

impl File for TemporaryFile {
    fn size(&mut self) -> io::Result<u64> {
        self.file.size()
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.count_down()?;
        self.file.read_at(offset, bytes)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.count_down()?;
        self.file.write_at(offset, bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.file.set_size(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        panic!("nobody needs a temporary file after a crash")
    }

    fn try_lock(&mut self, _: Lock) -> io::Result<bool> {
        panic!("nobody else can open a temporary file")
    }

    fn unlock(&mut self) -> io::Result<()> {
        panic!("nobody else can open a temporary file")
    }
}

impl TestDisk {
    fn file(&self, name: FileName) -> TestFile {
        TestFile {
            disk: self.clone(),
            file: self.0.files.file(name),
            name,
        }
    }
}

#[derive(Debug)]
struct TestFile {
    disk: TestDisk,
    file: MemoryFile,
    name: FileName,
}

impl TestFile {
    fn record(&self, operation: Operation) -> io::Result<()> {
        let state = &self.disk.0;
        count_down(&state.changes_left, io::ErrorKind::StorageFull).inspect_err(|_| {
            if state.recovers.get() {
                state.changes_left.set(None);
            }
        })?;
        state.log.borrow_mut().push((self.name, operation));
        Ok(())
    }
}

impl File for TestFile {
    fn size(&mut self) -> io::Result<u64> {
        self.file.size()
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        count_down(&self.disk.0.reads_left, io::ErrorKind::TimedOut)?;
        self.file.read_at(offset, bytes)
    }

    fn start_read(&mut self, offset: u64, len: usize) -> Completion {
        let completion = Completion::default();
        if !self.disk.0.loses_reads.get() {
            let mut bytes = vec![0; len];
            let result = self.read_at(offset, &mut bytes);
            completion.finish(result.map(|()| bytes.into()));
        }
        completion
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.record(Operation::Write {
            offset,
            bytes: bytes.to_vec(),
        })?;
        self.file.write_at(offset, bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.record(Operation::SetSize(size))?;
        self.file.set_size(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.record(Operation::Sync)
    }

    fn is_read_only(&self) -> bool {
        self.disk.0.is_read_only.get()
    }

    fn try_lock(&mut self, lock: Lock) -> io::Result<bool> {
        if (self.name, lock) == (FileName::Database, Lock::Exclusive)
            && let Some((name, bytes)) = self.disk.0.file_before_exclusive.borrow_mut().take()
        {
            self.disk.0.files.write(name, bytes);
        }
        let is_now = |(name, wanted, _): &mut (_, _, _)| (*name, *wanted) == (self.name, lock);
        let story = self.disk.0.before_lock.borrow_mut().take_if(is_now);
        if let Some((.., Story(story))) = story {
            story();
        }
        self.file.try_lock(lock)
    }

    fn unlock(&mut self) -> io::Result<()> {
        if self.disk.0.keeps_locks.get() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.file.unlock()
    }
}

pub fn pragma<T: FromSql>(conn: &Connection, name: &str) -> T {
    conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .unwrap()
}

/// `SplitMix64`, a small random number generator. The same seed gives the same numbers.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn next_u32(&mut self) -> u32 {
        u32::try_from(self.next() >> 32).unwrap()
    }

    /// Returns a number from 0 to `limit - 1`.
    pub fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap()
    }
}

/// Returns a random expression with this many levels.
///
/// In a shape, `@` stands for any expression and `#` for a small one.
pub fn random_expr(rng: &mut Rng, depth: usize, shapes: &[&str], operands: &[&str]) -> String {
    if depth == 0 {
        return operands[rng.below(operands.len())].to_owned();
    }
    let mut sql = String::new();
    for c in shapes[rng.below(shapes.len())].chars() {
        match c {
            '@' => sql += &random_expr(rng, depth - 1, shapes, operands),
            '#' => sql += &random_expr(rng, 1.min(depth - 1), shapes, operands),
            c => sql.push(c),
        }
    }
    sql
}

/// A rowid and the values of its row.
pub type Row = (i64, Vec<Value>);

/// Reads a table with liteRust.
pub fn our_rows(db: &TempDb, table: &str) -> literust::Result<Vec<Row>> {
    let db = Database::open(db.path())?;
    let mut cursor = db.table(table)?;
    let mut rows = Vec::new();
    cursor.first()?;
    while let (Some(rowid), Some(record)) = (cursor.rowid(), cursor.record()?) {
        rows.push((rowid, record::decode(&record)?));
        cursor.advance()?;
    }
    Ok(rows)
}

/// Reads rows with SQLite. The first column of the query must be the rowid.
pub fn sqlite_rows(conn: &Connection, sql: &str, params: impl Params) -> Vec<Row> {
    let mut statement = conn.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map(params, |row| {
            let values = (1..columns).map(|i| Ok(from_sqlite(row.get_ref(i)?)));
            Ok((row.get(0)?, values.collect::<rusqlite::Result<_>>()?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

pub fn to_sqlite(value: &Value) -> ValueRef<'_> {
    match value {
        Value::Null => ValueRef::Null,
        Value::Integer(n) => ValueRef::Integer(*n),
        Value::Real(x) => ValueRef::Real(*x),
        Value::Text(text) => ValueRef::Text(text.as_bytes()),
        Value::Blob(bytes) => ValueRef::Blob(bytes),
    }
}

pub fn from_sqlite(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(n) => Value::Integer(n),
        ValueRef::Real(x) => Value::Real(x),
        ValueRef::Text(text) => Value::Text(str::from_utf8(text).unwrap().to_owned()),
        ValueRef::Blob(bytes) => Value::Blob(bytes.to_vec()),
    }
}

pub fn random_value(rng: &mut Rng) -> Value {
    let len = rng.below(70);
    match rng.below(5) {
        0 => Value::Null,
        // The shift gives small and large integers the same chance.
        1 => Value::Integer(rng.next().cast_signed() >> rng.below(64)),
        2 => match f64::from_bits(rng.next()) {
            x if x.is_nan() => Value::Real(0.5),
            x => Value::Real(x),
        },
        3 => Value::Text(
            (0..len)
                .map(|_| ['a', 'é', '日', '🦀'][rng.below(4)])
                .collect(),
        ),
        _ => Value::Blob((0..len).map(|_| rng.next().to_le_bytes()[0]).collect()),
    }
}
