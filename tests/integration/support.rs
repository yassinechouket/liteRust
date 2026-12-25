use std::cell::RefCell;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use literust::format::page::PageNo;
use literust::format::record;
use literust::io::{File, MemoryFile};
use literust::{Database, Value};
use rusqlite::types::{FromSql, ValueRef};
use rusqlite::{Connection, Params};

/// A database file that is deleted when the test ends.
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
        fs::write(&self.0, bytes).unwrap();
    }

    fn remove_files(&self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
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

/// A file in memory that the test can look into while the pager uses it.
#[derive(Debug, Clone, Default)]
pub struct TestFile(Rc<RefCell<TestFileState>>);

#[derive(Debug, Default)]
struct TestFileState {
    file: MemoryFile,
    log: Vec<Operation>,
    /// The number of changes that still work before the file fails.
    changes_left: Option<usize>,
    /// The number of reads that still work before the file fails.
    reads_left: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Write { offset: u64 },
    SetSize,
    Sync,
}

impl TestFile {
    pub fn with_bytes(bytes: Vec<u8>) -> Self {
        let file = Self::default();
        file.0.borrow_mut().file.bytes = bytes;
        file
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.0.borrow().file.bytes.clone()
    }

    pub fn log(&self) -> Vec<Operation> {
        self.0.borrow().log.clone()
    }

    pub fn fail_after(&self, changes: Option<usize>) {
        self.0.borrow_mut().changes_left = changes;
    }

    pub fn fail_after_reads(&self, reads: Option<usize>) {
        self.0.borrow_mut().reads_left = reads;
    }

    fn record(&self, operation: Operation) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        if let Some(left) = &mut state.changes_left {
            *left = left.checked_sub(1).ok_or(io::ErrorKind::StorageFull)?;
        }
        state.log.push(operation);
        Ok(())
    }
}

impl File for TestFile {
    fn size(&mut self) -> io::Result<u64> {
        self.0.borrow_mut().file.size()
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        if let Some(left) = &mut state.reads_left {
            *left = left.checked_sub(1).ok_or(io::ErrorKind::TimedOut)?;
        }
        state.file.read_at(offset, bytes)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.record(Operation::Write { offset })?;
        self.0.borrow_mut().file.write_at(offset, bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.record(Operation::SetSize)?;
        self.0.borrow_mut().file.set_size(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.record(Operation::Sync)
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
