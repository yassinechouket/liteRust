//! Many transactions that write at the same time.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::mem;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::thread;

use literust::io::{Disk, FileName, Lock, MemoryDisk};
use literust::pager::Pager;
use literust::{Database, Error, Value, VersionStore};
use rusqlite::{Connection, ErrorCode};

use crate::support::{Rng, TempDb, TestDisk, assert_healthy, our_rows, sqlite_rows};
use crate::transaction::{Unsynced, apply};

fn shared(db: &TempDb, store: &Arc<VersionStore>) -> Database {
    Database::open_shared(db.path(), store).unwrap()
}

/// Opens two connections to one new store.
fn two(db: &TempDb) -> (Database, Database) {
    let store = Arc::new(VersionStore::default());
    (shared(db, &store), shared(db, &store))
}

fn rows(db: &Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql).unwrap().collect::<Result<_, _>>().unwrap()
}

/// Returns the first column of all rows as one text, because that is short to compare.
fn list(db: &Database, sql: &str) -> String {
    let rows = rows(db, sql).into_iter();
    let values = rows.map(|row| match &row[0] {
        Value::Text(text) => text.clone(),
        value => value.to_string(),
    });
    values.collect::<Vec<_>>().join(" ")
}

const ACCOUNTS: &str = "
    CREATE TABLE accounts(id INTEGER PRIMARY KEY, name TEXT UNIQUE, money INT);
    CREATE INDEX by_money ON accounts(money);
    INSERT INTO accounts VALUES (1, 'Ada', 100), (2, 'Linus', 20), (3, 'Grace', 50);
";

/// The first goal of step 12.
#[test]
fn transactions_that_change_different_rows_both_commit() {
    let file = TempDb::create("mvcc_different", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    for db in [&mut a, &mut b] {
        db.execute("BEGIN CONCURRENT").unwrap();
    }
    a.execute("UPDATE accounts SET money = 1 WHERE id = 1")
        .unwrap();
    b.execute("UPDATE accounts SET money = 2 WHERE id = 2")
        .unwrap();
    a.execute("DELETE FROM accounts WHERE id = 3").unwrap();
    b.execute("INSERT INTO accounts VALUES (4, 'Ken', 4)")
        .unwrap();
    a.execute("COMMIT").unwrap();
    b.execute("COMMIT").unwrap();

    let sql = "SELECT id || name || money FROM accounts";
    for db in [&a, &b] {
        assert_eq!(list(db, sql), "1Ada1 2Linus2 4Ken4");
        assert_eq!(list(db, "SELECT id FROM accounts ORDER BY money"), "1 2 4");
    }
    drop((a, b));
    assert_healthy(&file);
    assert_eq!(our_rows(&file, "accounts").unwrap().len(), 3);
    let theirs = sqlite_rows(&file.connect(), "SELECT id, money FROM accounts", []);
    let expected = [(1, 1), (2, 2), (4, 4)].map(|(id, money)| (id, vec![Value::Integer(money)]));
    assert_eq!(theirs, expected);
}

/// The second goal of step 12.
#[test]
fn of_two_transactions_that_change_the_same_row_only_one_commits() {
    let file = TempDb::create("mvcc_same", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    let changes = [
        [
            "UPDATE accounts SET money = 1 WHERE id = 1",
            "UPDATE accounts SET money = 2 WHERE id = 1",
        ],
        [
            "DELETE FROM accounts WHERE id = 1",
            "UPDATE accounts SET money = 2 WHERE id = 1",
        ],
        [
            "INSERT INTO accounts VALUES (1, 'Eve', 5)",
            "INSERT INTO accounts VALUES (1, 'Bob', 6)",
        ],
        [
            "DELETE FROM accounts WHERE id = 1",
            "DELETE FROM accounts WHERE id = 1",
        ],
    ];
    for [first, second] in changes {
        for db in [&mut a, &mut b] {
            db.execute("BEGIN CONCURRENT").unwrap();
        }
        a.execute(first).unwrap();
        b.execute(second).unwrap();
        a.execute("COMMIT").unwrap();
        assert!(
            matches!(b.execute("COMMIT"), Err(Error::Conflict)),
            "{second}"
        );
        // The transaction is over, and nothing of it is left.
        assert!(matches!(b.execute("ROLLBACK"), Err(Error::Invalid(_))));
        let sql = "SELECT id || name || money FROM accounts";
        assert_eq!(list(&a, sql), list(&b, sql));
    }
    assert_eq!(
        list(&a, "SELECT name FROM accounts ORDER BY id"),
        "Linus Grace"
    );
    drop((a, b));
    assert_healthy(&file);
}

#[test]
fn a_transaction_sees_its_own_changes_and_its_snapshot() {
    let file = TempDb::create("mvcc_snapshot", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    a.execute("BEGIN CONCURRENT; UPDATE accounts SET money = 7 WHERE id = 2")
        .unwrap();
    b.execute("UPDATE accounts SET money = 0 WHERE id = 1")
        .unwrap();
    b.execute("DELETE FROM accounts WHERE id = 3").unwrap();
    b.execute("INSERT INTO accounts VALUES (0, 'Zoe', 60), (9, 'Bob', 60)")
        .unwrap();

    let all = "SELECT money FROM accounts ORDER BY id";
    let sorted = "SELECT money FROM accounts ORDER BY money";
    let some = "SELECT money FROM accounts WHERE money > 10";
    assert_eq!(list(&a, all), "100 7 50");
    assert_eq!(list(&a, sorted), "7 50 100");
    assert_eq!(list(&a, some), "50 100");
    assert_eq!(list(&b, all), "60 0 20 60");
    assert_eq!(list(&b, sorted), "0 20 60 60");
    assert_eq!(list(&b, some), "20 60 60");

    // Even when the changes move into the B-trees, the snapshot stays the same.
    let in_use = b.checkpoint().unwrap();
    assert!(!in_use, "a transaction still reads the old pages");
    assert_eq!(list(&a, all), "100 7 50");
    assert_eq!(list(&a, some), "50 100");
    a.execute("COMMIT").unwrap();
    for db in [&a, &b] {
        assert_eq!(list(db, all), "60 0 7 60");
        assert_eq!(list(db, sorted), "0 7 60 60");
    }
    assert!(b.checkpoint().unwrap());
    assert_eq!(list(&a, all), "60 0 7 60");
    drop((a, b));
    assert_healthy(&file);
}

/// Snapshot isolation has one famous gap. Turso and `PostgreSQL` have it too.
#[test]
fn two_transactions_can_break_a_rule_that_each_of_them_keeps() {
    let file = TempDb::create("mvcc_skew", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    // The rule: Ada and Linus must have at least 100 together.
    for (db, id) in [(&mut a, 1), (&mut b, 2)] {
        db.execute("BEGIN CONCURRENT").unwrap();
        let sum = list(db, "SELECT sum(money) FROM accounts WHERE id < 3");
        assert_eq!(sum, "120", "so there are 20 to spend");
        let sql = format!("UPDATE accounts SET money = money - 20 WHERE id = {id}");
        db.execute(&sql).unwrap();
    }
    a.execute("COMMIT").unwrap();
    b.execute("COMMIT").unwrap();
    assert_eq!(
        list(&a, "SELECT sum(money) FROM accounts WHERE id < 3"),
        "80"
    );
}

#[test]
fn a_running_query_does_not_see_later_commits() {
    let file = TempDb::create("mvcc_running", ACCOUNTS);
    let (a, mut b) = two(&file);
    b.execute("INSERT INTO accounts VALUES (5, 'Bob', 5), (7, 'Eve', 7)")
        .unwrap();
    let mut running = a.query("SELECT id FROM accounts ORDER BY id").unwrap();
    let mut seen = vec![running.next().unwrap().unwrap()[0].clone()];
    b.execute("DELETE FROM accounts WHERE id = 5").unwrap();
    b.execute("INSERT INTO accounts VALUES (6, 'Zoe', 6)")
        .unwrap();
    b.execute("BEGIN; CREATE TABLE other(a); DELETE FROM accounts WHERE id = 2; COMMIT")
        .unwrap();
    // A second query of the same connection sees the same rows as the first one.
    assert_eq!(list(&a, "SELECT sum(id) FROM accounts"), "18");
    assert!(matches!(
        a.query("SELECT * FROM other"),
        Err(Error::NoSuchTable(_))
    ));
    seen.extend(running.map(|row| row.unwrap()[0].clone()));
    assert_eq!(seen, [1, 2, 3, 5, 7].map(Value::Integer));
    assert_eq!(list(&a, "SELECT id FROM accounts ORDER BY id"), "1 3 6 7");
}

#[test]
fn new_rows_get_different_rowids() {
    let file = TempDb::create("mvcc_rowids", "CREATE TABLE t(a); CREATE TABLE full(a)");
    let (mut a, mut b) = two(&file);
    for (db, value) in [(&mut a, 1), (&mut b, 2)] {
        let insert = format!("INSERT INTO t VALUES ({value})");
        db.execute(&format!("BEGIN CONCURRENT; {insert}; {insert}"))
            .unwrap();
    }
    b.execute("COMMIT").unwrap();
    a.execute("COMMIT").unwrap();
    assert_eq!(
        list(&a, "SELECT rowid || ':' || a FROM t"),
        "1:1 2:1 3:2 4:2"
    );

    // The numbers of a transaction that never commits stay unused.
    a.execute("BEGIN CONCURRENT; INSERT INTO t VALUES (3); ROLLBACK")
        .unwrap();
    a.execute("INSERT INTO t VALUES (4)").unwrap();
    assert_eq!(list(&a, "SELECT max(rowid) FROM t"), "6");

    // A number that somebody has chosen also counts, before and after the commit.
    a.execute("BEGIN CONCURRENT; INSERT INTO t(rowid, a) VALUES (10, 5); INSERT INTO t VALUES (6)")
        .unwrap();
    assert_eq!(list(&a, "SELECT max(rowid) FROM t"), "11");
    a.execute("COMMIT; INSERT INTO t(rowid, a) VALUES (12, 7)")
        .unwrap();
    b.execute("INSERT INTO t VALUES (8)").unwrap();
    assert_eq!(
        list(&b, "SELECT rowid || ':' || a FROM t WHERE a > 6"),
        "12:7 13:8"
    );

    // After the largest number, both engines look for a free one at random places.
    a.execute(&format!(
        "INSERT INTO full(rowid, a) VALUES ({}, 0)",
        i64::MAX
    ))
    .unwrap();
    for db in [&mut a, &mut b] {
        db.execute("BEGIN CONCURRENT; INSERT INTO full VALUES (1)")
            .unwrap();
    }
    a.execute("COMMIT").unwrap();
    b.execute("COMMIT").unwrap();
    assert_eq!(list(&a, "SELECT count(*) FROM full WHERE rowid > 0"), "3");
}

/// The two new rows have different rowids, so only the index shows the problem.
#[test]
fn a_unique_index_has_no_doubles_from_two_transactions() {
    let file = TempDb::create("mvcc_unique", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    let cases = [
        (
            "INSERT INTO accounts VALUES (8, 'Bob', 0)",
            "INSERT INTO accounts VALUES (9, 'Bob', 0)",
        ),
        (
            "UPDATE accounts SET name = 'Eve' WHERE id = 1",
            "UPDATE accounts SET name = 'Eve' WHERE id = 2",
        ),
        (
            "INSERT OR REPLACE INTO accounts VALUES (18, 'Zoe', 0)",
            "INSERT OR IGNORE INTO accounts VALUES (19, 'Zoe', 0)",
        ),
    ];
    for (first, second) in cases {
        for (db, sql) in [(&mut a, first), (&mut b, second)] {
            db.execute(&format!("BEGIN CONCURRENT; {sql}")).unwrap();
        }
        a.execute("COMMIT").unwrap();
        assert!(
            matches!(b.execute("COMMIT"), Err(Error::Conflict)),
            "{second}"
        );
    }
    // NULL is not equal to NULL, and a name that is free again is no conflict.
    a.execute("BEGIN CONCURRENT; INSERT INTO accounts VALUES (20, NULL, 0)")
        .unwrap();
    b.execute("BEGIN CONCURRENT; INSERT INTO accounts VALUES (21, NULL, 0), (22, 'Ken', 0)")
        .unwrap();
    a.execute("INSERT INTO accounts VALUES (23, 'Ken', 0); DELETE FROM accounts WHERE id = 23")
        .unwrap();
    a.execute("COMMIT").unwrap();
    b.execute("COMMIT").unwrap();
    // A name can move from one row to another one in one transaction.
    a.execute("DELETE FROM accounts WHERE id = 22; INSERT INTO accounts VALUES (24, 'Ken', 0)")
        .unwrap();
    // An older version of a name does not count.
    a.execute("BEGIN CONCURRENT").unwrap();
    let result = a.execute("INSERT INTO accounts VALUES (25, 'Ken', 0)");
    assert!(matches!(result, Err(Error::Constraint(_))));
    a.execute("COMMIT").unwrap();
    drop((a, b));
    assert_healthy(&file);
}

#[test]
fn an_error_undoes_only_its_statement() {
    let file = TempDb::create("mvcc_undo", ACCOUNTS);
    let (mut a, b) = two(&file);
    let ids = "SELECT id FROM accounts ORDER BY id";
    a.execute("BEGIN CONCURRENT; INSERT INTO accounts VALUES (4, 'Ken', 4)")
        .unwrap();
    let sql = "INSERT INTO accounts VALUES (5, 'Eve', 5), (6, 'Ken', 6)";
    assert!(matches!(a.execute(sql), Err(Error::Constraint(_))));
    assert_eq!(list(&a, ids), "1 2 3 4");
    let sql = "INSERT OR FAIL INTO accounts VALUES (5, 'Eve', 5), (6, 'Ken', 6), (7, 'Bob', 7)";
    assert!(matches!(a.execute(sql), Err(Error::Constraint(_))));
    assert_eq!(list(&a, ids), "1 2 3 4 5");
    let sql = "UPDATE accounts SET id = id + 1, money = 9 WHERE name <> 'Zoe'";
    assert!(matches!(a.execute(sql), Err(Error::Constraint(_))));
    assert_eq!(
        list(&a, "SELECT count(*) FROM accounts WHERE money = 9"),
        "0"
    );
    a.execute("COMMIT").unwrap();
    assert_eq!(list(&b, ids), "1 2 3 4 5");
    // Row 3 moves to 2 and row 2 to 1, so number 2 changes twice. Row 5 then wants to be 1 too.
    a.execute("BEGIN CONCURRENT; DELETE FROM accounts WHERE id IN (1, 4)")
        .unwrap();
    let sql = "UPDATE accounts SET id = id - 1 - (id = 5) * 3";
    assert!(matches!(a.execute(sql), Err(Error::Constraint(_))));
    assert_eq!(list(&a, ids), "2 3 5");
    a.execute("ROLLBACK").unwrap();

    // Without BEGIN, the rows before the error also stay after OR FAIL.
    let sql = "INSERT OR FAIL INTO accounts VALUES (6, 'Bob', 6), (7, 'Bob', 7)";
    assert!(matches!(a.execute(sql), Err(Error::Constraint(_))));
    assert_eq!(list(&b, ids), "1 2 3 4 5 6");
    a.execute("BEGIN CONCURRENT; DELETE FROM accounts").unwrap();
    let sql = "INSERT OR ROLLBACK INTO accounts VALUES (6, 'Bob', 6), (7, 'Bob', 7)";
    assert!(matches!(a.execute(sql), Err(Error::Constraint(_))));
    assert!(
        matches!(a.execute("COMMIT"), Err(Error::Invalid(_))),
        "it is over"
    );
    assert_eq!(list(&a, ids), "1 2 3 4 5 6");
}

#[test]
fn an_exclusive_transaction_lets_others_read_but_not_commit() {
    let file = TempDb::create("mvcc_exclusive", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    let count = "SELECT count(*) FROM accounts";
    for begin in ["BEGIN", "BEGIN IMMEDIATE", "BEGIN EXCLUSIVE"] {
        b.execute("BEGIN CONCURRENT; INSERT INTO accounts VALUES (4, 'Ken', 4)")
            .unwrap();
        a.execute(begin).unwrap();
        a.execute("INSERT INTO accounts VALUES (5, 'Eve', 5)")
            .unwrap();
        assert_eq!(list(&a, count), "4");
        // The same COMMIT can work later, as with one writer at a time.
        assert!(matches!(b.execute("COMMIT"), Err(Error::Locked)));
        assert_eq!(list(&b, count), "4");
        assert_eq!(list(&b, "SELECT name FROM accounts WHERE id > 3"), "Ken");
        a.execute("ROLLBACK").unwrap();
        b.execute("COMMIT").unwrap();
        assert_eq!(list(&a, count), "4");
        a.execute("DELETE FROM accounts WHERE id = 4").unwrap();
    }

    a.execute("BEGIN").unwrap();
    for sql in [
        "BEGIN",
        "CREATE TABLE t(a)",
        "INSERT INTO accounts VALUES (4, 'Ken', 4)",
    ] {
        assert!(matches!(b.execute(sql), Err(Error::Locked)), "{sql}");
        assert!(
            matches!(b.execute("COMMIT"), Err(Error::Invalid(_))),
            "it is over"
        );
    }
    assert!(!b.checkpoint().unwrap());
    assert_eq!(list(&b, count), "3");
    a.execute("COMMIT").unwrap();
    // The connection can go away in the middle.
    a.execute("BEGIN; DELETE FROM accounts").unwrap();
    drop(a);
    b.execute("DELETE FROM accounts WHERE id = 1").unwrap();
    assert_eq!(list(&b, count), "2");
}

#[test]
fn a_new_table_ends_older_writers_but_not_older_readers() {
    let file = TempDb::create("mvcc_schema", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    a.execute("UPDATE accounts SET money = 30 WHERE id = 3")
        .unwrap();
    b.execute("BEGIN CONCURRENT").unwrap();
    assert_eq!(list(&b, "SELECT money FROM accounts WHERE id = 3"), "30");
    a.execute("CREATE TABLE t(a); INSERT INTO t VALUES (1); CREATE UNIQUE INDEX i ON t(a)")
        .unwrap();
    a.execute("UPDATE accounts SET money = 31 WHERE id = 3")
        .unwrap();
    assert!(matches!(
        b.query("SELECT * FROM t"),
        Err(Error::NoSuchTable(_))
    ));
    assert_eq!(list(&b, "SELECT money FROM accounts WHERE id = 3"), "30");
    b.execute("COMMIT").unwrap();
    assert_eq!(list(&b, "SELECT a FROM t"), "1");

    b.execute("BEGIN CONCURRENT; UPDATE accounts SET money = 0 WHERE id = 1")
        .unwrap();
    a.execute("DROP INDEX i").unwrap();
    assert!(matches!(b.execute("COMMIT"), Err(Error::Conflict)));
    // A BEGIN that changes nothing does not disturb others.
    b.execute("BEGIN CONCURRENT; UPDATE accounts SET money = 0 WHERE id = 1")
        .unwrap();
    a.execute("BEGIN; SELECT * FROM accounts; COMMIT").unwrap();
    b.execute("COMMIT").unwrap();

    b.execute("BEGIN CONCURRENT").unwrap();
    for sql in ["CREATE TABLE u(a)", "DROP INDEX by_money", "ANALYZE"] {
        assert!(
            matches!(b.execute(sql), Err(Error::Unsupported(_))),
            "{sql}"
        );
    }
    for sql in ["BEGIN CONCURRENT", "BEGIN IMMEDIATE", "BEGIN"] {
        assert!(matches!(b.execute(sql), Err(Error::Invalid(_))), "{sql}");
    }
    assert!(matches!(b.checkpoint(), Err(Error::Invalid(_))));
    drop(b);
    a.execute("ANALYZE").unwrap();
    for error in [a.table("t").err(), a.index("by_money").err()] {
        assert!(matches!(error, Some(Error::Unsupported(_))));
    }
    drop(a);
    assert_healthy(&file);
}

#[test]
fn concurrent_transactions_need_the_right_store() {
    let file = TempDb::create("mvcc_store", ACCOUNTS);
    let other = TempDb::create("mvcc_other_store", ACCOUNTS);
    let mut alone = Database::open(file.path()).unwrap();
    assert!(matches!(
        alone.execute("BEGIN CONCURRENT"),
        Err(Error::Invalid(_))
    ));
    alone.execute("BEGIN IMMEDIATE").unwrap();
    let store = Arc::new(VersionStore::default());
    let open = |file: &TempDb, store| Database::open_shared(file.path(), store);
    assert!(
        matches!(open(&file, &store), Err(Error::Locked)),
        "somebody else writes"
    );
    alone.execute("COMMIT").unwrap();

    let a = open(&file, &store).unwrap();
    assert!(matches!(open(&other, &store), Err(Error::Invalid(_))));
    let second = Arc::new(VersionStore::default());
    assert!(matches!(open(&file, &second), Err(Error::Locked)));
    // A connection from before the store cannot see its rows, so it must not show old ones.
    assert!(matches!(alone.query("SELECT 1"), Err(Error::Locked)));
    assert!(matches!(
        alone.execute("DELETE FROM accounts"),
        Err(Error::Locked)
    ));
    assert!(matches!(Database::open(file.path()), Err(Error::Locked)));
    drop(a);
    assert_eq!(alone.execute("DELETE FROM accounts").unwrap(), 3);
    // The same store can now have another database.
    assert_eq!(
        list(
            &open(&other, &store).unwrap(),
            "SELECT count(*) FROM accounts"
        ),
        "3"
    );
}

fn log_path(file: &TempDb) -> PathBuf {
    file.path().with_extension("db-log")
}

#[test]
fn a_file_of_another_program_stays_as_it_is() {
    let file = TempDb::create("mvcc_foreign", ACCOUNTS);
    let store = Arc::new(VersionStore::default());
    for text in ["12:00 server started", "12"] {
        fs::write(log_path(&file), text).unwrap();
        let result = Database::open_shared(file.path(), &store);
        assert!(matches!(result, Err(Error::Unsupported(_))), "{text}");
        assert_eq!(fs::read_to_string(log_path(&file)).unwrap(), text);
        assert_eq!(our_rows(&file, "accounts").unwrap().len(), 3);
    }
}

/// SQLite does not know the log of rows, so it must not show old ones.
#[test]
fn sqlite_reads_the_file_only_after_the_last_connection_is_closed() {
    let file = TempDb::create("mvcc_sqlite", ACCOUNTS);
    let (mut a, b) = two(&file);
    a.execute("UPDATE accounts SET money = 1 WHERE id = 1")
        .unwrap();
    drop(b);
    let count = |path: PathBuf| -> rusqlite::Result<i64> {
        let conn = Connection::open(path)?;
        conn.query_row("SELECT sum(money) FROM accounts", [], |row| row.get(0))
    };
    // The locks of the operating system must not be the reason, so we use a copy.
    let copy = TempDb::new("mvcc_sqlite_copy");
    fs::copy(file.path(), copy.path()).unwrap();
    fs::copy(file.wal_path(), copy.wal_path()).unwrap();
    fs::copy(log_path(&file), log_path(&copy)).unwrap();
    let error = count(copy.path().to_owned()).unwrap_err();
    assert_eq!(error.sqlite_error_code(), Some(ErrorCode::NotADatabase));
    // When it closed the file, it still moved the pages of the `-wal` file into the database.
    assert!(!copy.wal_path().exists());

    // liteRust finds the log of rows, and repairs the copy as after a crash.
    assert_eq!(
        our_rows(&copy, "accounts").unwrap()[0].1[2],
        Value::Integer(1)
    );
    assert_eq!(count(copy.path().to_owned()).unwrap(), 71);
    drop(a);
    assert_eq!(count(file.path().to_owned()).unwrap(), 71);
    assert_eq!(fs::read(log_path(&file)).unwrap(), b"");
}

/// One half of the entries is in the B-tree of the index, and the other half in the store. A
/// search must find both, in the order of SQLite.
#[test]
fn an_index_has_one_order_in_the_tree_and_in_the_store() {
    const VALUES: [&str; 9] = [
        "NULL", "-1", "1.5", "2", "'a'", "'B'", "'b'", "'ab'", "x'00'",
    ];
    for order in ["", "DESC"] {
        let theirs = Connection::open_in_memory().unwrap();
        let schema = format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b COLLATE NOCASE);
             CREATE INDEX i ON t(a {order}, b)"
        );
        theirs.execute_batch(&schema).unwrap();
        let file = TempDb::create(&format!("mvcc_order{order}"), &schema);
        let (mut a, b) = two(&file);
        for is_in_store in [false, true] {
            let mut rows = Vec::new();
            for (i, left) in VALUES.iter().enumerate() {
                for (j, right) in VALUES.iter().enumerate() {
                    if (i + j) % 2 == usize::from(is_in_store) {
                        rows.push(format!("({}, {left}, {right})", i * VALUES.len() + j));
                    }
                }
            }
            let sql = format!("INSERT INTO t VALUES {}", rows.join(", "));
            a.execute(&sql).unwrap();
            theirs.execute_batch(&sql).unwrap();
            if !is_in_store {
                a.checkpoint().unwrap();
            }
        }
        let mut count = 0;
        for value in &VALUES[1..] {
            for condition in [
                "a = ",
                "a > ",
                "a >= ",
                "a < ",
                "a <= ",
                "a = 2 AND b > ",
                "a = 'a' AND b = ",
            ] {
                let sql =
                    format!("SELECT id FROM t WHERE {condition}{value} ORDER BY a {order}, b, id");
                let found: Vec<i64> = theirs
                    .prepare(&sql)
                    .unwrap()
                    .query_map([], |row| row.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let expected: Vec<String> = found.iter().map(i64::to_string).collect();
                assert_eq!(list(&b, &sql), expected.join(" "), "{sql}");
                count += found.len();
                let plan = rows(&b, &format!("EXPLAIN QUERY PLAN {sql}"));
                assert!(format!("{plan:?}").contains("INDEX i (a"), "{plan:?}");
            }
        }
        assert!(count > 1000, "{count}");
    }
}

/// Eight threads move money at the same time. No money may appear or disappear.
#[test]
fn threads_do_not_lose_updates() {
    const THREADS: usize = 8;
    const TRANSFERS: usize = 60;
    let accounts: Vec<String> = (1..=20).map(|id| format!("({id}, 'n{id}', 100)")).collect();
    let file = TempDb::create(
        "mvcc_threads",
        &format!(
            "CREATE TABLE accounts(id INTEGER PRIMARY KEY, name TEXT UNIQUE, money INT);
             CREATE INDEX by_money ON accounts(money);
             CREATE TABLE transfers(thread INT, amount INT);
             CREATE TABLE counter(n INT);
             INSERT INTO counter VALUES (0);
             INSERT INTO accounts VALUES {}",
            accounts.join(", ")
        ),
    );
    let store = Arc::new(VersionStore::default());
    let conflicts: usize = thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS)
            .map(|thread| {
                let (file, store) = (&file, &store);
                scope.spawn(move || transfer(file, store, thread, TRANSFERS))
            })
            .collect();
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .sum()
    });
    assert!(
        conflicts > 0,
        "8 threads and 20 accounts must have conflicts"
    );
    let db = Database::open(file.path()).unwrap();
    let transfers = (THREADS * TRANSFERS).to_string();
    assert_eq!(list(&db, "SELECT sum(money) FROM accounts"), "2000");
    assert_eq!(list(&db, "SELECT count(*) FROM transfers"), transfers);
    assert_eq!(list(&db, "SELECT n FROM counter"), transfers);
    drop(db);
    assert_healthy(&file);
}

#[test]
fn a_panic_in_one_thread_does_not_stop_the_others() {
    let file = TempDb::create("mvcc_panic", ACCOUNTS);
    let store = Arc::new(VersionStore::default());
    let mut db = shared(&file, &store);
    for begin in ["BEGIN CONCURRENT", "BEGIN IMMEDIATE"] {
        let result = thread::scope(|scope| {
            let work = || {
                let mut db = shared(&file, &store);
                db.execute(begin).unwrap();
                db.execute("UPDATE accounts SET money = 0").unwrap();
                panic!("this test wants a panic");
            };
            scope.spawn(work).join().map(|(): ()| ())
        });
        assert!(result.is_err());
        db.execute("UPDATE accounts SET money = money + 1 WHERE id = 1")
            .unwrap();
    }
    assert_eq!(list(&db, "SELECT money FROM accounts"), "20 50 102");
}

/// Returns how often a transaction had to start again.
fn transfer(file: &TempDb, store: &Arc<VersionStore>, thread: usize, count: usize) -> usize {
    let mut db = shared(file, store);
    let mut rng = Rng(thread as u64);
    let mut conflicts = 0;
    for i in 0..count {
        let from = 1 + rng.below(20);
        let to = 1 + (from + rng.below(19)) % 20;
        let amount = rng.below(30);
        loop {
            let sql = format!(
                "BEGIN CONCURRENT;
                 UPDATE accounts SET money = money - {amount} WHERE id = {from};
                 UPDATE accounts SET money = money + {amount} WHERE id = {to};
                 INSERT INTO transfers VALUES ({thread}, {amount})"
            );
            db.execute(&sql).unwrap();
            assert_eq!(list(&db, "SELECT sum(money) FROM accounts"), "2000");
            match db.execute("COMMIT") {
                Ok(_) => break,
                Err(Error::Conflict) => conflicts += 1,
                Err(error) => panic!("{error}"),
            }
        }
        // A statement alone starts again by itself.
        db.execute("UPDATE counter SET n = n + 1").unwrap();
        if i % 20 == thread {
            db.checkpoint().unwrap();
        }
    }
    conflicts
}

#[test]
fn a_large_log_moves_into_the_b_trees() {
    let file = TempDb::create("mvcc_large", "CREATE TABLE t(a)");
    let (mut a, b) = two(&file);
    let size = || fs::metadata(log_path(&file)).unwrap().len();
    let before = size();
    // Somebody reads all the time, and this must not matter.
    let running = b.query("SELECT 1").unwrap();
    let insert = format!("INSERT INTO t VALUES ('{}')", "x".repeat(600_000));
    a.execute(&insert).unwrap();
    assert!(size() > 600_000);
    a.execute(&insert).unwrap();
    assert_eq!(size(), before);
    assert_eq!(
        list(&b, "SELECT count(*) FROM t"),
        "0",
        "it belongs to the same moment"
    );
    drop(running);
    assert_eq!(list(&b, "SELECT count(*) FROM t"), "2");
    // A checkpoint does not wait until the log is large.
    a.execute("INSERT INTO t VALUES (3)").unwrap();
    assert!(size() > before);
    assert!(a.checkpoint().unwrap());
    assert_eq!(size(), before);
}

/// Returns a disk with its own copies of all files, as if the computer had just started.
fn copy_of(disk: &MemoryDisk) -> MemoryDisk {
    let copy = MemoryDisk::default();
    for name in [FileName::Database, FileName::Log, FileName::RowLog] {
        copy.write(name, disk.read(name));
    }
    copy
}

fn open_disk(
    disk: impl Disk + 'static,
    store: Option<&Arc<VersionStore>>,
) -> Result<Database, Error> {
    let pager = Pager::new(Box::new(disk))?;
    match store {
        Some(store) => Database::with_store(pager, store),
        None => Database::new(pager),
    }
}

/// Nobody can change an exclusive lock into a shared one in one step. In between, somebody else
/// starts a store for the same file.
#[test]
fn of_two_stores_that_start_together_only_one_works() {
    let file = TempDb::create("mvcc_together", ACCOUNTS);
    let disk = MemoryDisk::with_database(fs::read(file.path()).unwrap());
    let ours = TestDisk::with_files(disk.clone());
    let theirs = Rc::new(OnceCell::new());
    let their_place = Rc::clone(&theirs);
    let their_disk = disk.clone();
    ours.run_before_lock(FileName::StoreLock, Lock::Shared, move || {
        let mut db = open_disk(their_disk, Some(&Arc::default())).unwrap();
        db.execute("UPDATE accounts SET money = 7 WHERE id = 1")
            .unwrap();
        their_place.set(db).unwrap();
    });
    let result = open_disk(ours, Some(&Arc::default()));
    assert!(matches!(result, Err(Error::Locked)));
    drop(Rc::into_inner(theirs));
    let db = open_disk(disk, None).unwrap();
    assert_eq!(list(&db, "SELECT money FROM accounts WHERE id = 1"), "7");
}

/// While a store starts, another connection can repair the database. If it stops after the change
/// of the mode, the row log is still the one of the store. But others can use the database now.
#[test]
fn a_store_does_not_start_without_its_mode() {
    let file = TempDb::create("mvcc_mode", ACCOUNTS);
    let (mut working, mut stopped) = (0, 0);
    for changes in 0..20 {
        let disk = MemoryDisk::with_database(file.read());
        let theirs = TestDisk::with_files(disk.clone());
        theirs.fail_after(Some(changes));
        let ours = TestDisk::with_files(disk.clone());
        ours.run_before_lock(FileName::StoreLock, Lock::Shared, move || {
            drop(open_disk(theirs, None));
        });
        match open_disk(ours, Some(&Arc::default())) {
            Ok(_store) => {
                let result = open_disk(disk, None);
                assert!(matches!(result, Err(Error::Locked)), "{changes} changes");
                working += 1;
            }
            Err(error) => {
                assert!(matches!(error, Error::Locked), "{error}");
                stopped += 1;
            }
        }
    }
    assert!(working > 0 && stopped > 0, "{working} and {stopped}");
}

/// A crash can leave a log whose rows are already in the B-trees. Later, the rows change without
/// a store. Then the next store starts, and crashes too.
#[test]
fn an_old_log_does_not_come_back() {
    let file = TempDb::create("mvcc_old_log", ACCOUNTS);
    let disk = MemoryDisk::with_database(fs::read(file.path()).unwrap());
    let mut db = open_disk(disk.clone(), Some(&Arc::default())).unwrap();
    db.execute("UPDATE accounts SET money = 1 WHERE id = 1")
        .unwrap();
    let old_log = disk.read(FileName::RowLog);
    drop(db);
    let mut db = open_disk(disk.clone(), None).unwrap();
    db.execute("UPDATE accounts SET money = 2 WHERE id = 1")
        .unwrap();
    drop(db);
    disk.write(FileName::RowLog, old_log);

    let ours = TestDisk::with_files(copy_of(&disk));
    let db = open_disk(ours.clone(), Some(&Arc::default())).unwrap();
    let operations = ours.operations();
    drop(db);
    for count in 0..=operations.len() {
        for unsynced in [Unsynced::All, Unsynced::None] {
            let crashed = copy_of(&disk);
            apply(&crashed, &operations[..count], unsynced, &mut Rng(1));
            let db = open_disk(crashed, None).unwrap();
            let money = list(&db, "SELECT money FROM accounts WHERE id = 1");
            assert_eq!(money, "2", "after {count} operations, {unsynced:?}");
        }
    }
}

/// A transaction starts, but before it has its snapshot of the pages, somebody else commits and
/// moves everything into the B-trees.
#[test]
fn a_transaction_and_its_pages_belong_together() {
    let file = TempDb::create("mvcc_pages", ACCOUNTS);
    let disk = MemoryDisk::with_database(fs::read(file.path()).unwrap());
    let store = Arc::new(VersionStore::default());
    let ours = TestDisk::with_files(disk.clone());
    let mut a = open_disk(ours.clone(), Some(&store)).unwrap();
    let mut b = open_disk(disk, Some(&store)).unwrap();
    // One of the two rows has an older version in the store, and the other one has not.
    a.execute("UPDATE accounts SET money = 99 WHERE id = 1")
        .unwrap();
    ours.run_before_lock(FileName::Database, Lock::Shared, move || {
        b.execute(
            "BEGIN CONCURRENT;
             UPDATE accounts SET money = money - 10 WHERE id = 1;
             UPDATE accounts SET money = money + 10 WHERE id = 2;
             COMMIT",
        )
        .unwrap();
        b.checkpoint().unwrap();
    });
    assert_eq!(list(&a, "SELECT sum(money) FROM accounts"), "169");
    assert_eq!(
        list(&a, "SELECT money FROM accounts ORDER BY id"),
        "89 30 50"
    );
}

/// Gives SQLite a copy of a database that nobody uses.
fn assert_sqlite_reads(disk: &MemoryDisk, file: &TempDb, expected: &[Vec<Value>]) {
    drop(open_disk(disk.clone(), None).unwrap()); // moves the page log into the database
    assert_eq!(disk.read(FileName::Log), b"");
    file.write(&disk.read(FileName::Database));
    assert_healthy(file);
    let sql = "SELECT id, name, money FROM accounts ORDER BY id";
    let theirs = sqlite_rows(&file.connect(), sql, []);
    let theirs: Vec<Vec<Value>> = theirs
        .into_iter()
        .map(|(id, values)| [vec![Value::Integer(id)], values].concat())
        .collect();
    assert_eq!(theirs, expected);
}

const ALL: &str = "SELECT id, name, money FROM accounts ORDER BY id";

const CRASH_STEPS: [&str; 12] = [
    "INSERT INTO accounts VALUES (4, 'Ken', 4)",
    "BEGIN CONCURRENT; UPDATE accounts SET money = money + 1; DELETE FROM accounts WHERE id = 3; COMMIT",
    "INSERT INTO accounts VALUES (5, 'LONG', 5)",
    "checkpoint",
    "UPDATE accounts SET name = 'ada' WHERE id = 1",
    "BEGIN; CREATE TABLE t(a); UPDATE accounts SET money = -money; COMMIT",
    "UPDATE accounts SET name = name || 'LONG', money = 0 WHERE id < 4",
    "DELETE FROM accounts WHERE id = 5",
    "leave",
    "INSERT INTO accounts VALUES (5, 'Eve', 5), (6, 'Bob', 6)",
    "DROP INDEX by_money",
    "UPDATE accounts SET money = 1 WHERE id > 1",
];

/// Runs the steps with two connections in turns.
///
/// `after` looks at the connection that has just worked, and returns false to stop.
fn run_steps(disk: &TestDisk, mut after: impl FnMut(&mut Database, Result<(), Error>) -> bool) {
    let store = Arc::new(VersionStore::default());
    let open = || open_disk(disk.clone(), Some(&store));
    let (Ok(mut a), Ok(mut b)) = (open(), open()) else {
        return;
    };
    for step in CRASH_STEPS {
        let result = match step {
            "checkpoint" => a.checkpoint().map(|_| ()),
            "leave" => {
                drop((a, b));
                let (Ok(first), Ok(second)) = (open(), open()) else {
                    return;
                };
                (a, b) = (first, second);
                Ok(())
            }
            sql => {
                let sql = sql.replace("LONG", &"long".repeat(200));
                a.execute(&sql).map(|_| ())
            }
        };
        if !after(&mut a, result) {
            return;
        }
        (a, b) = (b, a);
    }
}

/// Others can open and close the store as soon as a connection has left it. So it must not touch
/// the files after that.
#[test]
fn only_the_last_connection_empties_the_logs() {
    let start = TempDb::create("mvcc_last", ACCOUNTS);
    let disk = TestDisk::with_database(start.read());
    let store = Arc::new(VersionStore::default());
    let mut a = open_disk(disk.clone(), Some(&store)).unwrap();
    let b = open_disk(disk.clone(), Some(&store)).unwrap();
    a.execute("BEGIN IMMEDIATE; UPDATE accounts SET money = 0; COMMIT")
        .unwrap();
    let before = disk.operations().len();
    let times_locked = || disk.times_created(FileName::Lock);
    let times_before = times_locked();
    drop(a);
    assert_eq!(disk.operations()[before..], []);
    assert_eq!(times_locked(), times_before);
    drop(b);
    assert_eq!(disk.log_bytes(), []);
    // One is for the header, and one for the checkpoint. The pager does not need another one.
    assert_eq!(times_locked(), times_before + 2);
}

/// A query that never ends keeps its old pages. They do not fit to a transaction that starts now.
#[test]
fn a_forgotten_query_does_not_mix_old_pages_and_new_rows() {
    let file = TempDb::create("mvcc_forgotten", ACCOUNTS);
    let (mut a, mut b) = two(&file);
    let mut query = a.query("SELECT money FROM accounts").unwrap();
    query.next().unwrap().unwrap();
    mem::forget(query);
    b.execute("UPDATE accounts SET money = 0").unwrap();
    b.checkpoint().unwrap();
    let error = a.execute("BEGIN CONCURRENT").unwrap_err();
    assert!(matches!(error, Error::Invalid(_)), "{error}");
    assert!(a.execute("DELETE FROM accounts WHERE money = 20").is_err());
    // It still sees its old state, but not a mix.
    assert_eq!(list(&a, "SELECT money FROM accounts"), "20 50 100");
}

/// The disk fails while a transaction without the store commits, and nobody can say whether its
/// pages are in the log. The others must not go on as if nothing had happened.
#[test]
fn nobody_overwrites_a_transaction_that_may_be_saved() {
    let start = TempDb::create("mvcc_maybe", ACCOUNTS).read();
    let store = || Arc::new(VersionStore::default());
    let (mut failed, mut count) = (0, 0);
    loop {
        let files = MemoryDisk::with_database(start.clone());
        let disk = TestDisk::with_files(files.clone());
        let store = store();
        let mut a = open_disk(disk.clone(), Some(&store)).unwrap();
        let mut b = open_disk(disk.clone(), Some(&store)).unwrap();
        b.execute("BEGIN CONCURRENT; UPDATE accounts SET money = 1 WHERE id = 1")
            .unwrap();
        a.execute("BEGIN IMMEDIATE; UPDATE accounts SET money = 2 WHERE id = 1")
            .unwrap();
        disk.fail_after(Some(count));
        let first = a.execute("COMMIT");
        disk.fail_after(None);
        let second = b.execute("COMMIT");
        drop((a, b));
        let db = open_disk(files, None).unwrap();
        let table = list(&db, "SELECT money FROM accounts ORDER BY id");
        let index = list(&db, "SELECT money FROM accounts ORDER BY money");
        let context = format!("{count}: {first:?}, then {second:?}, and {table}");
        let expected: &[(&str, &str)] = match (&first, &second) {
            (Ok(_), Err(_)) => &[("2 20 50", "2 20 50")],
            (Err(_), Ok(_)) => &[("1 20 50", "1 20 50")],
            (Err(_), Err(_)) => &[("100 20 50", "20 50 100"), ("2 20 50", "2 20 50")],
            (Ok(_), Ok(_)) => panic!("{context}"),
        };
        assert!(expected.contains(&(&table, &index)), "{context}, {index}");
        if first.is_ok() {
            break;
        }
        (failed, count) = (failed + 1, count + 1);
    }
    assert!(failed > 2, "{failed}");
}

/// The disk stops after every operation, as in step 8.
#[test]
fn after_every_crash_the_log_of_rows_has_all_commits() {
    let start = TempDb::with_page_size("mvcc_crash_start", 512);
    start.connect().execute_batch(ACCOUNTS).unwrap();
    let start = start.read();
    let disk = TestDisk::with_database(start.clone());
    let first = rows(
        &open_disk(MemoryDisk::with_database(start.clone()), None).unwrap(),
        ALL,
    );
    // The rows after each step, and how many operations the disk had done by then.
    let mut states = vec![(0, first)];
    run_steps(&disk, |db, result| {
        result.unwrap();
        states.push((disk.operations().len(), rows(db, ALL)));
        true
    });
    assert_eq!(states.len(), 1 + CRASH_STEPS.len());
    let operations = disk.operations();
    let row_log = operations
        .iter()
        .filter(|(name, _)| *name == FileName::RowLog);
    let row_log = row_log.count();
    assert!(row_log > 30, "{row_log}");

    let theirs = TempDb::new("mvcc_crash_sqlite");
    let mut rng = Rng(12);
    // The files that SQLite has read, and what it has found. Most crashes lead to the same few.
    let mut checked: BTreeMap<Vec<u8>, Vec<Vec<Value>>> = BTreeMap::new();
    let mut seen = [0; 2];
    for count in 0..=operations.len() {
        let done = states.iter().filter(|(end, _)| *end <= count).count() - 1;
        let some = [Unsynced::Some; 6];
        let cases = [Unsynced::All, Unsynced::None].into_iter().chain(some);
        for (i, unsynced) in cases.enumerate() {
            let context = format!("after {count} operations, {unsynced:?} {i}");
            let crashed = MemoryDisk::with_database(start.clone());
            apply(&crashed, &operations[..count], unsynced, &mut rng);
            if i % 2 == 1 {
                // The power can also fail during the recovery.
                let disk = TestDisk::with_files(copy_of(&crashed));
                drop(open_disk(disk.clone(), None).unwrap());
                let recovery = disk.operations();
                let count = rng.below(recovery.len() + 1);
                apply(&crashed, &recovery[..count], unsynced, &mut rng);
            }
            let store = Arc::new(VersionStore::default());
            let store = (i % 3 == 0).then_some(&store);
            let mut db = open_disk(crashed.clone(), store)
                .unwrap_or_else(|error| panic!("{context}: {error}"));
            let found = rows(&db, ALL);
            // What is finished must be there. The step that is running may be there.
            let possible = &states[done..states.len().min(done + 2)];
            let place = possible.iter().position(|(_, state)| *state == found);
            seen[place.unwrap_or_else(|| panic!("{context}: {found:?}"))] += 1;
            // Life goes on after a crash.
            db.execute("INSERT INTO accounts VALUES (99, 'new', 1)")
                .unwrap();
            db.execute("DELETE FROM accounts WHERE id = 99").unwrap();
            drop(db);
            drop(open_disk(crashed.clone(), None).unwrap()); // moves the page log into the database
            let known = checked.entry(crashed.read(FileName::Database));
            let known = known.or_insert_with(|| {
                assert_sqlite_reads(&crashed, &theirs, &found);
                found.clone()
            });
            assert_eq!(*known, found, "{context}");
        }
    }
    assert!(checked.len() > CRASH_STEPS.len());
    assert!(seen[0] > 500 && seen[1] > 5, "{seen:?}");
}

/// A failed write can leave a complete transaction in the log or not. Nobody may guess.
#[test]
fn after_a_failed_write_the_store_must_be_opened_again() {
    let start = TempDb::with_page_size("mvcc_failed_start", 512);
    start.connect().execute_batch(ACCOUNTS).unwrap();
    let start = start.read();
    let complete = TestDisk::with_database(start.clone());
    let first = rows(
        &open_disk(MemoryDisk::with_database(start.clone()), None).unwrap(),
        ALL,
    );
    let mut states = vec![first];
    run_steps(&complete, |db, result| {
        result.unwrap();
        states.push(rows(db, ALL));
        true
    });

    let mut lost = 0;
    for count in 0..complete.operations().len() {
        for is_broken_forever in [true, false] {
            let context = format!("after {count} operations, {is_broken_forever}");
            let files = MemoryDisk::with_database(start.clone());
            let disk = TestDisk::with_files(files.clone());
            disk.fail_after(Some(count));
            disk.recover_after_error(!is_broken_forever);
            let mut done = 0;
            run_steps(&disk, |db, result| {
                let Err(error) = result else {
                    done += 1;
                    return true;
                };
                assert!(matches!(error, Error::Io(_)), "{context}: {error}");
                let query = db.query("SELECT 1").map(drop);
                if let Err(error) = query {
                    for error in [error, db.checkpoint().unwrap_err()] {
                        let message = error.to_string();
                        assert!(message.contains("must be opened again"), "{message}");
                    }
                    lost += 1;
                } else {
                    // The files are still fine, so nothing of the step may be there.
                    assert_eq!(rows(db, ALL), states[done], "{context}");
                }
                false
            });
            disk.fail_after(None);
            let found = rows(&open_disk(files, None).unwrap(), ALL);
            let possible = &states[done..states.len().min(done + 2)];
            assert!(possible.contains(&found), "{context}: {found:?}");
        }
    }
    assert!(lost > 20, "{lost}");
}

/// A row of the model: a name that no other row has, and the money.
type ModelRow = (Option<usize>, i64);

/// What the committed state must be. The names of the tests are numbers here.
#[derive(Default)]
struct Model {
    time: u64,
    rows: BTreeMap<i64, ModelRow>,
    /// The time of the last commit that has changed a row.
    changed: BTreeMap<i64, u64>,
    /// The time of the last exclusive commit.
    exclusive: u64,
    has_index: bool,
}

/// What a transaction must see, and what it has changed.
#[derive(Clone)]
struct ModelTransaction {
    time: u64,
    is_exclusive: bool,
    rows: BTreeMap<i64, ModelRow>,
    changed: BTreeSet<i64>,
}

impl Model {
    fn begin(&self, is_exclusive: bool) -> ModelTransaction {
        ModelTransaction {
            time: self.time,
            is_exclusive,
            rows: self.rows.clone(),
            changed: BTreeSet::new(),
        }
    }

    fn has_conflict(&self, transaction: &ModelTransaction) -> bool {
        let is_newer = |id| {
            self.changed
                .get(id)
                .is_some_and(|time| *time > transaction.time)
        };
        let mut changed = transaction.changed.iter();
        !transaction.changed.is_empty()
            && (transaction.time < self.exclusive
                || changed.any(|id| {
                    let name = transaction.rows.get(id).and_then(|row| row.0);
                    let mut others = self.rows.iter();
                    is_newer(id)
                        || name.is_some()
                            && others.any(|(other, row)| {
                                row.0 == name && !transaction.changed.contains(other)
                            })
                }))
    }

    fn commit(&mut self, transaction: &ModelTransaction) {
        if transaction.changed.is_empty() {
            return;
        }
        self.time += 1;
        for id in &transaction.changed {
            self.changed.insert(*id, self.time);
            match transaction.rows.get(id) {
                Some(row) => self.rows.insert(*id, *row),
                None => self.rows.remove(id),
            };
        }
        if transaction.is_exclusive {
            self.exclusive = self.time;
        }
    }
}

impl ModelTransaction {
    fn set(&mut self, id: i64, row: Option<ModelRow>) {
        self.changed.insert(id);
        match row {
            Some(row) => self.rows.insert(id, row),
            None => self.rows.remove(&id),
        };
    }

    fn owner(&self, name: Option<usize>) -> Option<i64> {
        let mut rows = self.rows.iter();
        let found = rows.find(|(_, row)| name.is_some() && row.0 == name);
        found.map(|(id, _)| *id)
    }

    /// Runs a random change. Returns its SQL and the number of rows, or `None` for an error.
    fn change(&mut self, rng: &mut Rng) -> (String, Option<usize>) {
        const IDS: usize = 40;
        let id = i64::try_from(rng.below(IDS)).unwrap() - 5;
        let is_upper = rng.below(2) == 0;
        let name = Some(rng.below(30)).filter(|name| *name > 3);
        let money = i64::try_from(rng.below(50)).unwrap();
        let before = self.clone();
        let (sql, count) = match rng.below(6) {
            0 | 1 => {
                let clash = [self.owner(name), self.rows.contains_key(&id).then_some(id)];
                let clash: BTreeSet<i64> = clash.into_iter().flatten().collect();
                let (mode, count) = match rng.below(3) {
                    0 => ("OR REPLACE", Some(1)),
                    1 => ("OR IGNORE", Some(usize::from(clash.is_empty()))),
                    _ => ("", clash.is_empty().then_some(1)),
                };
                if count == Some(1) {
                    for other in clash {
                        self.set(other, None);
                    }
                    self.set(id, Some((name, money)));
                }
                (
                    format!(
                        "INSERT {mode} INTO t VALUES ({id}, {}, {money})",
                        text(name, is_upper)
                    ),
                    count,
                )
            }
            2 => {
                let ids = self.with_money(money, money + 8);
                for id in &ids {
                    let (name, money) = self.rows[id];
                    self.set(*id, Some((name, money + 3)));
                }
                let filter = format!("money >= {money} AND money < {}", money + 8);
                (
                    format!("UPDATE t SET money = money + 3 WHERE {filter}"),
                    Some(ids.len()),
                )
            }
            3 => {
                let is_free = self.owner(name).is_none_or(|owner| owner == id);
                let sql = format!(
                    "UPDATE t SET name = {} WHERE id = {id}",
                    text(name, is_upper)
                );
                match self.rows.get(&id).copied() {
                    None => (sql, Some(0)),
                    Some(_) if !is_free => (sql, None),
                    Some((_, money)) => {
                        self.set(id, Some((name, money)));
                        (sql, Some(1))
                    }
                }
            }
            4 => {
                let ids: Vec<i64> = self.rows.range(id..id + 3).map(|(id, _)| *id).collect();
                for id in &ids {
                    self.set(*id, None);
                }
                (
                    format!("DELETE FROM t WHERE id >= {id} AND id < {}", id + 3),
                    Some(ids.len()),
                )
            }
            _ => {
                // All rows move, so many of them have the old rowid of another one.
                let ids: Vec<i64> = self.rows.range(id..).map(|(id, _)| *id).collect();
                let mut count = Some(ids.len());
                for id in ids {
                    if self.rows.contains_key(&(id + 1)) {
                        count = None;
                        break;
                    }
                    let row = self.rows[&id];
                    self.set(id, None);
                    self.set(id + 1, Some(row));
                }
                (format!("UPDATE t SET id = id + 1 WHERE id >= {id}"), count)
            }
        };
        if count.is_none() {
            *self = before; // the statement is undone
        }
        (sql, count)
    }

    fn with_money(&self, from: i64, to: i64) -> Vec<i64> {
        let rows = self.rows.iter();
        let rows = rows.filter(|(_, row)| (from..to).contains(&row.1));
        rows.map(|(id, _)| *id).collect()
    }

    /// Compares what a query returns, with all kinds of cursors.
    fn check(&self, db: &Database, rng: &mut Rng, context: &str) {
        let name = Some(rng.below(30));
        let money = i64::try_from(rng.below(50)).unwrap();
        let (sql, expected) = match rng.below(5) {
            0 => {
                let ids = self.rows.keys().copied().collect();
                ("SELECT id FROM t ORDER BY id".to_owned(), ids)
            }
            1 => {
                let mut rows: Vec<(i64, i64)> =
                    self.rows.iter().map(|(id, row)| (row.1, *id)).collect();
                rows.sort_unstable();
                let ids = rows.into_iter().map(|(_, id)| id).collect();
                ("SELECT id FROM t ORDER BY money, id".to_owned(), ids)
            }
            2 => {
                let sql = format!("SELECT id FROM t WHERE name = {}", text(name, false));
                (sql, self.owner(name).into_iter().collect())
            }
            3 => {
                let mut ids = self.with_money(money, money + 9);
                ids.sort_by_key(|id| (self.rows[id].1, *id));
                let filter = format!("money >= {money} AND money < {}", money + 9);
                (
                    format!("SELECT id FROM t WHERE {filter} ORDER BY money, id"),
                    ids,
                )
            }
            _ => {
                let ids: Vec<i64> = self.rows.range(money..).map(|(id, _)| *id).collect();
                (
                    format!("SELECT id FROM t WHERE id >= {money} ORDER BY id"),
                    ids,
                )
            }
        };
        let expected: Vec<Vec<Value>> = expected
            .into_iter()
            .map(|id| vec![Value::Integer(id)])
            .collect();
        assert_eq!(rows(db, &sql), expected, "{context}: {sql}");
    }
}

/// Some names do not fit on a page of 512 bytes. The case has no meaning in this table.
fn text(name: Option<usize>, is_upper: bool) -> String {
    let text = match name {
        None => return "NULL".to_owned(),
        Some(name) if name % 7 == 0 => format!("'{name}{}'", "long ".repeat(150)),
        Some(name) => format!("'name {name}'"),
    };
    if is_upper { text.to_uppercase() } else { text }
}

/// Four connections do random things in turns, and a model knows every result.
#[test]
fn random_transactions_have_snapshot_isolation() {
    let theirs = TempDb::new("mvcc_model");
    let empty = TempDb::with_page_size("mvcc_model_empty", 512).read();
    let mut seen = Seen::default();
    for seed in 0..20 {
        let mut simulation = Simulation::new(seed, MemoryDisk::with_database(empty.clone()));
        for step in 0..300 {
            simulation.step(&format!("seed {seed}, step {step}"), &mut seen);
        }
        simulation.finish(&theirs);
    }
    assert!(seen.commits > 150, "{seen:?}");
    assert!(seen.conflicts > 60, "{seen:?}");
    assert!(seen.locked > 150, "{seen:?}");
    assert!(seen.exclusive > 40, "{seen:?}");
}

/// How often the interesting things have happened.
#[derive(Debug, Default)]
struct Seen {
    commits: usize,
    conflicts: usize,
    locked: usize,
    exclusive: usize,
}

struct Simulation {
    rng: Rng,
    disk: MemoryDisk,
    store: Arc<VersionStore>,
    clients: Vec<Client>,
    model: Model,
}

struct Client {
    db: Database,
    transaction: Option<ModelTransaction>,
}

fn expect_locked<T>(result: &Result<T, Error>, seen: &mut Seen, context: &str) {
    assert!(matches!(result, Err(Error::Locked)), "{context}");
    seen.locked += 1;
}

impl Simulation {
    fn new(seed: u64, disk: MemoryDisk) -> Self {
        let mut db = open_disk(disk.clone(), None).unwrap();
        db.execute(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT UNIQUE COLLATE NOCASE, money INT)",
        )
        .unwrap();
        drop(db);
        let mut simulation = Self {
            rng: Rng(seed),
            disk,
            store: Arc::default(),
            clients: Vec::new(),
            model: Model::default(),
        };
        simulation.open_clients();
        simulation
    }

    fn open_clients(&mut self) {
        while self.clients.len() < 4 {
            self.clients.push(Client {
                db: open_disk(self.disk.clone(), Some(&self.store)).unwrap(),
                transaction: None,
            });
        }
    }

    fn step(&mut self, context: &str, seen: &mut Seen) {
        let number = self.rng.below(self.clients.len());
        let mut others = self.clients.iter().enumerate();
        let is_locked = others.any(|(i, client)| {
            let transaction = client.transaction.as_ref();
            i != number && transaction.is_some_and(|transaction| transaction.is_exclusive)
        });
        let client = &mut self.clients[number];
        let model = &mut self.model;
        let has_transaction = client.transaction.is_some();
        match self.rng.below(20) {
            0..=2 if !has_transaction => {
                let is_exclusive = self.rng.below(4) == 0;
                let result = client.db.execute(if is_exclusive {
                    "BEGIN IMMEDIATE"
                } else {
                    "BEGIN CONCURRENT"
                });
                if is_exclusive && is_locked {
                    expect_locked(&result, seen, context);
                } else {
                    result.unwrap();
                    client.transaction = Some(model.begin(is_exclusive));
                }
            }
            3..=5 if has_transaction => {
                if self.rng.below(5) == 0 {
                    client.db.execute("ROLLBACK").unwrap();
                    client.transaction = None;
                } else {
                    client.commit(model, is_locked, seen, context);
                }
            }
            6 if !has_transaction => {
                let is_complete = client.db.checkpoint().unwrap();
                assert!(!is_locked || !is_complete, "{context}");
            }
            7 if !has_transaction => {
                let result = client.db.execute(if model.has_index {
                    "DROP INDEX i"
                } else {
                    "CREATE INDEX i ON t(money DESC)"
                });
                if is_locked {
                    expect_locked(&result, seen, context);
                } else {
                    result.unwrap();
                    model.has_index = !model.has_index;
                    model.time += 1;
                    model.exclusive = model.time;
                }
            }
            // During an exclusive transaction, nobody can join.
            8 if !is_locked && self.rng.below(4) == 0 => {
                drop(self.clients.swap_remove(number));
                if self.rng.below(3) == 0 {
                    self.clients.clear();
                    let db = open_disk(self.disk.clone(), None).unwrap();
                    self.model.begin(false).check(&db, &mut self.rng, context);
                }
                self.open_clients();
            }
            9..=12 => {
                let transaction = client.transaction.clone();
                let transaction = transaction.unwrap_or_else(|| model.begin(false));
                transaction.check(&client.db, &mut self.rng, context);
            }
            _ => client.change(model, &mut self.rng, is_locked, seen, context),
        }
    }

    fn finish(mut self, theirs: &TempDb) {
        self.clients.clear();
        let db = open_disk(self.disk.clone(), None).unwrap();
        self.model
            .begin(false)
            .check(&db, &mut self.rng, "at the end");
        drop(db);
        theirs.write(&self.disk.read(FileName::Database));
        assert_healthy(theirs);
        let ids = sqlite_rows(&theirs.connect(), "SELECT id FROM t ORDER BY id", []);
        assert!(ids.iter().map(|row| &row.0).eq(self.model.rows.keys()));
    }
}

impl Client {
    fn commit(&mut self, model: &mut Model, is_locked: bool, seen: &mut Seen, context: &str) {
        let transaction = self.transaction.take().unwrap();
        let result = self.db.execute("COMMIT");
        if is_locked && !transaction.changed.is_empty() {
            expect_locked(&result, seen, context);
            self.transaction = Some(transaction);
        } else if !transaction.is_exclusive && model.has_conflict(&transaction) {
            assert!(
                matches!(result, Err(Error::Conflict)),
                "{context}: {result:?}"
            );
            seen.conflicts += 1;
        } else {
            result.unwrap_or_else(|error| panic!("{context}: {error}"));
            seen.commits += 1;
            seen.exclusive += usize::from(transaction.is_exclusive);
            model.commit(&transaction);
        }
    }

    fn change(
        &mut self,
        model: &mut Model,
        rng: &mut Rng,
        is_locked: bool,
        seen: &mut Seen,
        context: &str,
    ) {
        let is_alone = self.transaction.is_none();
        let transaction = self.transaction.take();
        let mut transaction = transaction.unwrap_or_else(|| model.begin(false));
        let (sql, count) = transaction.change(rng);
        let result = self.db.execute(&sql);
        if is_alone && is_locked && count.is_some_and(|count| count > 0) {
            return expect_locked(&result, seen, context);
        }
        match (count, result) {
            (Some(count), Ok(found)) => {
                assert_eq!(found, count as u64, "{context}: {sql}");
            }
            (None, Err(Error::Constraint(_))) => {}
            (_, result) => panic!("{context}: {sql}: {result:?}"),
        }
        if is_alone {
            model.commit(&transaction);
        } else {
            transaction.check(&self.db, rng, context);
            self.transaction = Some(transaction);
        }
    }
}
