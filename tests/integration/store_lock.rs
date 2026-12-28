//! SQLite opens and closes a file while a version store is using it.
//!
//! It cannot read the file, but when it closes, it moves the page log into the database and deletes
//! the `-wal` and `-shm` files.

use std::fs;
use std::sync::Arc;

use literust::{Database, Error, Value, VersionStore};
use rusqlite::{Connection, ErrorCode};

use crate::support::{Rng, TempDb, assert_healthy};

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
