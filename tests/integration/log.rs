//! A connection keeps the log open. These tests delete, empty and replace it in the meantime.

use std::cell::RefCell;
use std::fs;
use std::ops::Range;
use std::rc::Rc;

use literust::io::{FileName, Lock};
use literust::{Database, Error};
use rusqlite::Connection;

use crate::change::open;
use crate::query::{run, sqlite_run};
use crate::support::{Rng, TempDb, TestDisk, assert_healthy, pragma};

const NUMBERS: &str = "SELECT a FROM t ORDER BY a";

fn insert(number: usize) -> String {
    format!("INSERT INTO t VALUES ({number})")
}

/// Returns a database with an empty table, which is not in a log any more.
fn test_disk(name: &str) -> TestDisk {
    let sql = "PRAGMA page_size = 512; PRAGMA journal_mode = WAL; CREATE TABLE t(a)";
    TestDisk::with_database(TempDb::create(name, sql).read())
}

/// Some systems need much time to open a file that has just changed.
#[test]
fn nobody_looks_again_for_a_log_that_is_still_needed() {
    let disk = test_disk("keep_open");
    let [mut first, mut second, reader] = [(); 3].map(|()| open(&disk));
    let mut work = |numbers: Range<usize>| {
        for number in numbers {
            first.execute(&insert(2 * number)).unwrap();
            second.execute("BEGIN").unwrap();
            assert_eq!(run(&second, NUMBERS).unwrap().len(), 2 * number + 1);
            second.execute(&insert(2 * number + 1)).unwrap();
            second.execute("COMMIT").unwrap();
            assert_eq!(run(&reader, NUMBERS).unwrap().len(), 2 * number + 2);
        }
    };
    work(0..2);
    let before = disk.times_opened(FileName::Log);
    work(2..20);
    assert_eq!(disk.times_opened(FileName::Log), before);
}

#[test]
fn a_commit_never_goes_into_a_deleted_log() {
    let disk = test_disk("deleted_log");
    let [mut writer, reader] = [(); 2].map(|()| open(&disk));
    for number in 0..12 {
        writer.execute(&insert(number)).unwrap();
        assert_eq!(run(&reader, NUMBERS).unwrap().len(), number + 1);
        if number % 3 == 1 {
            disk.move_log_and_delete_it();
        }
        if number % 2 == 1 {
            // The reader now knows that the log is gone, or that there is a new one.
            assert_eq!(run(&reader, NUMBERS).unwrap().len(), number + 1);
        }
        assert_eq!(run(&open(&disk), NUMBERS).unwrap().len(), number + 1);
    }
}

/// SQLite copies the log while it is open, and deletes it only when it closes. The second step
/// does not change the database any more.
#[test]
fn a_log_can_disappear_long_after_its_checkpoint() {
    let db = TempDb::create(
        "late_delete",
        "PRAGMA journal_mode = WAL; CREATE TABLE t(a)",
    );
    let mut ours = Database::open(db.path()).unwrap();
    ours.execute(&insert(0)).unwrap();
    let conn = db.connect();
    let frames: i64 = conn
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| row.get(2))
        .unwrap();
    assert!(frames > 0);
    assert_eq!(run(&ours, NUMBERS).unwrap().len(), 1);
    assert!(db.wal_path().exists());
    drop(conn);
    assert!(!db.wal_path().exists());

    ours.execute(&insert(1)).unwrap();
    assert_eq!(sqlite_run(&db.connect(), NUMBERS).unwrap().len(), 2);
}

/// SQLite deletes an empty log too, and this does not change the database at all.
#[test]
fn an_empty_log_can_disappear_without_a_trace() {
    let db = TempDb::create("empty_log", "PRAGMA journal_mode = WAL; CREATE TABLE t(a)");
    let mut ours = Database::open(db.path()).unwrap();
    for number in 0..3 {
        ours.execute(&insert(number)).unwrap();
        assert!(ours.checkpoint().unwrap());
        assert_eq!(fs::metadata(db.wal_path()).unwrap().len(), 0);
        let before = db.read();
        assert_eq!(
            sqlite_run(&db.connect(), NUMBERS).unwrap().len(),
            number + 1
        );
        assert!(!db.wal_path().exists());
        assert!(db.read() == before);
    }
    assert_eq!(run(&ours, NUMBERS).unwrap().len(), 3);
}

/// Here we have seen a commit that then failed, so the empty log is older than what we know.
#[test]
fn a_commit_that_was_cut_out_does_not_hide_a_deleted_log() {
    for in_transaction in [false, true] {
        let disk = test_disk("cut_and_deleted");
        let [mut writer, mut third] = [(); 2].map(|()| open(&disk));
        let other = Rc::new(RefCell::new(open(&disk)));

        // The disk fails at the last sync, when all frames are there. Before the writer can cut
        // them out again, somebody reads them.
        disk.fail_after(Some(4));
        disk.recover_after_error(true);
        let reader = Rc::clone(&other);
        disk.run_before_lock(FileName::Database, Lock::Exclusive, move || {
            assert_eq!(run(&reader.borrow(), NUMBERS).unwrap().len(), 1);
        });
        writer.execute(&insert(0)).unwrap_err();
        assert_eq!(disk.log_bytes(), b"");
        disk.move_log_and_delete_it();

        let mut other = other.borrow_mut();
        if in_transaction {
            other.execute("BEGIN").unwrap();
            assert_eq!(run(&other, NUMBERS).unwrap().len(), 0);
        }
        third.execute(&insert(1)).unwrap();
        if in_transaction {
            let error = other.execute(&insert(2)).unwrap_err();
            assert!(matches!(error, Error::Locked), "{error}");
            other.execute("ROLLBACK").unwrap();
        }
        assert_eq!(run(&other, NUMBERS).unwrap().len(), 1);
        other.execute(&insert(3)).unwrap();
        assert_eq!(run(&open(&disk), NUMBERS).unwrap().len(), 2);
    }
}

/// Leaves the log as if somebody had killed SQLite in the middle of a commit.
///
/// All frames are there, but SQLite writes the new end of the log into the `-shm` file only after
/// the sync. So the other connections of SQLite never use these frames. Everybody else does.
pub fn commit_without_an_end(db: &TempDb, sql: &str) {
    let name = format!("{}_copy", db.path().file_stem().unwrap().display());
    let copy = TempDb::new(&name);
    copy.write(&db.read());
    fs::copy(db.wal_path(), copy.wal_path()).unwrap();
    let conn = copy.connect();
    conn.execute_batch(sql).unwrap();
    fs::write(db.wal_path(), fs::read(copy.wal_path()).unwrap()).unwrap();
}

#[test]
fn a_commit_that_sqlite_did_not_finish_does_not_hide_a_deleted_log() {
    for has_written in [false, true] {
        let name = format!("unfinished_{has_written}");
        let db = TempDb::create(&name, "PRAGMA journal_mode = WAL; CREATE TABLE t(a)");
        let [mut ours, mut other] = [(); 2].map(|()| Database::open(db.path()).unwrap());
        let first = if has_written { &mut ours } else { &mut other };
        first.execute(&insert(0)).unwrap();

        let conn = db.connect();
        assert_eq!(sqlite_run(&conn, NUMBERS).unwrap().len(), 1);
        commit_without_an_end(&db, "CREATE TABLE extra(a)");
        assert_eq!(run(&ours, "SELECT * FROM extra").unwrap().len(), 0);
        drop(conn);
        assert!(!db.wal_path().exists());

        let conn = db.connect();
        sqlite_run(&conn, "SELECT * FROM extra").unwrap_err();
        conn.execute_batch(&insert(1)).unwrap();
        drop(conn);
        ours.execute(&insert(2)).unwrap();
        assert_eq!(sqlite_run(&db.connect(), NUMBERS).unwrap().len(), 3);
        drop(ours);
        sqlite_run(&db.connect(), "SELECT * FROM extra").unwrap_err();
        assert_healthy(&db);
    }
}

/// On Unix, a power failure can take away the name of a new file. [`Disk::create`] prevents this
/// also for a file of another program, but [`Disk::open`] does not.
///
/// [`Disk::create`]: literust::io::Disk::create
/// [`Disk::open`]: literust::io::Disk::open
#[test]
fn the_first_commit_makes_the_name_of_the_log_safe() {
    let disk = test_disk("safe_name");
    let [mut first, mut second] = [(); 2].map(|()| open(&disk));
    first.execute(&insert(0)).unwrap();
    assert_eq!(run(&second, NUMBERS).unwrap().len(), 1);
    let before = disk.times_created(FileName::Log);
    for number in 1..4 {
        second.execute(&insert(number)).unwrap();
        assert_eq!(disk.times_created(FileName::Log), before + 1);
    }
}

/// What SQLite can do between two of our transactions.
fn visit(conn: &Connection, numbers: &mut usize, rng: &mut Rng) {
    if rng.below(3) == 0 {
        // SQLite then has its locks in memory, and leaves our `-shm` file alone.
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")
            .unwrap();
    }
    for _ in 0..=rng.below(3) {
        match rng.below(9) {
            0..4 => {
                conn.execute_batch(&insert(*numbers)).unwrap();
                *numbers += 1;
            }
            4 => conn
                .execute_batch("PRAGMA journal_mode = DELETE; PRAGMA journal_mode = WAL")
                .unwrap(),
            5 => conn.execute_batch("VACUUM").unwrap(),
            6 => {} // only read
            _ => {
                let kind = ["PASSIVE", "FULL", "RESTART", "TRUNCATE"][rng.below(4)];
                conn.execute_batch(&format!("PRAGMA wal_checkpoint({kind})"))
                    .unwrap();
            }
        }
        let rows = sqlite_run(conn, NUMBERS).unwrap();
        assert_eq!(rows.len(), *numbers);
    }
}

/// All ways in which a log can disappear, become empty, or start again, in a random order.
#[test]
fn both_engines_can_take_turns_in_the_same_files() {
    let (mut deleted, mut unfinished) = (0, 0);
    for seed in 0..6 {
        let mut rng = Rng(seed);
        let name = format!("take_turns_{seed}");
        let db = TempDb::create(&name, "PRAGMA journal_mode = WAL; CREATE TABLE t(a)");
        let mut ours = [(); 3].map(|()| Database::open(db.path()).unwrap());
        let mut sqlite: Option<Connection> = None;
        let mut numbers = 0;
        for step in 0..120 {
            let who = rng.below(3);
            match rng.below(12) {
                0..6 => match ours[who].execute(&insert(numbers)) {
                    Ok(_) => numbers += 1,
                    Err(error) => assert!(sqlite.is_some(), "seed {seed}, step {step}: {error}"),
                },
                6 => drop(ours[who].checkpoint()), // an error if SQLite is there
                7 => ours[who] = Database::open(db.path()).unwrap(),
                8 if sqlite.is_none() => {
                    let conn = db.connect();
                    visit(&conn, &mut numbers, &mut rng);
                    // An exclusive connection would lock us out.
                    if pragma::<String>(&conn, "locking_mode") == "normal" {
                        sqlite = Some(conn);
                    }
                }
                9 if let Some(conn) = sqlite.take() => {
                    let rows = sqlite_run(&conn, NUMBERS).unwrap();
                    assert_eq!(rows.len(), numbers);
                    if db.wal_path().exists() {
                        // A new table changes page 1, and so the change counter.
                        let sql = format!("BEGIN; CREATE TABLE u(a); {}; COMMIT", insert(numbers));
                        commit_without_an_end(&db, &sql);
                        unfinished += 1;
                    }
                    run(&ours[who], NUMBERS).unwrap();
                    drop(conn);
                }
                9 | 10 => {
                    let conn = sqlite.take().unwrap_or_else(|| db.connect());
                    visit(&conn, &mut numbers, &mut rng);
                    drop(conn);
                    deleted += usize::from(!db.wal_path().exists());
                }
                _ => {}
            }
            let who = rng.below(3);
            let rows = run(&ours[who], NUMBERS).unwrap();
            assert_eq!(rows.len(), numbers, "seed {seed}, step {step}");
        }
        drop((ours, sqlite));
        assert_eq!(sqlite_run(&db.connect(), NUMBERS).unwrap().len(), numbers);
        assert_healthy(&db);
    }
    assert!(deleted > 40, "{deleted}");
    assert!(unfinished > 5, "{unfinished}");
}
