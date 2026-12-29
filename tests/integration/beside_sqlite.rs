//! SQLite writes into the log while liteRust is reading.
//!
//! When all frames are in the database, SQLite writes the next ones over them. It asks its own
//! readers first, but it does not know about ours.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::task::Poll;
use std::thread;

use literust::io::{Completion, Disk, File, FileName, Lock};
use literust::pager::Pager;
use literust::{Database, Error, Value};
use rusqlite::Connection;

use crate::log::commit_without_an_end;
use crate::query::{assert_same, run, sqlite_run};
use crate::support::{Rng, TempDb, assert_healthy};

/// Every row has a page of its own.
const TABLE: &str = "
    PRAGMA page_size = 512;
    PRAGMA journal_mode = WAL;
    CREATE TABLE other(a);
    CREATE TABLE t(id INTEGER PRIMARY KEY, n INT, pad);
    WITH RECURSIVE c(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM c WHERE i < 15)
    INSERT INTO t SELECT i, 0, zeroblob(300) FROM c";
const ROWS: usize = 16;
const FRAME_LEN: usize = 24 + 512;
const ALL: &str = "SELECT n FROM t ORDER BY id";
const ADD: &str = "UPDATE t SET n = n + 1";
const ADD_TO_SOME: &str = "UPDATE t SET n = n + 1 WHERE id < 3";
const SETTINGS: &str = "PRAGMA wal_autocheckpoint = 0; PRAGMA synchronous = OFF";

/// Opens the file with SQLite, and lets it write new versions of all rows into the log.
///
/// It does not wait for the disk, because nobody turns off the power here.
fn connect(file: &TempDb) -> Connection {
    let conn = file.connect();
    conn.execute_batch(&format!("{SETTINGS}; {ADD}; {ADD}"))
        .unwrap();
    conn
}

/// Changes the log as another program does. The file stays the same one.
fn write_into(path: &Path, bytes: &[u8]) {
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    io::Write::write_all(&mut file, bytes).unwrap();
}

fn checkpoint(conn: &Connection, kind: &str) {
    let sql = format!("PRAGMA wal_checkpoint({kind})");
    let is_busy: i64 = conn.query_row(&sql, [], |row| row.get(0)).unwrap();
    assert_eq!(is_busy, 0);
}

/// Returns the numbers, or `None` if the snapshot is lost.
///
/// On Unix, SQLite does not see our lock on the database, so we cannot read the rows there. But an
/// error is better than wrong rows.
fn numbers(db: &Database, sql: &str) -> Option<Vec<Value>> {
    match run(db, sql) {
        Ok(rows) => Some(rows.into_iter().map(|mut row| row.remove(0)).collect()),
        Err(Error::Locked) if !cfg!(windows) => None,
        Err(error) => panic!("{error}"),
    }
}

fn all(number: i64) -> Vec<Value> {
    vec![Value::Integer(number); ROWS]
}

#[test]
fn a_transaction_keeps_its_snapshot_when_the_log_starts_again() {
    for kind in ["PASSIVE", "FULL", "RESTART", "TRUNCATE"] {
        let file = TempDb::create(&format!("beside_{kind}"), TABLE);
        let sqlite = connect(&file);
        checkpoint(&sqlite, "PASSIVE");
        let mut ours = Database::open(file.path()).unwrap();
        ours.execute("BEGIN").unwrap();
        assert_eq!(run(&ours, "SELECT a FROM other").unwrap().len(), 0);
        checkpoint(&sqlite, kind);
        for _ in 0..3 {
            sqlite.execute_batch(ADD).unwrap();
        }
        for _ in 0..2 {
            let numbers = numbers(&ours, ALL);
            assert!(numbers.is_none_or(|n| n == all(2)), "{kind}");
        }
        ours.execute("COMMIT").unwrap();
        assert_eq!(numbers(&ours, ALL), Some(all(5)), "{kind}");
        assert_eq!(sqlite_run(&sqlite, ALL).unwrap().len(), ROWS);
        drop((ours, sqlite));
        assert_healthy(&file);
    }
}

#[test]
fn a_running_query_keeps_its_snapshot_when_the_log_starts_again() {
    let file = TempDb::create("beside_query", TABLE);
    let sqlite = connect(&file);
    checkpoint(&sqlite, "PASSIVE");
    let ours = Database::open(file.path()).unwrap();
    for start in [2, 3] {
        let mut found = 0;
        for row in ours.query(ALL).unwrap() {
            match row {
                Ok(row) => assert_eq!(row[0], Value::Integer(start), "row {found}"),
                Err(Error::Locked) if !cfg!(windows) => break,
                Err(error) => panic!("row {found}: {error}"),
            }
            if found == 5 {
                sqlite.execute_batch(ADD).unwrap();
            }
            found += 1;
        }
        assert!(found == ROWS || !cfg!(windows), "{found}");
        checkpoint(&sqlite, "PASSIVE");
    }
}

/// A commit that SQLite did not finish is not in its list. So the next commit goes over its frames,
/// and the database file never gets the rows that we have seen. If SQLite has copied everything that
/// it knows, it even starts the log again.
#[test]
fn an_unfinished_commit_that_disappears_is_an_error() {
    for is_copied in [false, true] {
        let file = TempDb::create(&format!("beside_unfinished_{is_copied}"), TABLE);
        let sqlite = connect(&file);
        if is_copied {
            checkpoint(&sqlite, "PASSIVE");
        }
        let mut ours = Database::open(file.path()).unwrap();
        commit_without_an_end(&file, ADD);
        ours.execute("BEGIN").unwrap();
        assert_eq!(run(&ours, "SELECT a FROM other").unwrap().len(), 0);
        let header = |file: &TempDb| fs::read(file.wal_path()).unwrap()[..32].to_vec();
        let old_header = header(&file);
        sqlite
            .execute_batch("UPDATE t SET n = 7 WHERE id = 10")
            .unwrap();
        assert_eq!(header(&file) != old_header, is_copied);
        let error = run(&ours, "SELECT n FROM t WHERE id = 0").unwrap_err();
        assert!(matches!(error, Error::Locked), "{error}");
        ours.execute("ROLLBACK").unwrap();
        let mut now = all(2);
        now[10] = Value::Integer(7);
        assert_eq!(numbers(&ours, ALL), Some(now));
    }
}

/// Some versions of SQLite write the header of a frame first, and others the page. If somebody kills
/// SQLite between the two, one of them is new and the other one is old.
#[test]
fn half_a_frame_is_not_a_page() {
    for has_header in [true, false] {
        let file = TempDb::create(&format!("beside_half_{has_header}"), TABLE);
        let sqlite = connect(&file);
        checkpoint(&sqlite, "TRUNCATE");
        sqlite.execute_batch(ADD).unwrap();
        checkpoint(&sqlite, "PASSIVE");
        let mut ours = Database::open(file.path()).unwrap();
        ours.execute("BEGIN").unwrap();
        assert_eq!(run(&ours, "SELECT a FROM other").unwrap().len(), 0);

        let copy = TempDb::new(&format!("beside_half_{has_header}_copy"));
        copy.write(&file.read());
        let conn = copy.connect();
        conn.execute_batch(&format!("{ADD}; {ADD}")).unwrap();
        let mut log = fs::read(file.wal_path()).unwrap();
        let new = fs::read(copy.wal_path()).unwrap();
        log[..32].copy_from_slice(&new[..32]);
        let frames = log[32..].as_chunks_mut::<FRAME_LEN>().0;
        assert!(frames.len() >= ROWS);
        for (frame, new) in frames.iter_mut().zip(new[32..].as_chunks::<FRAME_LEN>().0) {
            let half = if has_header { 0..24 } else { 24..FRAME_LEN };
            frame[half.clone()].copy_from_slice(&new[half]);
        }
        write_into(&file.wal_path(), &log);
        assert!(numbers(&ours, ALL).is_none_or(|n| n == all(3)));
        ours.execute("COMMIT").unwrap();
        assert_eq!(numbers(&ours, ALL), Some(all(3)));
    }
}

/// If a transaction changes a page twice, SQLite can write over its first version in the log. It
/// corrects the header of this frame only at the commit. After a commit that nobody has finished, the
/// frame can also be one that we know.
#[test]
fn a_page_can_change_without_the_header_of_its_frame() {
    let file = TempDb::create("beside_in_place", TABLE);
    let _sqlite = connect(&file);
    commit_without_an_end(&file, ADD);
    let mut ours = Database::open(file.path()).unwrap();
    ours.execute("BEGIN").unwrap();
    assert_eq!(run(&ours, "SELECT a FROM other").unwrap().len(), 0);
    let mut log = fs::read(file.wal_path()).unwrap();
    let frames = log[32..].as_chunks_mut::<FRAME_LEN>().0;
    let (known, unfinished) = frames.split_at_mut(frames.len() - ROWS);
    for (page, old) in unfinished.iter_mut().rev().zip(known.iter().rev()) {
        assert_eq!(page[..4], old[..4]);
        page[24..].copy_from_slice(&old[24..]);
    }
    write_into(&file.wal_path(), &log);
    let error = run(&ours, ALL).unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
}

/// The checksum of the log is a sum. If one number becomes smaller and another one larger, it can stay
/// the same. So a page with the right checksum can still be too new.
#[test]
fn a_transfer_can_keep_the_checksum() {
    const PAGE: Range<usize> = 32 + 24..32 + 24 + 4096;
    let file = TempDb::create(
        "beside_transfer",
        "PRAGMA page_size = 4096;
        PRAGMA journal_mode = WAL;
        CREATE TABLE other(a);
        CREATE TABLE account(id INTEGER PRIMARY KEY, balance INT, branch INT, owner TEXT);
        WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 70)
        INSERT INTO account SELECT i, 60, 7, printf('customer number %023d', i) FROM c",
    );
    let sqlite = file.connect();
    sqlite
        .execute_batch("UPDATE account SET branch = 8 WHERE id = 3")
        .unwrap();
    checkpoint(&sqlite, "PASSIVE");
    let mut ours = Database::open(file.path()).unwrap();
    ours.execute("BEGIN").unwrap();
    assert_eq!(run(&ours, "SELECT a FROM other").unwrap().len(), 0);

    let old = fs::read(file.wal_path()).unwrap();
    sqlite
        .execute_batch("UPDATE account SET balance = 60 + 32 * (id * 2 - 3) WHERE id < 3")
        .unwrap();
    let new = fs::read(file.wal_path()).unwrap();
    let changed: Vec<usize> = PAGE.filter(|&i| old[i] != new[i]).collect();
    let [from, to] = changed[..] else {
        panic!("{changed:?}");
    };
    // Both are the highest byte of a number, and the factors of the sum repeat after 48 bytes.
    assert_eq!([from % 4, to % 4, (to - from) % 48], [3, 3, 0]);

    let balances = "SELECT balance FROM account";
    let found = numbers(&ours, balances);
    assert!(found.is_none_or(|found| found == vec![Value::Integer(60); 70]));
    ours.execute("COMMIT").unwrap();
    let now = numbers(&ours, balances).unwrap();
    assert_eq!(now[..3], [28, 92, 60].map(Value::Integer));
}

/// If nobody has started the log again, the database file can have an older version of the page.
#[test]
fn a_damaged_page_does_not_bring_back_an_old_one() {
    let file = TempDb::create("beside_damaged_page", TABLE);
    let _sqlite = connect(&file);
    let mut ours = Database::open(file.path()).unwrap();
    ours.execute("BEGIN").unwrap();
    assert_eq!(run(&ours, "SELECT a FROM other").unwrap().len(), 0);
    let mut log = fs::read(file.wal_path()).unwrap();
    let in_last_commit = log.len() - ROWS / 2 * FRAME_LEN;
    log[in_last_commit - 1] ^= 1; // the last byte of a frame
    write_into(&file.wal_path(), &log);
    let error = run(&ours, ALL).unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
}

/// The last frame of the unfinished commit is still there after a shorter one.
#[test]
fn a_shorter_commit_replaces_an_unfinished_one() {
    let file = TempDb::create("beside_shorter", TABLE);
    let sqlite = connect(&file);
    let ours = Database::open(file.path()).unwrap();
    commit_without_an_end(&file, ADD);
    assert_eq!(numbers(&ours, ALL), Some(all(3)));
    sqlite
        .execute_batch("UPDATE t SET n = 7 WHERE id = 10")
        .unwrap();
    let mut now = all(2);
    now[10] = Value::Integer(7);
    assert_eq!(numbers(&ours, ALL), Some(now));
}

/// SQLite does not use the frames behind a damaged one. So if we find one, the next commit must not go
/// to the end of the log.
#[test]
fn a_damaged_frame_is_the_end_of_the_log() {
    let file = TempDb::create("beside_damaged", TABLE);
    let mut first = Database::open(file.path()).unwrap();
    for _ in 0..3 {
        first.execute(ADD).unwrap();
    }
    let mut ours = Database::open(file.path()).unwrap();
    assert_eq!(run(&ours, "SELECT a FROM other").unwrap().len(), 0);
    let mut log = fs::read(file.wal_path()).unwrap();
    let in_last_commit = log.len() - ROWS / 2 * FRAME_LEN;
    log[in_last_commit - 1] ^= 1; // the last byte of a frame
    write_into(&file.wal_path(), &log);

    let error = run(&ours, ALL).unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
    ours.execute("UPDATE t SET n = n + 10").unwrap();
    let rows = sqlite_run(&file.connect(), ALL).unwrap();
    assert_eq!(rows.concat(), all(12));
    drop((first, ours));
    assert_healthy(&file);
}

/// A frame has the whole page, but rows can only use the part before the reserved bytes.
#[test]
fn rows_do_not_use_the_reserved_bytes_in_the_log() {
    let file = TempDb::with_reserved_space("beside_reserved", 512, 32);
    file.connect()
        .execute_batch(
            "PRAGMA journal_mode = WAL;
            CREATE TABLE t(id INTEGER PRIMARY KEY, a);
            WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 300)
            INSERT INTO t SELECT i, substr(hex(randomblob(700)), 1, 4 * i) FROM c",
        )
        .unwrap();
    let change = "UPDATE t SET a = a || id WHERE id < 200";
    let mut first = Database::open(file.path()).unwrap();
    first.execute(change).unwrap();
    let mut second = Database::open(file.path()).unwrap();
    second.execute(change).unwrap();
    for ours in [first, second] {
        assert_same(&ours, &file.connect(), "SELECT * FROM t ORDER BY id");
    }
    assert_healthy(&file);
}

/// SQLite knows our own commit only after it has opened the log. From then on, we check these frames
/// too, and the database file does not have them.
#[test]
fn our_own_frames_stay_where_they_are() {
    // The cache is too small for all rows, so most of them come from the log each time.
    let file = TempDb::create(
        "beside_own",
        "PRAGMA page_size = 4096;
        PRAGMA journal_mode = WAL;
        CREATE TABLE t(id INTEGER PRIMARY KEY, n INT, pad);
        WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 900)
        INSERT INTO t SELECT i, 0, zeroblob(3000) FROM c",
    );
    let mut ours = Database::open(file.path()).unwrap();
    ours.execute(ADD).unwrap();
    let sqlite = file.connect();
    sqlite
        .execute_batch("UPDATE t SET n = 7 WHERE id = 10")
        .unwrap();
    let sum = "SELECT count(*), sum(n) FROM t";
    let expected = vec![vec![Value::Integer(900), Value::Integer(906)]];
    for _ in 0..2 {
        assert_eq!(run(&ours, sum).unwrap(), expected);
    }
}

/// SQLite changes random rows, and copies the log into the database. Two readers start and end their
/// transactions at any time, and each of them must always see the rows from its start.
#[test]
fn snapshots_stay_right_while_sqlite_works() {
    let (mut restarts, mut lost) = (0, 0);
    for seed in 0..12 {
        let mut rng = Rng(seed);
        let file = TempDb::create(&format!("beside_random_{seed}"), TABLE);
        let sqlite = connect(&file);
        let mut now = all(2);
        let mut is_copied = false;
        let mut readers = [(); 2].map(|()| (Database::open(file.path()).unwrap(), None));
        for step in 0..300 {
            let context = format!("seed {seed}, step {step}");
            let nobody_reads = readers.iter().all(|(_, snapshot)| snapshot.is_none());
            let (ours, snapshot) = &mut readers[rng.below(2)];
            match rng.below(10) {
                0 | 1 => {
                    let first = rng.below(ROWS);
                    let count = [1, 3, ROWS][rng.below(3)];
                    let sql = format!(
                        "UPDATE t SET n = {step} WHERE id >= {first} AND id < {}",
                        first + count
                    );
                    sqlite.execute_batch(&sql).unwrap();
                    for number in now.iter_mut().skip(first).take(count) {
                        *number = Value::Integer(step);
                    }
                    restarts += usize::from(is_copied && !nobody_reads);
                    is_copied = false;
                }
                // With a reader, this only works if there is nothing to copy.
                2 | 3 if nobody_reads || is_copied => {
                    let kind = ["PASSIVE", "FULL", "RESTART", "TRUNCATE"][rng.below(4)];
                    checkpoint(&sqlite, kind);
                    is_copied = true;
                }
                4 | 5 if snapshot.is_none() => {
                    ours.execute("BEGIN").unwrap();
                    assert_eq!(run(ours, "SELECT a FROM other").unwrap().len(), 0);
                    *snapshot = Some(now.clone());
                }
                6..9 if snapshot.is_some() => {
                    ours.execute("COMMIT").unwrap();
                    *snapshot = None;
                }
                _ => {
                    let expected = snapshot.as_ref().unwrap_or(&now);
                    let row = rng.below(ROWS);
                    let sql = format!("SELECT n FROM t WHERE id = {row}");
                    let one = numbers(ours, &sql);
                    assert!(
                        one.is_none_or(|one| one == expected[row..=row]),
                        "{context}, row {row}"
                    );
                    if rng.below(4) == 0 {
                        match numbers(ours, ALL) {
                            Some(all) => assert_eq!(&all, expected, "{context}"),
                            None => lost += 1,
                        }
                    }
                }
            }
        }
        drop((readers, sqlite));
        assert_healthy(&file);
    }
    assert!(restarts > 50, "{restarts}");
    assert_eq!(lost > 0, !cfg!(windows), "{lost}");
}

/// The files of a database. SQLite does its work before one of our operations.
///
/// A read in the background ends only when somebody waits for it, and the last one ends first.
#[derive(Debug, Clone)]
struct BusyDisk(Rc<Busy>);

#[derive(Debug)]
struct Busy {
    sqlite: RefCell<Connection>,
    work: Work,
    /// How many operations are left until the work starts. After it, this is `None`.
    left: Cell<Option<usize>>,
    reads: RefCell<Vec<(fs::File, u64, usize, Completion)>>,
    file: TempDb, // the last field, because we can only delete closed files
}

#[derive(Debug, Clone, Copy)]
enum Work {
    Run(&'static str),
    /// SQLite commits and closes. The next SQLite empties the list, because it wants to make a new
    /// one, but then somebody kills it.
    LoseList,
    /// The same, but the commit goes over the start of a longer one that nobody has finished.
    LoseListAfterCrash,
    /// Before the work, there is no list. Then two connections of SQLite open the file, and somebody
    /// kills one of them in the middle of a commit.
    OpenAndCrash,
}

impl BusyDisk {
    fn step(&self) {
        let left = self.0.left.get();
        self.0.left.set(left.and_then(|left| left.checked_sub(1)));
        if left != Some(0) {
            return;
        }
        let mut sqlite = self.0.sqlite.borrow_mut();
        match self.0.work {
            Work::Run(sql) => sqlite.execute_batch(sql).unwrap(),
            Work::OpenAndCrash => commit_without_an_end(&self.0.file, ADD),
            Work::LoseList | Work::LoseListAfterCrash => {
                sqlite.execute_batch(ADD_TO_SOME).unwrap();
                *sqlite = Connection::open_in_memory().unwrap();
                // If nobody has a lock on the database, SQLite deletes the list itself.
                if let Ok(list) = fs::OpenOptions::new()
                    .write(true)
                    .open(self.path(FileName::Lock))
                {
                    list.set_len(0).unwrap();
                }
            }
        }
    }

    fn path(&self, name: FileName) -> PathBuf {
        let mut path = self.0.file.path().as_os_str().to_owned();
        path.push(match name {
            FileName::Database => "",
            FileName::Log => "-wal",
            FileName::Lock => "-shm",
            _ => "-other",
        });
        path.into()
    }
}

impl Disk for BusyDisk {
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>> {
        self.step();
        let has_no_list = matches!(self.0.work, Work::OpenAndCrash) && self.0.left.get().is_some();
        if name == FileName::Lock && has_no_list {
            return Ok(None);
        }
        match fs::File::open(self.path(name)) {
            Ok(file) => Ok(Some(Box::new(BusyFile(file, self.clone())))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn create(&self, _: FileName) -> io::Result<Box<dyn File>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn create_temporary(&self) -> io::Result<Box<dyn File>> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn wait(&self) -> io::Result<()> {
        self.step();
        let read = self.0.reads.borrow_mut().pop();
        let (file, offset, len, completion) = read.expect("a read is running");
        let mut bytes = vec![0; len];
        let result = read_exact_at(&file, offset, &mut bytes);
        completion.finish(result.map(|()| bytes.into()));
        Ok(())
    }
}

#[derive(Debug)]
struct BusyFile(fs::File, BusyDisk);

impl File for BusyFile {
    fn size(&mut self) -> io::Result<u64> {
        self.1.step();
        Ok(self.0.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.1.step();
        read_exact_at(&self.0, offset, bytes)
    }

    fn start_read(&mut self, offset: u64, len: usize) -> Completion {
        self.1.step();
        let completion = Completion::default();
        let read = (self.0.try_clone().unwrap(), offset, len, completion.clone());
        self.1.0.reads.borrow_mut().push(read);
        completion
    }

    fn write_at(&mut self, _: u64, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn set_size(&mut self, _: u64) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn try_lock(&mut self, lock: Lock) -> io::Result<bool> {
        assert_eq!(lock, Lock::Shared);
        self.1.step();
        match self.0.try_lock_shared() {
            Ok(()) => Ok(true),
            Err(fs::TryLockError::WouldBlock) => Ok(false),
            Err(fs::TryLockError::Error(err)) => Err(err),
        }
    }

    fn unlock(&mut self) -> io::Result<()> {
        self.1.step();
        self.0.unlock()
    }
}

fn read_exact_at(mut file: &fs::File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    io::Seek::seek(&mut file, io::SeekFrom::Start(offset))?;
    io::Read::read_exact(&mut file, bytes)
}

/// Runs two queries at the same time, and returns the numbers of both.
fn numbers_of_two(db: &Database) -> Result<[Vec<Value>; 2], Error> {
    let second = format!("SELECT n FROM t WHERE id >= {} ORDER BY id", ROWS / 2);
    let mut queries = [db.query(ALL)?, db.query(&second)?];
    let mut found = [const { Vec::new() }; 2];
    let mut running = 2;
    while running > 0 {
        running = 0;
        for (rows, found) in queries.iter_mut().zip(&mut found) {
            loop {
                match rows.poll_next() {
                    Poll::Ready(Some(row)) => found.extend(row?),
                    Poll::Ready(None) => break,
                    Poll::Pending => {
                        running += 1;
                        break;
                    }
                }
            }
        }
        if running > 0 {
            db.wait();
        }
    }
    Ok(found)
}

#[test]
fn sqlite_can_start_the_log_again_at_any_moment() {
    thread::scope(|scope| {
        for (number, work) in [
            Work::Run(ADD),
            Work::Run(ADD_TO_SOME),
            Work::Run("PRAGMA wal_checkpoint(TRUNCATE); UPDATE t SET n = n + 1 WHERE id > 1"),
            Work::Run("UPDATE t SET n = n + 1; UPDATE t SET n = n + 1 WHERE id = 10"),
            Work::LoseList,
            Work::LoseListAfterCrash,
            Work::OpenAndCrash,
        ]
        .into_iter()
        .enumerate()
        {
            scope.spawn(move || work_at_any_moment(&format!("beside_moment_{number}"), work));
        }
    });
}

/// Lets SQLite work before the first operation of a transaction, then before the second one, and so
/// on. The transaction must see everything from before the work, or everything from after it.
fn work_at_any_moment(name: &str, work: Work) {
    let file = TempDb::create(name, TABLE);
    let disk = BusyDisk(Rc::new(Busy {
        sqlite: RefCell::new(connect(&file)),
        work,
        left: Cell::new(None),
        reads: RefCell::default(),
        file,
    }));
    let Busy { sqlite, file, .. } = &*disk.0;
    let state = || -> Vec<Value> {
        let rows = sqlite_run(&sqlite.borrow(), ALL).unwrap();
        rows.into_iter().flatten().collect()
    };
    let open = || Database::new(Pager::new(Box::new(disk.clone()))?);
    let read = |db: &mut Database| -> Result<_, Error> {
        db.execute("BEGIN")?;
        let result = numbers_of_two(db);
        db.execute("COMMIT")?;
        result
    };
    // SQLite never finds out about the rows of a commit that it did not finish.
    let unfinished = || numbers(&Database::open(file.path()).unwrap(), ALL).unwrap();
    let mut old = open().unwrap();
    let (mut seen, mut is_over) = ([0; 2], [false; 2]);
    for step in 0.. {
        // All rows are in the log, and page 1 is in the last frame.
        checkpoint(&sqlite.borrow(), "TRUNCATE");
        let sql = format!("UPDATE t SET pad = randomblob(300); PRAGMA user_version = {step}");
        sqlite.borrow().execute_batch(&sql).unwrap();
        // If everything is copied, SQLite starts the log again. Else it writes behind its last frame.
        if !matches!(work, Work::LoseListAfterCrash | Work::OpenAndCrash) {
            checkpoint(&sqlite.borrow(), "PASSIVE");
        }
        let mut before = state();
        if matches!(work, Work::LoseListAfterCrash) {
            commit_without_an_end(file, ADD);
            before = unfinished();
        }
        disk.0.left.set(Some(step));
        // The old connection knows the log from two steps before.
        let result = if step % 2 == 0 {
            read(&mut old)
        } else {
            open().and_then(|mut new| read(&mut new))
        };
        is_over[step % 2] = disk.0.left.take().is_some();
        if is_over == [true; 2] {
            break;
        }
        if matches!(work, Work::LoseList | Work::LoseListAfterCrash) {
            sqlite.replace(file.connect());
            sqlite.borrow().execute_batch(SETTINGS).unwrap();
        }
        let mut after = match work {
            Work::OpenAndCrash => unfinished(),
            _ => state(),
        };
        match result {
            Ok([all, half]) => {
                assert!(all == before || all == after, "{work:?}, step {step}");
                assert_eq!(all[ROWS / 2..], half, "{work:?}, step {step}");
                seen[usize::from(all == after)] += 1;
            }
            Err(Error::Locked) if !cfg!(windows) || matches!(work, Work::LoseListAfterCrash) => {}
            Err(error) => panic!("{work:?}, step {step}: {error}"),
        }
        disk.0.reads.take(); // after an error, nobody waits for them
        if matches!(work, Work::OpenAndCrash) {
            sqlite.borrow().execute_batch(ADD_TO_SOME).unwrap();
            after = state();
        }
        let now = if step % 2 == 0 {
            numbers(&old, ALL)
        } else {
            numbers(&open().unwrap(), ALL)
        };
        assert_eq!(now, Some(after), "{work:?}, step {step}");
    }
    assert!(seen[0] > 20 || !cfg!(windows), "{seen:?}");
    assert!(seen[1] > 5, "{seen:?}");
}
