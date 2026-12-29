use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::thread;
use std::time::Duration;

use literust::format::header::PageSize;
use literust::format::wal::{ByteOrder, HEADER_LEN, WalHeader};
use literust::io::{Disk, FileName, Lock, MemoryDisk};
use literust::pager::Pager;
use literust::{Database, Error, Value};
use rusqlite::Connection;

use crate::change::{Pair, open, sqlite_execute};
use crate::query::{run, sqlite_run};
use crate::support::{Operation, Rng, TempDb, TestDisk, assert_healthy, number};

type Rows = Vec<Vec<Value>>;

const ALL_ROWS: &str = "SELECT rowid, * FROM t";

/// Opens a copy of a disk, as if the computer had just started.
fn open_copy(disk: &MemoryDisk) -> literust::Result<Database> {
    let copy = MemoryDisk::with_database(disk.read(FileName::Database));
    copy.write(FileName::Log, disk.read(FileName::Log));
    Database::new(Pager::new(Box::new(copy))?)
}

/// Gives SQLite a copy of the database and of its log.
fn write_copy(disk: &MemoryDisk, db: &TempDb) {
    for path in [db.path().with_extension("db-shm"), db.wal_path()] {
        let _ = fs::remove_file(path); // usually SQLite has deleted it
    }
    db.write(&disk.read(FileName::Database));
    let log = disk.read(FileName::Log);
    if !log.is_empty() {
        fs::write(db.wal_path(), log).unwrap();
    }
}

/// How much of the changes since the last sync is on the disk after a power failure.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Unsynced {
    /// All of them. This is also what the end of the program does.
    All,
    None,
    /// Any of them, in any order. A write can be there in part.
    Some,
}

/// Returns the disk after a failure that comes after these operations.
fn crash(
    start: &[u8],
    operations: &[(FileName, Operation)],
    unsynced: Unsynced,
    rng: &mut Rng,
) -> MemoryDisk {
    let disk = MemoryDisk::with_database(start.to_vec());
    apply(&disk, operations, unsynced, rng);
    disk
}

/// Repeats operations on another disk, up to the moment of a power failure.
pub fn apply(
    disk: &MemoryDisk,
    operations: &[(FileName, Operation)],
    unsynced: Unsynced,
    rng: &mut Rng,
) {
    let mut last_sync = BTreeMap::new();
    for (i, (name, operation)) in operations.iter().enumerate() {
        if *operation == Operation::Sync {
            last_sync.insert(*name, i);
        }
    }
    for (i, (name, operation)) in operations.iter().enumerate() {
        let is_safe = last_sync.get(name).is_some_and(|sync| i < *sync);
        let mut survives = || match unsynced {
            _ if is_safe => true,
            Unsynced::All => true,
            Unsynced::None => false,
            Unsynced::Some => rng.below(2) == 0,
        };
        let mut file = disk.create(*name).unwrap();
        match operation {
            Operation::Write { offset, bytes } => {
                // The disk writes sectors of 512 bytes, each of them completely or not at all.
                let mut at = 0;
                while at < bytes.len() {
                    let position = offset + at as u64;
                    let rest = 512 - usize::try_from(position % 512).unwrap();
                    let end = bytes.len().min(at + rest);
                    if survives() {
                        file.write_at(position, &bytes[at..end]).unwrap();
                    }
                    at = end;
                }
            }
            Operation::SetSize(size) => {
                if survives() {
                    file.set_size(*size).unwrap();
                }
            }
            Operation::Sync => {}
        }
    }
}

/// The goal of step 8. The disk stops after every operation of a long script.
#[test]
fn after_every_crash_a_transaction_is_there_completely_or_not_at_all() {
    let start = TempDb::with_page_size("crash_start", 512).read();
    let disk = TestDisk::with_database(start.clone());
    let mut db = open(&disk);
    db.execute("CREATE TABLE t(a, b)").unwrap();

    // The rows after each statement, and how many operations the disk had done by then.
    let mut states: Vec<(usize, Rows)> = vec![(disk.operations().len(), Vec::new())];
    let first = "INSERT INTO t VALUES (1, hex('some text for the first row'))";
    let steps = [
        first,
        "INSERT INTO t SELECT a + 1, b || a FROM t; INSERT INTO t SELECT a + 2, b FROM t",
        "INSERT INTO t SELECT a + 4, b || b FROM t",
        "checkpoint",
        "UPDATE t SET b = a || b WHERE a % 2 = 0",
        "BEGIN; DELETE FROM t WHERE a = 3; UPDATE t SET a = -a; INSERT INTO t VALUES (9, 9); COMMIT",
        "checkpoint",
        "UPDATE t SET b = 'short' WHERE a < -5",
        "UPDATE t SET a = a + 1",
        "BEGIN; DELETE FROM t; ROLLBACK",
        "CREATE TABLE u(x); INSERT INTO t VALUES (10, 'LONG')",
        "checkpoint",
        "DELETE FROM t WHERE a = 10; INSERT INTO t SELECT a, b FROM t",
    ];
    for step in steps {
        let step = &step.replace("LONG", &"long".repeat(800));
        if step == "checkpoint" {
            assert!(db.checkpoint().unwrap());
        } else if step.starts_with("BEGIN") {
            db.execute(step).unwrap();
        } else {
            for statement in literust::sql::parse(step).unwrap() {
                db.change(&statement).unwrap();
                states.push((disk.operations().len(), run(&db, ALL_ROWS).unwrap()));
            }
            continue;
        }
        states.push((disk.operations().len(), run(&db, ALL_ROWS).unwrap()));
    }
    drop(db); // this is one more checkpoint
    let operations = disk.operations();
    assert!(operations.len() > 95, "{}", operations.len());

    let theirs = TempDb::new("crash_sqlite");
    let mut rng = Rng(8);
    let mut seen = [0; 2];
    for count in states[0].0..=operations.len() {
        let done = states.iter().filter(|(end, _)| *end <= count).count() - 1;
        let some = [Unsynced::Some; 12];
        let cases = [Unsynced::All, Unsynced::None].into_iter().chain(some);
        for (i, unsynced) in cases.enumerate() {
            let context = format!("after {count} operations, {unsynced:?} {i}");
            let crashed = crash(&start, &operations[..count], unsynced, &mut rng);
            let mut db = open_copy(&crashed).unwrap_or_else(|error| panic!("{context}: {error}"));
            let rows = run(&db, ALL_ROWS).unwrap_or_else(|error| panic!("{context}: {error}"));
            // What is finished must be there. The statement that is running may be there.
            let possible = &states[done..states.len().min(done + 2)];
            let found = possible.iter().position(|(_, state)| *state == rows);
            seen[found.unwrap_or_else(|| panic!("{context}: {rows:?}"))] += 1;

            // SQLite must agree. It takes longer, so it only looks at some cases.
            if i < 3 {
                write_copy(&crashed, &theirs);
                assert_healthy(&theirs);
                let conn = theirs.connect();
                assert_eq!(sqlite_run(&conn, ALL_ROWS).unwrap(), rows, "{context}");
            }
            // Life goes on after a crash.
            db.execute("INSERT INTO t VALUES ('new', 1)").unwrap();
            assert_eq!(run(&db, ALL_ROWS).unwrap().len(), rows.len() + 1);
        }
    }
    assert!(seen[0] > 1000 && seen[1] > 5, "{seen:?}");
}

/// The pages of a failed commit can be complete in the log. They must not come back.
#[test]
fn a_failed_commit_leaves_no_trace() {
    let theirs = TempDb::with_page_size("failed_commit_log", 512);
    let sql = "INSERT INTO t SELECT a || hex(hex(hex(hex(a)))) FROM t";
    let prepare = |disk: &TestDisk| {
        let mut db = open(disk);
        db.execute("CREATE TABLE t(a); INSERT INTO t VALUES (hex('some text')), (hex('and more'))")
            .unwrap();
        db
    };
    let disk = TestDisk::with_database(theirs.read());
    let mut db = prepare(&disk);
    let before = disk.operations().len();
    let rows = run(&db, ALL_ROWS).unwrap();
    db.execute(sql).unwrap();
    let writes = disk.operations().len() - before;
    assert!(writes >= 5, "{writes}");
    let start = theirs.read();
    let mut rng = Rng(3);

    for changes_that_work in 0..writes {
        // The disk is broken for a moment: only one change fails, but the cleanup works.
        for is_broken_forever in [true, false] {
            let disk = TestDisk::with_database(theirs.read());
            let mut db = prepare(&disk);
            disk.fail_after(Some(changes_that_work));
            disk.recover_after_error(!is_broken_forever);
            let error = if changes_that_work % 2 == 0 {
                db.execute(sql).unwrap_err()
            } else {
                db.execute(&format!("BEGIN; {sql}; COMMIT")).unwrap_err()
            };
            assert!(matches!(error, Error::Io(_)), "{error}");
            disk.fail_after(None);

            if is_broken_forever && changes_that_work > 0 {
                // Nobody knows what is in the log, so this connection may not go on.
                for sql in [
                    "CREATE TABLE u(x)",
                    "DELETE FROM t",
                    "SELECT 1 FROM t",
                    "BEGIN IMMEDIATE",
                ] {
                    let error = db.execute(sql).unwrap_err().to_string();
                    assert!(error.contains("must be opened again"), "{sql}: {error}");
                }
                assert!(db.checkpoint().is_err());
                drop(db);
                // Either state is fine, but it must be a healthy one.
                let len = run(&open(&disk), ALL_ROWS).unwrap().len();
                assert!([2, 4].contains(&len));
                theirs_agrees(&disk, len);
                continue;
            }
            assert_eq!(run(&db, ALL_ROWS).unwrap(), rows);
            let error = db.execute("COMMIT").unwrap_err().to_string();
            assert!(error.contains("no transaction is active"), "{error}");
            // We have told the user that the commit failed, so a crash may not bring it back.
            // The worst case is that the disk has everything except what cuts the log.
            let mut operations = disk.operations();
            if matches!(operations.last(), Some((_, Operation::SetSize(_)))) {
                operations.pop();
            }
            let crashed = crash(&start, &operations, Unsynced::All, &mut rng);
            assert_eq!(run(&open_copy(&crashed).unwrap(), ALL_ROWS).unwrap(), rows);
            drop(db);
            assert_eq!(run(&open(&disk), ALL_ROWS).unwrap(), rows);
            let mut db = open(&disk);
            db.execute(sql).unwrap();
            assert_eq!(run(&db, ALL_ROWS).unwrap().len(), 4);
            theirs_agrees(&disk, 4);
        }
    }
}

fn theirs_agrees(disk: &TestDisk, len: usize) {
    let theirs = TempDb::new("failed_commit_sqlite");
    theirs.write(&disk.saved_bytes());
    assert_healthy(&theirs);
    let rows = sqlite_run(&theirs.connect(), ALL_ROWS).unwrap();
    assert_eq!(rows.len(), len);
}

/// SQLite writes the log, and we read it.
#[test]
fn damaged_logs_mean_the_same_as_in_sqlite() {
    let source = TempDb::with_page_size("log_source", 1024);
    let conn = source.connect();
    // With such a small limit, SQLite often starts the log again and leaves old frames in it.
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA synchronous = OFF; PRAGMA wal_autocheckpoint = 25;
        CREATE TABLE t(a, b);",
    )
    .unwrap();
    let theirs = TempDb::new("log_copy");
    let mut rng = Rng(17);
    let mut results = BTreeSet::new();
    let mut had_old_frames = 0;
    let mut refused = 0;
    for step in 0..40 {
        let sql = match rng.below(5) {
            0 => format!("DELETE FROM t WHERE a % 5 = {}", rng.below(5)),
            1 => "UPDATE t SET b = b || a WHERE a % 2 = 0".to_owned(),
            _ => format!(
                "INSERT INTO t VALUES ({}, hex(zeroblob({})))",
                rng.below(100),
                rng.below(900)
            ),
        };
        conn.execute_batch(&sql).unwrap();
        let log = fs::read(source.wal_path()).unwrap();
        for case in 0..8 {
            let mut damaged = log.clone();
            match case {
                0 => {}
                1..=3 => damaged.truncate(rng.below(log.len())),
                4..=6 => {
                    let at = rng.below(if case == 4 { 100 } else { log.len() });
                    damaged[at] ^= 1 << rng.below(8);
                }
                _ => {
                    // One frame is somewhere else.
                    let frames = (log.len() - 32) / 1048;
                    let start = |frame: usize| 32 + frame * 1048;
                    let (from, to) = (start(rng.below(frames)), start(rng.below(frames)));
                    damaged.copy_within(from..from + 1048, to);
                }
            }
            // Both engines move the valid part of the log into the database. The result must be
            // the same, byte for byte, even if a cut log makes no sense.
            let disk = MemoryDisk::with_database(source.read());
            disk.write(FileName::Log, damaged);
            write_copy(&disk, &theirs);
            if sqlite_run(&theirs.connect(), "PRAGMA wal_checkpoint").is_err() {
                refused += 1; // the first page does not fit to the others at all
                continue;
            }
            let mut pager = Pager::new(Box::new(disk.clone())).unwrap();
            assert!(pager.checkpoint().unwrap());
            let ours = disk.read(FileName::Database);
            assert!(ours == theirs.read(), "step {step}, case {case}");
            results.insert(ours);
        }
        let disk = MemoryDisk::with_database(source.read());
        disk.write(FileName::Log, log.clone());
        let pager = Pager::new(Box::new(disk)).unwrap();
        let used = 32 + usize::try_from(pager.log_frames()).unwrap() * 1048;
        had_old_frames += usize::from(used < log.len());
    }
    assert!(results.len() > 40, "{}", results.len());
    assert!(had_old_frames > 5, "{had_old_frames}");
    assert!(refused < 20, "{refused}");
}

/// Both engines change the same files in turn, and both leave a log behind.
#[test]
fn both_engines_can_continue_the_log_of_the_other() {
    let theirs = TempDb::with_page_size("log_in_turn", 512);
    let disk = MemoryDisk::with_database(theirs.read());
    let mut model: Vec<Vec<Value>> = Vec::new();
    open_disk(&disk).execute("CREATE TABLE t(a, b)").unwrap();
    let mut rng = Rng(5);
    let mut sizes = [0, 0];
    for turn in 0..60 {
        let mut statements = Vec::new();
        for _ in 0..=rng.below(4) {
            let n = rng.below(1000);
            statements.push(match rng.below(4) {
                0 => format!("DELETE FROM t WHERE a % 7 = {}", n % 7),
                1 => format!("UPDATE t SET b = b || a WHERE a % 5 = {}", n % 5),
                _ => format!("INSERT INTO t VALUES ({n}, '{}')", "x".repeat(n)),
            });
        }
        if turn % 2 == 0 {
            // Without `drop`, there is no checkpoint, and the log stays.
            let mut db = open_disk(&disk);
            assert_eq!(run(&db, ALL_ROWS).unwrap(), model, "turn {turn}");
            for sql in statements {
                db.execute(&sql).unwrap();
            }
            model = run(&db, ALL_ROWS).unwrap();
            let copy = MemoryDisk::with_database(disk.read(FileName::Database));
            copy.write(FileName::Log, disk.read(FileName::Log));
            write_copy(&copy, &theirs);
            sizes[0] += copy.read(FileName::Log).len();
        } else {
            let conn = theirs.connect();
            assert_eq!(sqlite_run(&conn, ALL_ROWS).unwrap(), model, "turn {turn}");
            conn.execute_batch(&statements.join(";")).unwrap();
            model = sqlite_run(&conn, ALL_ROWS).unwrap();
            // The connection is still open, so SQLite has not deleted the log.
            disk.write(FileName::Database, theirs.read());
            let log = fs::read(theirs.wal_path()).unwrap();
            sizes[1] += log.len();
            disk.write(FileName::Log, log);
            drop(conn);
            assert_healthy(&theirs);
        }
    }
    assert!(sizes[0] > 100_000 && sizes[1] > 100_000, "{sizes:?}");
}

fn open_disk(disk: &MemoryDisk) -> Database {
    Database::new(Pager::new(Box::new(disk.clone())).unwrap()).unwrap()
}

#[test]
fn transactions_work_like_in_sqlite() {
    let mut pair = Pair::with_page_size("transaction_script", 512);
    let create = "CREATE TABLE t(id INTEGER PRIMARY KEY, n INT NOT NULL CHECK ((n < 50)), s)";
    pair.run(create).unwrap();
    let mut rng = Rng(2);
    let mut counts = BTreeMap::new();
    for i in 0..2500 {
        let (id, n) = (rng.below(30), rng.below(60));
        let conflict = [
            "",
            "OR ABORT",
            "OR FAIL",
            "OR IGNORE",
            "OR REPLACE",
            "OR ROLLBACK",
        ][rng.below(6)];
        let sql = match rng.below(16) {
            0 => ["BEGIN", "BEGIN IMMEDIATE", "BEGIN EXCLUSIVE TRANSACTION"][rng.below(3)].into(),
            1 => ["COMMIT", "END TRANSACTION"][rng.below(2)].into(),
            2 if rng.below(2) == 0 => "ROLLBACK".into(),
            3 => format!("DELETE FROM t WHERE n % 4 = {}", n % 4),
            4 => format!("UPDATE {conflict} t SET id = id + 1, n = n + 1 WHERE id > {id}"),
            5 => format!("UPDATE {conflict} t SET n = n + 7, s = s || s WHERE id < {id}"),
            6 => "INSERT INTO missing VALUES (1)".into(),
            7 if i % 10 == 0 => format!("CREATE TABLE u{i}(x)"),
            8 => format!("INSERT {conflict} INTO t SELECT id + {n}, n + 9, s FROM t"),
            _ => format!(
                "INSERT {conflict} INTO t VALUES ({id}, {n}, 1), ({id} + 1, {n} + 2, '{}')",
                "x".repeat(n * 9)
            ),
        };
        let result = pair.run(&sql);
        pair.assert_same_rows("t", &sql);
        let definitions = "SELECT name, sql FROM sqlite_schema";
        let expected = sqlite_run(&pair.conn, definitions).unwrap();
        assert_eq!(run(&pair.ours, definitions).unwrap(), expected, "{sql}");
        let kind = match result {
            Ok(_) => sql.split(' ').next().unwrap().to_owned(),
            Err(message) => message.split(':').next().unwrap().to_owned(),
        };
        *counts.entry(kind).or_insert(0) += 1;
    }
    for expected in [
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "cannot start a transaction within a transaction",
        "cannot commit - no transaction is active",
        "cannot rollback - no transaction is active",
        "UNIQUE constraint failed",
        "CHECK constraint failed",
    ] {
        assert!(counts.get(expected) > Some(&10), "{expected}: {counts:?}");
    }
    let _ = pair.run("COMMIT");
    pair.finish(&["t"]);
}

/// Several connections of each engine do the same things at the same time.
#[test]
fn connections_exclude_each_other_like_in_sqlite() {
    let mut busy = 0;
    let mut different = 0;
    for seed in 0..12 {
        let theirs = TempDb::create(
            &format!("connections_{seed}"),
            "PRAGMA journal_mode = WAL; CREATE TABLE t(a, b); INSERT INTO t VALUES (0, 'first')",
        );
        let disk = MemoryDisk::with_database(theirs.read());
        let mut ours: Vec<Database> = (0..3).map(|_| open_disk(&disk)).collect();
        let conns: Vec<Connection> = (0..3).map(|_| theirs.connect()).collect();
        for conn in &conns {
            conn.busy_timeout(Duration::ZERO).unwrap();
            conn.execute_batch("PRAGMA synchronous = OFF").unwrap();
        }
        let mut rng = Rng(seed);
        for i in 0..400 {
            let who = rng.below(3);
            let sql = match rng.below(12) {
                0 | 1 => "BEGIN".to_owned(),
                2 => "BEGIN IMMEDIATE".to_owned(),
                3 | 4 => "COMMIT".to_owned(),
                5 => "ROLLBACK".to_owned(),
                6 => format!("UPDATE t SET b = {i} WHERE a % 3 = {}", i % 3),
                7 => format!("DELETE FROM t WHERE a % 9 = {}", i % 9),
                8 | 9 => format!("INSERT INTO t VALUES ({i}, 'by {who}')"),
                _ => {
                    let rows = run(&ours[who], ALL_ROWS).unwrap();
                    let expected = sqlite_run(&conns[who], ALL_ROWS).unwrap();
                    assert_eq!(rows, expected, "seed {seed}, step {i}");
                    let others = run(&ours[(who + 1) % 3], ALL_ROWS).unwrap();
                    let _ = sqlite_run(&conns[(who + 1) % 3], ALL_ROWS).unwrap();
                    different += usize::from(rows != others);
                    continue;
                }
            };
            let result = ours[who].execute(&sql).map_err(|error| error.to_string());
            let expected = sqlite_execute(&conns[who], &sql);
            assert_eq!(result, expected, "seed {seed}, step {i}: {who} {sql}");
            busy += usize::from(result == Err("database is locked".to_owned()));
            if rng.below(20) == 0 {
                let _ = ours[who].checkpoint(); // must not change what anybody sees
            }
        }
    }
    assert!(busy > 200 && different > 50, "{busy} {different}");
}

#[test]
fn a_running_query_keeps_its_snapshot() {
    let db = TempDb::with_page_size("snapshot", 512);
    let mut writer = Database::open(db.path()).unwrap();
    writer
        .execute(
            "CREATE TABLE t(a); INSERT INTO t VALUES (hex(hex(hex('a longer text')))), (2), (3)",
        )
        .unwrap();
    writer.execute("INSERT INTO t SELECT a FROM t").unwrap();
    let reader = Database::open(db.path()).unwrap();
    let expected = run(&reader, ALL_ROWS).unwrap();
    assert_eq!(expected.len(), 6);

    let mut rows = reader.query(ALL_ROWS).unwrap();
    let mut found = vec![rows.next().unwrap().unwrap()];
    writer
        .execute("UPDATE t SET a = 'new'; DELETE FROM t WHERE rowid > 4")
        .unwrap();
    // The reader still needs the old pages of the database.
    assert!(!writer.checkpoint().unwrap());
    // A second query of the same connection sees the same state as the first.
    assert_eq!(run(&reader, ALL_ROWS).unwrap(), expected);
    found.extend(rows.by_ref().map(Result::unwrap));
    assert_eq!(found, expected);
    drop(rows);
    assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 4);
    assert!(writer.checkpoint().unwrap());
    assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 4);

    // A cursor keeps its snapshot too.
    let mut cursor = reader.table("t").unwrap();
    cursor.first().unwrap();
    writer.execute("DELETE FROM t").unwrap();
    assert!(!writer.checkpoint().unwrap());
    let mut count = 1;
    while cursor.advance().unwrap() {
        count += 1;
    }
    assert_eq!(count, 4);
    drop(cursor);
    assert_eq!(run(&reader, ALL_ROWS).unwrap(), Rows::new());
}

#[test]
fn a_transaction_sees_its_own_changes_and_no_others() {
    let db = TempDb::create("isolation", "PRAGMA journal_mode = WAL; CREATE TABLE t(a)");
    let mut first = Database::open(db.path()).unwrap();
    let mut second = Database::open(db.path()).unwrap();
    let count = |db: &Database| run(db, ALL_ROWS).unwrap().len();
    first
        .execute("BEGIN; INSERT INTO t VALUES (1), (2)")
        .unwrap();
    assert_eq!((count(&first), count(&second)), (2, 0));
    // There can be only one writer, and no checkpoint at the same time.
    assert!(!second.checkpoint().unwrap());
    let error = second.execute("INSERT INTO t VALUES (3)").unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
    second.execute("BEGIN").unwrap();
    assert_eq!(count(&second), 0);
    first.execute("COMMIT").unwrap();
    assert_eq!((count(&first), count(&second)), (2, 0));
    // The second transaction has seen an old state. A change would be based on old data.
    let error = second.execute("INSERT INTO t VALUES (3)").unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
    second.execute("COMMIT; INSERT INTO t VALUES (3)").unwrap();
    assert_eq!((count(&first), count(&second)), (3, 3));

    // Statements that change nothing do not need the lock.
    second.execute("DELETE FROM missing").unwrap_err();
    second
        .execute("BEGIN; CREATE TABLE IF NOT EXISTS t(a)")
        .unwrap();
    second.execute("DELETE FROM missing").unwrap_err();
    first.execute("INSERT INTO t VALUES (4)").unwrap();
    second
        .execute("COMMIT; CREATE TABLE IF NOT EXISTS t(a)")
        .unwrap();
    first.execute("BEGIN; DELETE FROM t").unwrap();
    first.execute("DELETE FROM missing").unwrap_err();
    assert_eq!((count(&first), count(&second)), (0, 4));
    first
        .execute("ROLLBACK; DELETE FROM t WHERE a = 4")
        .unwrap();

    // Closing a connection forgets its open transaction.
    second.execute("BEGIN; DELETE FROM t").unwrap();
    drop(second);
    assert_eq!(count(&first), 3);
    first.execute("DELETE FROM t WHERE a = 1").unwrap();
    assert_eq!(count(&first), 2);
}

/// After a failed commit, another transaction can take the place of frames that we have seen.
#[test]
fn a_reader_notices_a_new_end_of_the_log() {
    let disk = MemoryDisk::with_database(TempDb::with_page_size("new_end", 512).read());
    let mut writer = open_disk(&disk);
    writer
        .execute("CREATE TABLE t(a); INSERT INTO t VALUES ('first')")
        .unwrap();
    let database = disk.read(FileName::Database);
    let log = disk.read(FileName::Log);
    // Two versions of the next transaction, with the same length.
    let [seen, real] = ["seen", "real"].map(|value| {
        let copy = MemoryDisk::with_database(database.clone());
        copy.write(FileName::Log, log.clone());
        let mut db = open_disk(&copy);
        db.execute(&format!("UPDATE t SET a = '{value}'")).unwrap();
        copy.read(FileName::Log)
    });
    assert_eq!(seen.len(), real.len());

    let mut reader = open_disk(&disk);
    for (log, value) in [
        (&log, "first"),
        (&seen, "seen"),
        (&real, "real"),
        (&log, "first"),
    ] {
        disk.write(FileName::Log, log.clone());
        let expected = vec![vec![Value::Integer(1), Value::Text(value.to_owned())]];
        assert_eq!(run(&reader, ALL_ROWS).unwrap(), expected);
    }
    // A transaction that has seen the old end may not write.
    reader.execute("BEGIN").unwrap();
    assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 1);
    disk.write(FileName::Log, seen);
    let error = reader.execute("DELETE FROM t").unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
}

/// SQLite on a processor that stores the high byte first writes its checksums in this way.
#[test]
fn logs_with_the_other_byte_order_work() {
    let theirs = TempDb::with_page_size("byte_order", 512);
    let disk = MemoryDisk::with_database(theirs.read());
    open_disk(&disk).execute("CREATE TABLE t(a)").unwrap();
    let mut db = open_disk(&disk);
    db.execute("INSERT INTO t VALUES (hex(hex('some text'))); INSERT INTO t SELECT a FROM t")
        .unwrap();

    let mut log = disk.read(FileName::Log);
    let old = WalHeader::parse(log.first_chunk().unwrap())
        .unwrap()
        .unwrap();
    let new = WalHeader {
        byte_order: ByteOrder::HighFirst,
        ..old
    };
    let (_, mut old_sum) = old.to_bytes();
    let (bytes, mut new_sum) = new.to_bytes();
    log[..HEADER_LEN].copy_from_slice(&bytes);
    for frame in log[HEADER_LEN..].chunks_mut(new.frame_len()) {
        let opened = old.open_frame(frame, old_sum).unwrap();
        old_sum = opened.checksum;
        new_sum = new.seal_frame(frame, opened.page, opened.commit, new_sum);
    }
    let other = MemoryDisk::with_database(disk.read(FileName::Database));
    other.write(FileName::Log, log);

    // We go on in the same log, and SQLite reads all of it.
    let mut db = open_disk(&other);
    assert_eq!(run(&db, ALL_ROWS).unwrap().len(), 2);
    db.execute("INSERT INTO t VALUES ('ours')").unwrap();
    write_copy(&other, &theirs);
    let rows = sqlite_run(&theirs.connect(), ALL_ROWS).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(run(&db, ALL_ROWS).unwrap(), rows);
    assert_healthy(&theirs);
}

#[test]
fn a_log_with_pages_of_another_size_is_an_error() {
    let database = TempDb::create("other_page_size", "CREATE TABLE t(a)").read();
    for page_size in [4096, 1024] {
        let header = WalHeader::new(PageSize::new(page_size).unwrap(), [1; 8]);
        let (bytes, checksum) = header.to_bytes();
        let mut frame = vec![0; header.frame_len()];
        frame[24..].copy_from_slice(&database[4096..][..page_size as usize]);
        header.seal_frame(&mut frame, number(2), Some(2), checksum);
        let disk = MemoryDisk::with_database(database.clone());
        disk.write(FileName::Log, [&bytes[..], &frame].concat());
        let result = open_copy(&disk).map(|db| run(&db, ALL_ROWS).unwrap().len());
        match page_size {
            4096 => assert_eq!(result.unwrap(), 0),
            _ => assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}"),
        }
    }
}

#[test]
fn a_reader_follows_a_log_that_starts_again() {
    let disk = MemoryDisk::with_database(TempDb::with_page_size("starts_again", 512).read());
    let mut writer = open_disk(&disk);
    let reader = open_disk(&disk);
    let same = |step: &str| {
        let rows = run(&open_disk(&disk), ALL_ROWS).unwrap();
        assert_eq!(run(&reader, ALL_ROWS).unwrap(), rows, "{step}");
    };
    writer
        .execute("CREATE TABLE t(a); INSERT INTO t VALUES (hex(hex(hex('many pages')))), (2)")
        .unwrap();
    let mut salts = BTreeSet::new();
    for i in 0..6 {
        writer.execute("INSERT INTO t SELECT a FROM t").unwrap();
        same("all pages are in the log");
        assert!(writer.checkpoint().unwrap());
        // The new log has only the last page of the table.
        writer
            .execute(&format!("INSERT INTO t VALUES ({i})"))
            .unwrap();
        same("the log has started again");
        // The reader has pages of the database in its cache, which are old now.
        writer
            .execute(&format!("UPDATE t SET a = {i} || a WHERE a <> 1"))
            .unwrap();
        assert!(writer.checkpoint().unwrap());
        writer.execute("INSERT INTO t VALUES (1)").unwrap();
        same("the reader has missed a checkpoint");
        salts.insert(disk.read(FileName::Log)[16..24].to_vec());
    }
    assert_eq!(salts.len(), 6, "every log has its own salt");
    // A crash can leave only the header behind.
    assert!(writer.checkpoint().unwrap());
    writer.execute("INSERT INTO t VALUES (1)").unwrap();
    let mut log = disk.read(FileName::Log);
    assert!(writer.checkpoint().unwrap());
    assert!(log.len() > 32);
    log.truncate(32);
    disk.write(FileName::Log, log);
    same("the log has no frame");
    writer.execute("DELETE FROM t WHERE a = 1").unwrap();
    same("the log has a new header");
}

/// A SQLite connection that started to read before our first change does not see our log. It then
/// uses a journal, although the log is there. After a crash, both files exist.
#[test]
fn a_known_log_does_not_hide_a_new_journal() {
    let disk = MemoryDisk::with_database(TempDb::with_page_size("new_journal", 512).read());
    let mut ours = open_disk(&disk);
    ours.execute("CREATE TABLE t(a); INSERT INTO t VALUES (1)")
        .unwrap();
    assert_eq!(run(&ours, ALL_ROWS).unwrap().len(), 1);
    let files = || [FileName::Database, FileName::Log].map(|name| disk.read(name));
    let before = files();

    disk.write(FileName::Journal, b"old pages".to_vec());
    for _ in 0..2 {
        let result = run(&ours, ALL_ROWS);
        assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
        assert!(ours.execute("INSERT INTO t VALUES (2)").is_err());
        assert!(ours.checkpoint().is_err());
    }
    assert!(files() == before, "SQLite must first undo its transaction");

    disk.write(FileName::Journal, Vec::new());
    assert_eq!(run(&ours, ALL_ROWS).unwrap().len(), 1);
}

/// The locks of SQLite exclude ours only on Windows.
#[cfg(windows)]
#[test]
fn the_first_log_waits_until_sqlite_has_finished_reading() {
    let db = TempDb::create(
        "first_log",
        "CREATE TABLE t(a); INSERT INTO t VALUES ('old'), ('old'), ('old')",
    );
    let conn = db.connect();
    let mut ours = Database::open(db.path()).unwrap();
    conn.execute_batch("BEGIN").unwrap();
    assert_eq!(sqlite_run(&conn, ALL_ROWS).unwrap().len(), 3);

    // This connection does not look for a log before its transaction ends.
    let change = "UPDATE t SET a = 'ours' WHERE rowid = 1";
    let error = ours.execute(change).unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
    conn.execute_batch("UPDATE t SET a = 'theirs' WHERE rowid = 2; COMMIT")
        .unwrap();
    ours.execute(change).unwrap();
    // Now the log is there, and SQLite uses it for its next transaction.
    conn.execute_batch("UPDATE t SET a = 'last' WHERE rowid = 3")
        .unwrap();
    assert_eq!(
        run(&ours, ALL_ROWS).unwrap(),
        sqlite_run(&conn, ALL_ROWS).unwrap()
    );
    drop(ours);
    let rows = sqlite_run(&conn, "SELECT a FROM t").unwrap();
    let expected = ["ours", "theirs", "last"].map(|text| vec![Value::Text(text.to_owned())]);
    assert_eq!(rows, expected);
    drop(conn);
    assert_healthy(&db);
}

/// The same with locks in memory, and with a transaction that tries its commit again.
#[test]
fn only_the_first_log_needs_the_database_for_itself() {
    let sql = "CREATE TABLE t(a); INSERT INTO t VALUES (1)";
    let disk = TestDisk::with_database(TempDb::create("first_log_memory", sql).read());
    let before = disk.bytes();
    let (mut writer, reader) = (open(&disk), open(&disk));
    let mut rows = reader.query(ALL_ROWS).unwrap();
    assert!(rows.next().unwrap().is_ok());

    writer.execute("BEGIN; INSERT INTO t VALUES (2)").unwrap();
    for _ in 0..2 {
        let error = writer.execute("COMMIT").unwrap_err();
        assert!(matches!(error, Error::Locked), "{error}");
        assert_eq!(run(&writer, ALL_ROWS).unwrap().len(), 2, "still open");
    }
    assert_eq!((disk.log_bytes().len(), disk.bytes()), (0, before));
    drop(rows);
    let mut other = disk.open(FileName::Database).unwrap().unwrap();
    let is_alone = other.try_lock(Lock::Exclusive).unwrap();
    assert!(!is_alone, "the open transaction is still a reader");
    writer.execute("COMMIT").unwrap();

    // From now on, readers are not in the way, because all of them know the log.
    let mut rows = reader.query(ALL_ROWS).unwrap();
    assert!(rows.next().unwrap().is_ok());
    writer.execute("INSERT INTO t VALUES (3)").unwrap();
    drop(rows);
    assert!(writer.checkpoint().unwrap());
    let mut rows = reader.query(ALL_ROWS).unwrap();
    assert!(rows.next().unwrap().is_ok());
    writer.execute("INSERT INTO t VALUES (4)").unwrap();
    drop(rows);
    assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 4);
}

/// We give back the shared lock before we ask for the exclusive one. SQLite can be faster.
#[test]
fn a_change_between_two_locks_is_not_lost() {
    let theirs = TempDb::create(
        "between_locks",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1)",
    );
    let old = theirs.read();
    let conn = theirs.connect();
    conn.execute_batch("INSERT INTO t VALUES (2)").unwrap();
    let new = theirs.read();
    let gaps = [
        (FileName::Database, new.clone(), false),
        (FileName::Database, new.clone(), true), // and a reader stays
        (FileName::Journal, b"old pages".to_vec(), false),
    ];
    for (name, bytes, has_reader) in gaps {
        for start in ["", "BEGIN; SELECT a FROM t; "] {
            let disk = TestDisk::with_database(old.clone());
            let mut ours = open(&disk);
            let mut reader = disk.open(FileName::Database).unwrap().unwrap();
            if has_reader {
                assert!(reader.try_lock(Lock::Shared).unwrap());
            }
            disk.write_before_exclusive_lock(name, bytes.clone());
            let end = if start.is_empty() { "" } else { "; COMMIT" };
            let sql = format!("{start}INSERT INTO t VALUES (3){end}");
            let error = ours.execute(&sql).unwrap_err();
            assert!(error.to_string().contains("undone"), "{name:?}: {error}");
            assert_eq!(disk.log_bytes().len(), 0);

            // The transaction is over, because its state does not exist any more.
            reader.unlock().unwrap();
            if name == FileName::Journal {
                assert_eq!(disk.bytes(), old);
                assert!(run(&ours, ALL_ROWS).is_err());
                continue;
            }
            assert_eq!(disk.bytes(), new);
            assert_eq!(run(&ours, ALL_ROWS).unwrap().len(), 2);
            ours.execute("INSERT INTO t VALUES (3)").unwrap();
            assert_eq!(run(&open(&disk), ALL_ROWS).unwrap().len(), 3);
        }
    }

    // The same without SQL. The old pages must not come back.
    let disk = TestDisk::with_database(old);
    let mut pager = Pager::new(Box::new(disk.clone())).unwrap();
    pager.begin();
    let page = pager.allocate_page().unwrap();
    pager.change_page(page).unwrap().fill(5);
    disk.write_before_exclusive_lock(FileName::Database, new.clone());
    assert!(pager.commit().is_err());
    assert!(!pager.in_transaction());
    pager.commit().unwrap();
    assert_eq!((disk.log_bytes().len(), disk.bytes()), (0, new));
}

/// A crash can leave a log that has only its header. The database still says "rollback journal",
/// and SQLite does not change that when it uses the log.
#[test]
fn a_log_that_is_already_there_needs_no_other_lock() {
    let theirs = TempDb::create("only_a_header", "CREATE TABLE t(a)");
    let (header, _) = WalHeader::new(PageSize::DEFAULT, [1; 8]).to_bytes();
    let unused = (theirs.read(), header.to_vec());
    fs::write(theirs.wal_path(), header).unwrap();
    let conn = theirs.connect();
    conn.execute_batch("CREATE TABLE changes_page_1(a)")
        .unwrap();
    let used = (theirs.read(), fs::read(theirs.wal_path()).unwrap());
    assert!(used.1.len() > HEADER_LEN);

    for (database, log) in [unused, used] {
        let disk = TestDisk::with_database(database);
        disk.set_log(log);
        let (mut writer, reader) = (open(&disk), open(&disk));
        let mut early = disk.open(FileName::Database).unwrap().unwrap();
        assert!(early.try_lock(Lock::Shared).unwrap());
        writer.execute("INSERT INTO t VALUES (1)").unwrap();
        let mut rows = reader.query(ALL_ROWS).unwrap();
        assert!(rows.next().unwrap().is_ok());
        writer.execute("INSERT INTO t VALUES (2)").unwrap();
        drop(rows);
        assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 2);
    }
}

/// SQLite can open the empty file before we have written the first page.
#[test]
fn a_new_database_does_not_replace_the_one_of_somebody_else() {
    let disk = TestDisk::default();
    let mut other = disk.create(FileName::Database).unwrap();
    assert!(other.try_lock(Lock::Shared).unwrap());
    let result = Pager::create(Box::new(disk.clone()), PageSize::DEFAULT).map(drop);
    assert!(matches!(result, Err(Error::Locked)), "{result:?}");
    assert_eq!(disk.bytes().len(), 0);

    other.unlock().unwrap();
    let theirs = TempDb::create("somebody_else", "CREATE TABLE t(a)").read();
    disk.write_before_exclusive_lock(FileName::Database, theirs.clone());
    let result = Pager::create(Box::new(disk.clone()), PageSize::DEFAULT).map(drop);
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    assert!(disk.bytes() == theirs);
}

/// The first read after a commit of somebody else has an error, and the next one works.
#[test]
fn a_read_error_does_not_hide_a_commit() {
    let start = TempDb::with_page_size("read_error", 512).read();
    let mut errors = 0;
    for reads in 0..12 {
        let disk = TestDisk::with_database(start.clone());
        let open = || Database::new(Pager::new(Box::new(disk.clone())).unwrap()).unwrap();
        let mut writer = open();
        writer.execute("CREATE TABLE t(a)").unwrap();
        let mut reader = open();
        assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 0);
        let long = format!("INSERT INTO t VALUES ('{}'), (2)", "x".repeat(3000));
        writer.execute(&long).unwrap();

        if reads % 2 == 0 {
            reader.execute("BEGIN").unwrap(); // this reads nothing yet
        }
        disk.fail_after_reads(Some(reads));
        match run(&reader, ALL_ROWS) {
            Ok(rows) => assert_eq!(rows.len(), 2, "{reads} reads"),
            Err(_) => errors += 1,
        }
        errors += usize::from(reader.execute("BEGIN IMMEDIATE").is_err());
        disk.fail_after_reads(None);
        if reads % 2 == 0 {
            reader.execute("ROLLBACK").unwrap();
        }
        assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 2, "{reads} reads");
        let _ = reader.execute("ROLLBACK");
        reader.execute("INSERT INTO t VALUES (3)").unwrap();
        assert_eq!(run(&writer, ALL_ROWS).unwrap().len(), 3, "{reads} reads");
    }
    assert!(errors > 5, "{errors}");
}

/// The log still has pages that the database does not need any more.
#[test]
fn a_checkpoint_can_make_the_database_smaller() {
    let theirs = TempDb::with_page_size("smaller", 512);
    let conn = theirs.connect();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; CREATE TABLE t(a); INSERT INTO t VALUES (zeroblob(9000)), (2);
         DELETE FROM t WHERE rowid = 1; VACUUM",
    )
    .unwrap();
    let disk = MemoryDisk::with_database(theirs.read());
    disk.write(FileName::Log, fs::read(theirs.wal_path()).unwrap());
    let mut db = open_disk(&disk);
    assert_eq!(
        run(&db, ALL_ROWS).unwrap(),
        sqlite_run(&conn, ALL_ROWS).unwrap()
    );
    assert!(db.checkpoint().unwrap());
    drop(conn); // SQLite does its own checkpoint
    assert_eq!(theirs.read().len(), 2 * 512);
    assert!(disk.read(FileName::Database) == theirs.read());
}

#[test]
fn a_read_error_undoes_only_its_own_statement() {
    let start = TempDb::with_page_size("read_error_undo", 512).read();
    let mut errors = 0;
    for reads in 0..30 {
        let disk = TestDisk::with_database(start.clone());
        let mut pager = Pager::new(Box::new(disk.clone())).unwrap();
        pager.set_cache_pages(1);
        let mut db = Database::new(pager).unwrap();
        db.execute("CREATE TABLE t(a); INSERT INTO t VALUES (hex(hex(hex(hex('long')))))")
            .unwrap();
        for _ in 0..3 {
            db.execute("INSERT INTO t SELECT a FROM t").unwrap();
        }
        db.execute("BEGIN; INSERT INTO t VALUES ('kept')").unwrap();

        disk.fail_after_reads(Some(reads));
        let result = db.execute("UPDATE t SET a = a || a");
        disk.fail_after_reads(None);
        errors += usize::from(result.is_err());
        db.execute("COMMIT").unwrap();
        let expected = if result.is_ok() { "keptkept" } else { "kept" };
        let rows = run(&db, ALL_ROWS).unwrap();
        assert_eq!(rows.len(), 9);
        assert_eq!(rows[8][1], Value::Text(expected.to_owned()), "{reads}");
    }
    assert!(errors > 5, "{errors}");
}

#[test]
fn a_checkpoint_empties_the_log() {
    let db = TempDb::with_page_size("checkpoint", 512);
    let log_size = || fs::metadata(db.wal_path()).unwrap().len();
    let mut ours = Database::open(db.path()).unwrap();
    ours.execute("CREATE TABLE t(a); INSERT INTO t VALUES (1)")
        .unwrap();
    assert!(log_size() > 0);
    let error = ours.execute("BEGIN").and_then(|_| ours.checkpoint());
    assert!(matches!(error, Err(Error::Invalid(_))), "{error:?}");
    ours.execute("COMMIT").unwrap();
    assert!(ours.checkpoint().unwrap());
    assert_eq!(log_size(), 0);
    assert!(ours.checkpoint().unwrap(), "there is nothing to do");

    // A large log starts a checkpoint on its own.
    let mut largest = 0;
    for i in 0..700 {
        ours.execute(&format!("INSERT INTO t VALUES ({i})"))
            .unwrap();
        largest = largest.max(log_size());
    }
    let frames = largest / (24 + 512);
    assert!((990..1010).contains(&frames), "{frames}");
    assert!(log_size() < largest);
    // Closing the database is a checkpoint too, but not if we have only read.
    let reader = Database::open(db.path()).unwrap();
    assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 701);
    drop(reader);
    assert!(log_size() > 0);
    // An open transaction is not in the way.
    ours.execute("BEGIN; DELETE FROM t").unwrap();
    drop(ours);
    assert_eq!(log_size(), 0);
    assert_eq!(sqlite_run(&db.connect(), ALL_ROWS).unwrap().len(), 701);
    assert!(!db.wal_path().exists(), "SQLite cleans up");
}

/// Our locks and those of SQLite exclude each other only on Windows. The `-shm` file helps
/// on all systems, because SQLite deletes it when it closes the database.
#[test]
fn we_do_not_write_while_sqlite_has_the_database_open() {
    let db = TempDb::create(
        "shared_with_sqlite",
        "PRAGMA journal_mode = WAL; CREATE TABLE t(a)",
    );
    let mut ours = Database::open(db.path()).unwrap();
    ours.execute("INSERT INTO t VALUES (1)").unwrap();

    let conn = db.connect();
    assert_eq!(sqlite_run(&conn, "SELECT a FROM t").unwrap().len(), 1);
    let error = ours.execute("INSERT INTO t VALUES (2)").unwrap_err();
    assert!(
        matches!(error, Error::Locked | Error::Unsupported(_)),
        "{error}"
    );
    conn.execute_batch("INSERT INTO t VALUES (3)").unwrap();
    assert_eq!(run(&ours, ALL_ROWS).unwrap().len(), 2);
    drop(conn); // this deletes the log and the locks

    assert_eq!(run(&ours, ALL_ROWS).unwrap().len(), 2);
    ours.execute("INSERT INTO t VALUES (4)").unwrap();
    assert_eq!(sqlite_run(&db.connect(), ALL_ROWS).unwrap().len(), 3);

    // After a crash of SQLite, its locks are gone, but the file is still there.
    let shm = db.path().with_extension("db-shm");
    fs::write(&shm, vec![0; 32768]).unwrap();
    let error = ours.execute("INSERT INTO t VALUES (5)").unwrap_err();
    assert!(
        error.to_string().contains("after a crash of SQLite"),
        "{error}"
    );
    drop(sqlite_run(&db.connect(), ALL_ROWS).unwrap());
    ours.execute("INSERT INTO t VALUES (5)").unwrap();
}

#[test]
fn a_new_database_is_complete_or_no_database() {
    for page_size in [512, 4096] {
        let disk = TestDisk::default();
        let size = PageSize::new(page_size).unwrap();
        let mut db = Database::new(Pager::create(Box::new(disk.clone()), size).unwrap()).unwrap();
        let operations = disk.operations();
        assert_eq!(disk.bytes()[18..20], [2, 2]); // SQLite then looks for the log
        // The first transaction is like any other one.
        db.execute("CREATE TABLE t(a)").unwrap();
        assert!(disk.log_bytes().len() > 32);
        assert_eq!(disk.bytes().len(), page_size as usize);

        let mut rng = Rng(1);
        for count in 0..=operations.len() {
            for _ in 0..50 {
                let crashed = crash(&[], &operations[..count], Unsynced::Some, &mut rng);
                let result = open_copy(&crashed).and_then(|mut db| {
                    db.execute("CREATE TABLE t(a); INSERT INTO t VALUES (1)")?;
                    assert_eq!(run(&db, ALL_ROWS).unwrap().len(), 1);
                    Ok(())
                });
                assert!(result.is_ok() || count < operations.len(), "{result:?}");
            }
        }
    }
}

/// A program stops after it has written its frames, but before it has waited for the disk. The
/// next one sees a complete transaction, although it can still get lost.
#[test]
fn a_checkpoint_waits_until_the_log_is_safe() {
    let start = TempDb::with_page_size("unsafe_log", 512).read();
    let disk = TestDisk::with_database(start.clone());
    let mut db = open(&disk);
    db.execute("CREATE TABLE t(a); INSERT INTO t VALUES (hex(hex(hex('text')))), (2)")
        .unwrap();
    db.execute("INSERT INTO t SELECT a || a || a FROM t")
        .unwrap();
    assert!(db.checkpoint().unwrap());
    db.execute("INSERT INTO t VALUES (3)").unwrap();
    let before = run(&db, ALL_ROWS).unwrap();
    let sql = "INSERT INTO t SELECT a || a FROM t";
    let writes = {
        // The same change on a copy shows how many operations it needs.
        let copy = TestDisk::with_database(disk.saved_bytes());
        let mut db = open(&copy);
        db.execute("INSERT INTO t VALUES (3)").unwrap();
        let start = copy.operations().len();
        db.execute(sql).unwrap();
        copy.operations().len() - start
    };
    disk.fail_after(Some(writes - 1)); // everything except the last sync
    db.execute(sql).unwrap_err();
    drop(db);
    disk.fail_after(None);

    let first = disk.operations().len();
    let mut db = open(&disk);
    let after = run(&db, ALL_ROWS).unwrap();
    assert_eq!(after.len(), 2 * before.len());
    assert!(db.checkpoint().unwrap());
    let operations = disk.operations();
    let mut rng = Rng(5);
    for count in first..=operations.len() {
        for _ in 0..40 {
            let crashed = crash(&start, &operations[..count], Unsynced::Some, &mut rng);
            let rows = open_copy(&crashed).and_then(|db| {
                run(&db, ALL_ROWS).map_err(|error| Error::Invalid(error.to_string()))
            });
            let rows = rows.unwrap_or_else(|error| panic!("after {count} operations: {error}"));
            assert!(rows == before || rows == after, "after {count}: {rows:?}");
        }
    }
}

/// A reader may already use the frames of a commit when its last sync fails.
#[test]
fn a_failed_commit_does_not_disturb_readers() {
    let disk = TestDisk::with_database(TempDb::with_page_size("failed_with_reader", 512).read());
    let mut writer = open(&disk);
    writer
        .execute("CREATE TABLE t(a); INSERT INTO t VALUES (1), (2)")
        .unwrap();
    let reader = open(&disk);
    let mut rows = reader.query(ALL_ROWS).unwrap();
    assert!(rows.next().unwrap().is_ok());

    disk.fail_after(Some(2)); // two frames, but no sync
    disk.recover_after_error(true);
    let log = disk.log_bytes().len();
    writer.execute("INSERT INTO t VALUES (3)").unwrap_err();
    // The frames must stay, because nobody knows who has read them.
    assert_eq!(disk.log_bytes().len(), log + 2 * (24 + 512));
    let error = writer.execute("INSERT INTO t VALUES (4)").unwrap_err();
    assert!(error.to_string().contains("opened again"), "{error}");
    assert!(rows.next().unwrap().is_ok());
    assert!(rows.next().is_none());
    drop(rows);
    drop(writer);

    let mut writer = open(&disk);
    writer.execute("INSERT INTO t VALUES (5)").unwrap();
    assert_eq!(run(&reader, ALL_ROWS).unwrap().len(), 4);
}

#[test]
fn a_lock_does_not_stay_after_an_error() {
    let disk = TestDisk::with_database(TempDb::with_page_size("failed_unlock", 512).read());
    let mut first = open(&disk);
    first.execute("CREATE TABLE t(a)").unwrap();
    let second = open(&disk);
    disk.fail_to_unlock(true);
    assert_eq!(run(&second, ALL_ROWS).unwrap().len(), 0);
    assert_eq!(run(&second, ALL_ROWS).unwrap().len(), 0);
    first.execute("INSERT INTO t VALUES (1)").unwrap();
    disk.fail_to_unlock(false);
    assert!(first.checkpoint().unwrap());
    assert_eq!(run(&second, ALL_ROWS).unwrap().len(), 1);

    // Without a new file, we do not know which locks we have.
    let mut rows = second.query(ALL_ROWS).unwrap();
    assert!(rows.next().unwrap().is_ok());
    disk.fail_to_unlock(true);
    disk.fail_to_open(true);
    drop(rows);
    disk.fail_to_unlock(false);
    disk.fail_to_open(false);
    let error = run(&second, ALL_ROWS).unwrap_err();
    assert!(error.to_string().contains("opened again"), "{error}");
}

/// Windows reports an error if we give back a lock that we do not have.
#[test]
fn a_connection_without_a_lock_does_not_give_it_back() {
    let disk = TestDisk::with_database(TempDb::with_page_size("no_lock", 512).read());
    let [mut first, mut second] = [(); 2].map(|()| Pager::new(Box::new(disk.clone())).unwrap());
    first.begin_write().unwrap();
    disk.fail_to_unlock(true);
    disk.fail_to_open(true);
    let error = second.begin_write().unwrap_err();
    assert!(matches!(error, Error::Locked), "{error}");
    disk.fail_to_unlock(false);
    disk.fail_to_open(false);
    first.rollback();
    second.begin_write().unwrap();
}

#[test]
fn a_transaction_keeps_its_locks_after_a_failed_commit() {
    let disk = TestDisk::with_database(TempDb::with_page_size("failed_locks", 512).read());
    let mut pager = Pager::new(Box::new(disk.clone())).unwrap();
    pager.change_page(number(1)).unwrap()[511] = 7;
    disk.fail_after(Some(0));
    disk.recover_after_error(true);
    pager.commit().unwrap_err();
    for name in [FileName::Database, FileName::Lock] {
        let mut file = disk.create(name).unwrap();
        assert!(!file.try_lock(Lock::Exclusive).unwrap(), "{name:?}");
    }
    pager.commit().unwrap();
    assert_eq!(disk.saved_bytes()[511], 7);
}

/// A statement is compiled before it has the lock, so the tables can change in between.
#[test]
fn a_statement_notices_a_table_that_somebody_has_just_created() {
    let disk = TestDisk::with_database(TempDb::with_page_size("new_table", 512).read());
    let mut db = open(&disk);
    disk.run_before_next_lock("CREATE TABLE t(a)");
    let error = db.execute("CREATE TABLE t(b)").unwrap_err();
    assert_eq!(error.to_string(), "table t already exists");
    // The error gives back the lock.
    open(&disk).execute("INSERT INTO t VALUES (1)").unwrap();

    disk.run_before_next_lock("CREATE TABLE u(a)");
    db.execute("BEGIN; CREATE TABLE u(b)").unwrap_err();
    db.execute("INSERT INTO u(a) VALUES (2); COMMIT").unwrap();
    assert_eq!(run(&db, "SELECT a FROM u").unwrap().len(), 1);

    disk.run_before_next_lock("CREATE TABLE v(a)");
    db.execute("INSERT INTO t VALUES (3)").unwrap();
    assert_eq!(run(&open(&disk), ALL_ROWS).unwrap().len(), 2);
    assert_eq!(run(&db, "SELECT a FROM v").unwrap().len(), 0);
}

#[test]
fn a_reader_waits_for_a_checkpoint() {
    let db = TempDb::create(
        "reader_waits",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1)",
    );
    let file = fs::File::open(db.path()).unwrap();
    file.try_lock().unwrap(); // like a checkpoint of another program
    let waiting = thread::spawn(move || {
        thread::sleep(Duration::from_millis(200));
        file.unlock().unwrap();
    });
    let ours = Database::open(db.path()).unwrap();
    assert_eq!(run(&ours, ALL_ROWS).unwrap().len(), 1);
    waiting.join().unwrap();
}
