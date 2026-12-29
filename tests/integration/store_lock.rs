//! SQLite opens and closes a file while a version store is using it.
//!
//! It cannot read the file, but when it closes, it moves the page log into the database and deletes
//! the `-wal` and `-shm` files.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::{fs, mem};

use literust::io::{File, FileName, Lock, MemoryDisk};
use literust::pager::Pager;
use literust::{Database, Error, Value, VersionStore};
use rusqlite::{Connection, ErrorCode};

use crate::support::{Rng, TempDb, TestDisk, assert_healthy};

const TABLE: &str = "
    PRAGMA journal_mode = WAL;
    CREATE TABLE t(id INTEGER PRIMARY KEY, n INT);
    INSERT INTO t VALUES (1, 0)";
const ADD: &str = "UPDATE t SET n = n + 1";

fn open(file: &TempDb, store: &Arc<VersionStore>) -> Result<Database, Error> {
    Database::open_shared(file.path(), store)
}

fn sqlite_number(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("SELECT n FROM t", [], |row| row.get(0))
}

/// Opens the file with SQLite, which must fail to read it.
fn visit(file: &TempDb) -> Connection {
    let conn = file.connect();
    let error = sqlite_number(&conn).unwrap_err();
    assert_eq!(error.sqlite_error_code(), Some(ErrorCode::NotADatabase));
    conn
}

fn number(db: &Database) -> i64 {
    let row = db.query("SELECT n FROM t").unwrap().next().unwrap();
    match row.unwrap()[0] {
        Value::Integer(number) => number,
        ref value => panic!("{value}"),
    }
}

/// Reads a copy of the files, as if the computer had stopped now.
fn number_after_a_crash(file: &TempDb) -> i64 {
    let name = format!("{}_crash", file.path().file_stem().unwrap().display());
    let copy = TempDb::new(&name);
    for ending in ["db", "db-wal", "db-log"] {
        let from = file.path().with_extension(ending);
        if from.exists() {
            fs::copy(from, copy.path().with_extension(ending)).unwrap();
        }
    }
    let number = number(&Database::open(copy.path()).unwrap());
    assert_healthy(&copy);
    number
}

#[test]
fn a_visit_of_sqlite_does_not_let_a_second_store_in() {
    let file = TempDb::create("lock_second", TABLE);
    let store = Arc::new(VersionStore::default());
    let mut ours = open(&file, &store).unwrap();
    ours.execute(ADD).unwrap();
    drop(visit(&file));
    assert!(!file.wal_path().exists(), "SQLite cleans up");

    let second = open(&file, &Arc::default());
    assert!(matches!(second, Err(Error::Locked)), "{second:?}");
    // This would repair the file, as after a crash of the store.
    let alone = Database::open(file.path());
    assert!(matches!(alone, Err(Error::Locked)), "{alone:?}");

    ours.execute(ADD).unwrap();
    assert_eq!(number_after_a_crash(&file), 2);
    drop(ours);
    assert_eq!(sqlite_number(&file.connect()).unwrap(), 2);
    assert_eq!(number(&open(&file, &Arc::default()).unwrap()), 2);
}

/// SQLite has read the page log, and does not look at it again before it deletes it. So nobody may
/// add something in the meantime.
#[test]
fn a_visitor_does_not_delete_newer_commits() {
    let file = TempDb::create("lock_visitor", TABLE);
    let store = Arc::new(VersionStore::default());
    let mut ours = open(&file, &store).unwrap();
    ours.execute("CREATE TABLE u(a)").unwrap();
    let visitor = visit(&file);

    ours.execute(ADD).unwrap();
    // On Unix, we do not see its lock, but the data in its file.
    let result = ours.checkpoint();
    assert!(
        matches!(result, Ok(false) | Err(Error::Unsupported(_))),
        "{result:?}"
    );
    let error = ours.execute("CREATE TABLE v(a)").unwrap_err();
    assert!(
        matches!(error, Error::Locked | Error::Unsupported(_)),
        "{error}"
    );
    ours.execute(ADD).unwrap();
    assert_eq!(number_after_a_crash(&file), 2);
    drop(visitor);
    assert!(!file.wal_path().exists(), "SQLite cleans up");
    assert_eq!(number_after_a_crash(&file), 2);
    assert_eq!(number(&open(&file, &store).unwrap()), 2);

    // Now nobody is in the way.
    ours.execute("CREATE TABLE v(a)").unwrap();
    ours.execute(ADD).unwrap();
    assert!(ours.checkpoint().unwrap());
    assert_eq!(number_after_a_crash(&file), 3);
}

/// SQLite cannot clean up while somebody is reading. On Windows, it then leaves its `-shm` file
/// behind, and this must not stop the store for ever.
#[test]
fn a_visit_during_a_transaction_does_not_stop_the_store() {
    let file = TempDb::create("lock_leftover", TABLE);
    let store = Arc::new(VersionStore::default());
    let [mut ours, mut reader] = [(); 2].map(|()| open(&file, &store).unwrap());
    reader.execute("BEGIN CONCURRENT").unwrap();
    assert_eq!(number(&reader), 0);
    drop(visit(&file));
    let has_left_data =
        fs::metadata(file.path().with_extension("db-shm")).is_ok_and(|metadata| metadata.len() > 0);
    assert_eq!(has_left_data, cfg!(windows));

    ours.execute("CREATE TABLE u(a)").unwrap();
    ours.execute(ADD).unwrap();
    reader.execute("COMMIT").unwrap();
    assert!(ours.checkpoint().unwrap());
    assert_eq!(number_after_a_crash(&file), 1);
    drop((ours, reader));
    assert_healthy(&file);
}

/// When SQLite opens the `-shm` file, it first tries to get it for itself. Only then it clears the
/// old list of frames in it. If this fails, it trusts the list, and deletes frames that are not in
/// it.
#[test]
#[cfg(windows)]
fn sqlite_does_not_find_a_list_from_before_a_commit() {
    use std::thread;
    use std::time::Duration;

    let file = TempDb::create("lock_old_list", TABLE);
    let store = Arc::new(VersionStore::default());
    let [mut ours, mut reader] = [(); 2].map(|()| open(&file, &store).unwrap());
    reader.execute("BEGIN CONCURRENT").unwrap();
    assert_eq!(number(&reader), 0);
    drop(visit(&file)); // this leaves the list behind, because somebody is reading
    reader.execute("COMMIT").unwrap();
    ours.execute(&format!("BEGIN IMMEDIATE; {ADD}; COMMIT"))
        .unwrap();

    // Another program can have the lock for a moment. Here, this is long enough for the first try.
    let other = fs::File::open(file.path().with_extension("db-shm")).unwrap();
    other.lock_shared().unwrap();
    let other = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        drop(other);
    });
    let visitor = visit(&file);
    other.join().unwrap();
    drop(visitor);
    assert_eq!(number_after_a_crash(&file), 1);
    assert_eq!(number(&ours), 1);
    drop((ours, reader));
    assert_eq!(sqlite_number(&file.connect()).unwrap(), 1);
}

/// SQLite has stopped in the middle of a long commit. Then it has written a shorter one over the
/// start of it. The last frame is still there, but nobody can reach it or a frame after it.
#[test]
#[cfg(windows)]
fn the_store_does_not_write_after_a_gap() {
    let file = TempDb::create("lock_gap", TABLE);
    let sqlite = file.connect();
    sqlite
        .execute_batch("CREATE TABLE u(a); INSERT INTO u VALUES (zeroblob(9000))")
        .unwrap();
    let long = format!("BEGIN; {ADD}; UPDATE u SET a = zeroblob(9001); COMMIT");
    crate::log::commit_without_an_end(&file, &long);
    let pager = Pager::open(file.path()).unwrap();
    let frames = pager.log_frames();
    sqlite.execute_batch(ADD).unwrap();
    let mut reader = Database::open(file.path()).unwrap();
    reader.execute("BEGIN").unwrap();
    assert_eq!(number(&reader), 1);
    drop(sqlite); // it cannot clean up
    drop(reader);
    assert!(Pager::open(file.path()).unwrap().log_frames() < frames);

    let mut ours = Database::with_store(pager, &Arc::default()).unwrap();
    ours.execute(ADD).unwrap();
    assert_eq!(number_after_a_crash(&file), 2);
    drop(ours);
    assert_eq!(sqlite_number(&file.connect()).unwrap(), 2);
}

/// Rust allows a program to forget a query. The connection then stays at its old snapshot, so it
/// must not clear the list, because this needs a new look at the log.
#[test]
fn a_forgotten_query_keeps_its_snapshot() {
    let file = TempDb::create("lock_forgotten", TABLE);
    let store = Arc::new(VersionStore::default());
    let [mut writer, mut ours] = [(); 2].map(|()| open(&file, &store).unwrap());
    writer
        .execute(&format!("BEGIN IMMEDIATE; {ADD}; COMMIT"))
        .unwrap();
    // This does not read the page with the number, so it is only in the log and not in the cache.
    mem::forget(ours.query("SELECT name FROM sqlite_schema").unwrap());
    drop(visit(&file)); // on Windows, this leaves the list behind
    let result = ours.execute("CREATE TABLE u(a)");
    assert_eq!(result.is_err(), cfg!(windows), "{result:?}");
    assert_eq!(number(&ours), 1);
    assert_eq!(number_after_a_crash(&file), 1);
}

/// After `BEGIN`, no other connection can commit. So it must fail at once if the transaction could
/// not change anything.
#[test]
fn a_transaction_that_a_visitor_stops_does_not_stop_others() {
    let file = TempDb::create("lock_begin", TABLE);
    let store = Arc::new(VersionStore::default());
    let [mut ours, mut other] = [(); 2].map(|()| open(&file, &store).unwrap());
    let visitor = visit(&file);
    for sql in ["BEGIN", "BEGIN IMMEDIATE"] {
        let error = ours.execute(sql).unwrap_err();
        assert!(
            matches!(error, Error::Locked | Error::Unsupported(_)),
            "{error}"
        );
        other.execute(ADD).unwrap();
    }
    drop(visitor);
    ours.execute(&format!("BEGIN IMMEDIATE; {ADD}; COMMIT"))
        .unwrap();
    other.execute(ADD).unwrap();
    assert_eq!(number_after_a_crash(&file), 4);
}

#[test]
fn a_visitor_cannot_come_between_begin_and_the_first_change() {
    let files = MemoryDisk::with_database(TempDb::create("lock_between", TABLE).read());
    let pager = Pager::new(Box::new(files.clone())).unwrap();
    let mut db = Database::with_store(pager, &Arc::default()).unwrap();
    let can_lock = || {
        let mut file = files.file(FileName::Lock);
        file.try_lock(Lock::Shared).unwrap()
    };
    db.execute("BEGIN").unwrap();
    assert!(!can_lock());
    db.execute("COMMIT").unwrap();
    assert!(can_lock());
}

/// SQLite deletes the `-shm` file while it has the database for itself. If this happened just
/// before the store locks the file, the store would have a lock that nobody can see.
#[test]
fn sqlite_cannot_clean_up_while_the_store_gets_its_lock() {
    let files = MemoryDisk::with_database(TempDb::create("lock_order", TABLE).read());
    let disk = TestDisk::with_files(files.clone());
    let pager = Pager::new(Box::new(disk.clone())).unwrap();
    let mut db = Database::with_store(pager, &Arc::default()).unwrap();
    let is_free = Rc::new(Cell::new(None));
    let answer = Rc::clone(&is_free);
    disk.run_before_lock(FileName::Lock, Lock::Exclusive, move || {
        let mut database = files.file(FileName::Database);
        answer.set(Some(database.try_lock(Lock::Exclusive).unwrap()));
    });
    db.execute("CREATE TABLE u(a)").unwrap();
    assert_eq!(is_free.get(), Some(false));
}

/// If a visitor stays longer than the store, the newest rows stay in the log of the store.
#[test]
fn the_last_connection_can_close_before_the_visitor() {
    let file = TempDb::create("lock_last", TABLE);
    let mut ours = open(&file, &Arc::default()).unwrap();
    ours.execute(ADD).unwrap();
    let visitor = visit(&file);
    drop(ours);
    Database::open(file.path()).unwrap_err();
    drop(visitor);
    drop(visit(&file));
    assert_eq!(number(&Database::open(file.path()).unwrap()), 1);
    assert_healthy(&file);
}

/// For the repair, a connection acts like a store. After it, the connection is an ordinary one, so
/// it must not read the file while a real store has newer rows.
#[test]
fn a_repair_does_not_make_a_connection_part_of_a_store() {
    let file = TempDb::create("lock_repair", TABLE);
    let mut ours = open(&file, &Arc::default()).unwrap();
    ours.execute(ADD).unwrap();
    let visitor = visit(&file);
    drop(ours); // the visitor stops the cleanup, so the next connection must do it
    drop(visitor);
    let repaired = Database::open(file.path()).unwrap();
    assert_eq!(number(&repaired), 1);

    let mut ours = open(&file, &Arc::default()).unwrap();
    ours.execute(ADD).unwrap();
    let result = repaired.query("SELECT n FROM t").map(drop);
    assert!(matches!(result, Err(Error::Locked)), "{result:?}");
    drop(ours);
    assert_eq!(number(&repaired), 2);
}

/// Two connections of a store work, and up to two visitors come and go in a random order.
#[test]
fn visits_at_any_time_lose_no_commit() {
    let (mut blocked, mut crashes) = (0, 0);
    for seed in 0..6 {
        let mut rng = Rng(seed);
        let file = TempDb::create(&format!("lock_random_{seed}"), TABLE);
        let store = Arc::new(VersionStore::default());
        let mut ours = [(); 2].map(|()| open(&file, &store).unwrap());
        let mut visitors = Vec::new();
        let mut expected = 0;
        for step in 0..100 {
            let context = format!("seed {seed}, step {step}");
            let who = rng.below(2);
            match rng.below(12) {
                0..4 => {
                    ours[who].execute(ADD).unwrap();
                    expected += 1;
                }
                4 => match ours[who].execute(&format!("BEGIN IMMEDIATE; {ADD}; COMMIT")) {
                    Ok(_) => expected += 1,
                    Err(error) => {
                        assert!(!visitors.is_empty(), "{context}: {error}");
                        let _ = ours[who].execute("ROLLBACK"); // perhaps `BEGIN` has failed
                        blocked += 1;
                    }
                },
                5 => {
                    let result = ours[who].checkpoint();
                    assert!(result.is_ok() || !visitors.is_empty(), "{context}");
                }
                6 if visitors.len() < 2 => visitors.push(visit(&file)),
                7 if !visitors.is_empty() => drop(visitors.remove(rng.below(visitors.len()))),
                8 => {
                    assert!(open(&file, &Arc::default()).is_err(), "{context}");
                    assert!(Database::open(file.path()).is_err(), "{context}");
                }
                9 => {
                    assert_eq!(number_after_a_crash(&file), expected, "{context}");
                    crashes += 1;
                }
                // The next step runs while the other connection is reading.
                10 if cfg!(windows) => {
                    ours[who].execute("BEGIN CONCURRENT").unwrap();
                    assert_eq!(number(&ours[who]), expected, "{context}");
                    if rng.below(2) == 0 && visitors.len() < 2 {
                        visitors.push(visit(&file));
                    }
                    visitors.truncate(rng.below(3));
                    ours[1 - who].execute(ADD).unwrap();
                    drop(ours[1 - who].checkpoint());
                    assert_eq!(number(&ours[who]), expected, "{context}");
                    ours[who].execute("COMMIT").unwrap();
                    expected += 1;
                }
                11 => {
                    drop(ours);
                    if rng.below(2) == 0 {
                        visitors.clear();
                    }
                    let first = open(&file, &store).or_else(|error| {
                        assert!(!visitors.is_empty(), "{context}: {error}");
                        visitors.clear();
                        open(&file, &store)
                    });
                    ours = [first.unwrap(), open(&file, &store).unwrap()];
                }
                _ => {}
            }
            assert_eq!(number(&ours[rng.below(2)]), expected, "{context}");
        }
        drop(visitors);
        drop(ours);
        assert_healthy(&file);
        assert_eq!(sqlite_number(&file.connect()).unwrap(), expected);
    }
    assert!(blocked > 5, "{blocked}");
    assert!(crashes > 20, "{crashes}");
}
