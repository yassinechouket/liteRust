//! Many queries at the same time on one thread, with a disk that decides what happens next.

use std::collections::{BTreeMap, HashSet};
use std::env;
use std::task::{Poll, ready};
use std::thread;
use std::time::Duration;

use literust::btree::TableCursor;
use literust::io::{Completion, Disk, FileName, Lock, MemoryDisk, ReadEvent, SimulatedDisk};
use literust::pager::Pager;
use literust::{Database, Error, Rows, Value};

use crate::support::{Operation, Rng, TempDb, TestDisk, assert_healthy, sqlite_rows};

type ResultRow = Vec<Value>;

/// Opens a connection that keeps only this many pages in memory.
fn open(disk: &SimulatedDisk, cache_pages: usize) -> Database {
    let mut pager = Pager::new(Box::new(disk.clone())).unwrap();
    pager.set_cache_pages(cache_pages);
    Database::new(pager).unwrap()
}

/// Creates a database with SQLite, and puts it on a slow disk.
fn slow_database(name: &str, sql: &str, seed: u64) -> (MemoryDisk, SimulatedDisk) {
    let files = MemoryDisk::with_database(TempDb::create(name, sql).read());
    let disk = SimulatedDisk::new(Box::new(files.clone()), seed);
    (files, disk)
}

/// The SQL for `count` tables `t1`, `t2`, and so on. Each has 300 rows in a tree with three levels.
fn many_tables(count: usize) -> String {
    let text = "some text ".repeat(9);
    let tables = (1..=count).map(|table| {
        format!(
            "CREATE TABLE t{table}(id INTEGER PRIMARY KEY, a INT, b TEXT);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
            INSERT INTO t{table} SELECT i, i * {table}, 'row ' || i || ' with {text}' FROM n;"
        )
    });
    format!("PRAGMA page_size = 512; {}", tables.collect::<String>())
}

/// Runs queries in turns until all are finished. Calls `observe` for each row, and returns how
/// often all of them had to wait.
fn run_together(
    db: &Database,
    queries: &[String],
    mut observe: impl FnMut(usize, ResultRow),
) -> literust::Result<usize> {
    let mut waits = 0;
    let mut running = Vec::new();
    for (i, sql) in queries.iter().enumerate() {
        running.push((i, db.query(sql)?));
    }
    while !running.is_empty() {
        let mut error = None;
        running.retain_mut(|(i, rows)| {
            loop {
                match rows.poll_next() {
                    Poll::Ready(Some(Ok(row))) => observe(*i, row),
                    Poll::Ready(Some(Err(err))) => error = Some(err),
                    Poll::Ready(None) => return false,
                    Poll::Pending => return true,
                }
            }
        });
        if let Some(error) = error {
            return Err(error);
        }
        if !running.is_empty() {
            db.wait();
            waits += 1;
            assert!(waits < 1_000_000, "nobody makes progress");
        }
    }
    Ok(waits)
}

/// Returns the places of all pages that were read, except the first one, which has the schema.
fn offsets(events: &[ReadEvent]) -> Vec<u64> {
    let events = events.iter();
    events
        .filter(|event| event.file == FileName::Database && event.offset > 0 && !event.is_error)
        .map(|event| event.offset)
        .collect()
}

#[test]
fn a_query_does_not_wait_for_the_disk() {
    let (_, disk) = slow_database("async_poll", &many_tables(1), 1);
    // The cache has space for one page. So the query must remember where it is.
    let db = open(&disk, 1);
    let mut rows = db.query("SELECT id FROM t1").unwrap();
    let before = disk.events().len();
    let start = disk.now();
    for _ in 0..3 {
        assert!(rows.poll_next().is_pending());
    }
    assert_eq!(disk.now(), start, "nobody has waited");
    disk.wait().unwrap();
    assert!(disk.now() > start);
    assert!(disk.wait().is_err(), "the query asks for a page only once");

    let mut ids = Vec::new();
    loop {
        match rows.poll_next() {
            Poll::Ready(Some(row)) => ids.push(row.unwrap()[0].clone()),
            Poll::Ready(None) => break,
            Poll::Pending => disk.wait().unwrap(),
        }
    }
    assert_eq!(ids, (1..=300).map(Value::Integer).collect::<Vec<_>>());
    assert!(matches!(rows.poll_next(), Poll::Ready(None)), "the end");

    let pages = offsets(&disk.events()[before..]);
    let different: HashSet<u64> = pages.iter().copied().collect();
    assert!(pages.len() > 75);
    assert_eq!(pages.len(), different.len(), "each page is read once");
}

#[test]
fn many_scans_progress_on_one_thread() {
    const TABLES: usize = 10;
    let sql = many_tables(TABLES);
    let (_, disk) = slow_database("async_many", &sql, 7);
    let sqlite = TempDb::create("async_many_sqlite", &sql);
    let queries: Vec<String> = (1..=TABLES)
        .map(|table| format!("SELECT id, id, a, b FROM t{table}"))
        .collect();

    let db = open(&disk, 1000);
    let start = disk.now();
    let mut alone = Vec::new();
    for sql in &queries {
        alone.push(
            db.query(sql)
                .unwrap()
                .collect::<literust::Result<Vec<_>>>()
                .unwrap(),
        );
    }
    let time_alone = disk.now().checked_sub(start).unwrap();

    let db = open(&disk, 1000);
    let start = disk.now();
    let mut together = vec![Vec::new(); TABLES];
    let mut fewest_at_first_end = None;
    run_together(&db, &queries, |query, row| {
        together[query].push(row);
        if together[query].len() == 300 && fewest_at_first_end.is_none() {
            fewest_at_first_end = together.iter().map(Vec::len).min();
        }
    })
    .unwrap();
    let time_together = disk.now().checked_sub(start).unwrap();

    assert_eq!(alone, together);
    for (sql, rows) in queries.iter().zip(&together) {
        let expected = sqlite_rows(&sqlite.connect(), sql, []);
        let expected: Vec<ResultRow> = expected
            .into_iter()
            .map(|(id, values)| [vec![Value::Integer(id)], values].concat())
            .collect();
        assert_eq!(*rows, expected, "{sql}");
    }
    let fewest = fewest_at_first_end.unwrap();
    assert!(
        fewest > 100,
        "a scan had only {fewest} rows when another ended"
    );
    assert!(
        time_together * 7 < time_alone,
        "{time_together:?} together and {time_alone:?} alone"
    );
}

#[test]
fn one_seed_gives_one_order() {
    let sql = many_tables(4);
    let queries: Vec<String> = (1..=4).map(|i| format!("SELECT a FROM t{i}")).collect();
    let run = |seed| {
        let (_, disk) = slow_database(&format!("async_seed_{seed}"), &sql, seed);
        let mut order = Vec::new();
        run_together(&open(&disk, 100), &queries, |query, row| {
            order.push((query, row));
        })
        .unwrap();
        (disk.events(), order)
    };
    let runs: Vec<_> = (1..=5).map(|seed| (seed, run(seed))).collect();
    for (i, (seed, first)) in runs.iter().enumerate() {
        assert_eq!(*first, run(*seed), "seed {seed}");
        for (other, second) in &runs[..i] {
            assert_ne!(first.1, second.1, "seeds {seed} and {other}");
        }
    }
}

#[test]
fn scans_of_the_same_table_share_their_reads() {
    let (_, disk) = slow_database("async_share", &many_tables(1), 3);
    let db = open(&disk, 1000);
    let before = disk.events().len();
    let queries = vec!["SELECT sum(a) FROM t1".to_owned(); 5];
    // Without a log, a new snapshot starts with an empty cache. So this one stays open.
    let _snapshot = db.query(&queries[0]).unwrap();
    let mut sums = Vec::new();
    run_together(&db, &queries, |_, row| sums.push(row)).unwrap();
    assert_eq!(sums, vec![vec![Value::Integer(300 * 301 / 2)]; 5]);
    let pages = offsets(&disk.events()[before..]);
    let different: HashSet<u64> = pages.iter().copied().collect();
    assert_eq!(pages.len(), different.len());

    // Now all pages are in memory, so nobody waits.
    let (before, reads) = (db.cache_stats(), disk.events().len());
    for query in &queries {
        assert!(db.query(query).unwrap().poll_next().is_ready());
    }
    let after = db.cache_stats();
    let for_each = pages.len() as u64 + 1; // page 1 has the list of tables
    assert_eq!(after.hits - before.hits, 5 * for_each);
    assert_eq!(after.misses, before.misses);
    assert_eq!(disk.events().len(), reads);
}

/// The length of the file is checked at the start of a query, but not for each page.
#[test]
fn a_file_that_shrinks_during_a_scan_is_damaged() {
    let (files, _) = slow_database("async_shrink", &many_tables(1), 1);
    let bytes = files.read(FileName::Database);
    let disk = TestDisk::with_database(bytes.clone());
    let db = Database::new(Pager::new(Box::new(disk.clone())).unwrap()).unwrap();
    let mut rows = db.query("SELECT id FROM t1").unwrap();
    assert!(rows.next().unwrap().is_ok());
    disk.set_bytes(bytes[..bytes.len() / 2].to_vec());
    let error = rows.find_map(Result::err).unwrap();
    assert_eq!(
        error.to_string(),
        "database is corrupt: the file ends inside a page"
    );
}

/// A query that blocks waits for the disk too, and so it also ends the reads of the others. They
/// must notice this, although they have not waited themselves.
#[test]
fn queries_that_block_do_not_disturb_the_others() {
    let sql = many_tables(3) + "CREATE INDEX by_a ON t2(a);";
    let queries = [
        "SELECT id FROM t1",
        "SELECT id FROM t2 WHERE id = 150",
        "SELECT id FROM t3",
        "SELECT id FROM t2 WHERE a > 100",
        "SELECT t1.id FROM t1 CROSS JOIN t2 ON t2.id = t1.a",
    ]
    .map(str::to_owned);
    let expected = {
        let (_, disk) = slow_database("async_mixed", &sql, 0);
        let db = open(&disk, 1000);
        queries.each_ref().map(|sql| {
            let rows = db.query(sql).unwrap();
            rows.collect::<literust::Result<Vec<_>>>().unwrap()
        })
    };
    for seed in 1..=20 {
        let (_, disk) = slow_database("async_mixed", &sql, seed);
        let mut found = [const { Vec::new() }; 5];
        run_together(&open(&disk, 1), &queries, |query, row| {
            found[query].push(row);
        })
        .unwrap();
        assert!(found == expected, "seed {seed}");

        // The same with another connection. Its search ends the read of the first one.
        let (db, other) = (open(&disk, 1), open(&disk, 1));
        let mut scan = db.query("SELECT id FROM t1").unwrap();
        assert!(scan.poll_next().is_pending());
        other.query(&queries[1]).unwrap().next().unwrap().unwrap();
        db.wait();
        assert_eq!(scan.count(), 300);
    }
}

/// The page of a query that is gone stays with the pager. The others must still be able to wait.
#[test]
fn a_page_that_nobody_wants_does_not_disturb_the_others() {
    let (_, disk) = slow_database("async_unwanted", &many_tables(2), 6);
    let db = open(&disk, 10);
    let mut unwanted = db.query("SELECT id FROM t1").unwrap();
    let mut scan = db.query("SELECT id FROM t2").unwrap();
    assert!(unwanted.poll_next().is_pending());
    drop(unwanted);
    let (mut rows, mut waits) = (0, 0);
    loop {
        match scan.poll_next() {
            Poll::Ready(Some(row)) => rows += row.map(|_| 1).unwrap(),
            Poll::Ready(None) => break,
            Poll::Pending => {
                db.wait();
                waits += 1;
                assert!(waits < 100, "the time stands still");
            }
        }
    }
    assert_eq!(rows, 300);
}

#[test]
fn a_failed_read_ends_only_one_query() {
    let (_, disk) = slow_database("async_error", &many_tables(1), 4);
    let db = open(&disk, 1000);
    let sql = "SELECT sum(a) FROM t1";
    let mut first = db.query(sql).unwrap();
    let mut second = db.query(sql).unwrap();
    disk.set_error_percent(100);
    assert!(first.poll_next().is_pending());
    disk.set_error_percent(0);
    assert!(
        second.poll_next().is_pending(),
        "it waits for the same page"
    );
    disk.wait().unwrap();
    assert!(matches!(
        first.poll_next(),
        Poll::Ready(Some(Err(Error::Io(_))))
    ));
    assert!(matches!(first.poll_next(), Poll::Ready(None)));
    // The second query tries again. So does a new one.
    let sum = Value::Integer(300 * 301 / 2);
    assert_eq!(second.next().unwrap().unwrap()[0], sum);
    assert_eq!(db.query(sql).unwrap().next().unwrap().unwrap(), [sum]);
}

#[test]
fn a_cursor_can_be_used_again_after_a_failed_read() {
    let (_, disk) = slow_database("async_cursor", &many_tables(1), 9);
    let db = open(&disk, 1);
    let mut cursor = db.table("t1").unwrap();
    // The first move fails at the root, and the others somewhere below it.
    for reads_before in 0..5 {
        let moves = [
            |cursor: &mut TableCursor<'_>| cursor.first(),
            |cursor: &mut TableCursor<'_>| cursor.seek(200),
        ];
        for start in moves {
            disk.set_error_percent(100);
            assert!(matches!(start(&mut cursor), Err(Error::Io(_))));
            assert_eq!(cursor.rowid(), None);
            disk.set_error_percent(0);
            assert!(cursor.seek(100 + reads_before).unwrap());
            assert!(cursor.advance().unwrap());
            assert_eq!(cursor.rowid(), Some(101 + reads_before));
        }
        // A failed move leaves the cursor without a row, so there is no next one.
        disk.set_error_percent(100);
        assert!(cursor.first().is_err());
        disk.set_error_percent(0);
        assert!(!cursor.advance().unwrap());
        assert!(cursor.first().unwrap());
        assert_eq!(cursor.rowid(), Some(1));
        while cursor.rowid() < Some(10 * reads_before) {
            assert!(cursor.advance().unwrap());
        }
    }
}

/// A row on 200 pages does not fit into the cache. So the query must keep the parts that it has.
#[test]
fn a_long_row_does_not_start_again_after_each_wait() {
    let sql = "PRAGMA page_size = 512;
        CREATE TABLE t(a TEXT, b INT, c TEXT);
        INSERT INTO t VALUES (printf('%.100000c', 'x'), 5, 'end'), ('short', 6, 'end'),
            (printf('%.50000c', 'y'), 7, 'end');";
    let (_, disk) = slow_database("async_long", sql, 5);
    let db = open(&disk, 1);
    let queries = ["SELECT length(a), b, c, length(a) FROM t".to_owned()];
    let before = disk.events().len();
    let mut found = Vec::new();
    let waits = run_together(&db, &queries, |_, row| found.push(row)).unwrap();
    let row = |len, b| {
        let len = Value::Integer(len);
        vec![
            len.clone(),
            Value::Integer(b),
            Value::Text("end".into()),
            len,
        ]
    };
    assert_eq!(found, [row(100_000, 5), row(5, 6), row(50_000, 7)]);
    let reads = disk.events().len() - before;
    assert!((290..310).contains(&reads), "{reads} reads");
    // The query has read the header and the list of tables before the scan.
    assert_eq!(waits, reads - 2, "the thread is free during each read");
}

/// A query goes away while it waits. Its page changes, and then another query wants it.
#[test]
fn an_old_read_does_not_come_back_later() {
    for in_transaction in [false, true] {
        let name = format!("async_drop_{in_transaction}");
        let (_, disk) = slow_database(&name, &many_tables(1), 6);
        let mut ours = open(&disk, 5);
        let mut other = open(&disk, 5);
        let sql = "SELECT sum(a) FROM t1";
        let change = "UPDATE t1 SET a = a + 1";
        // The queries stop at different places.
        for pages in 0..40 {
            if in_transaction {
                ours.execute("BEGIN").unwrap();
            }
            let mut rows = ours.query(sql).unwrap();
            for _ in 0..pages {
                assert!(rows.poll_next().is_pending());
                disk.wait().unwrap();
            }
            assert!(rows.poll_next().is_pending());
            assert!(
                matches!(other.checkpoint(), Ok(false)),
                "the query still needs the old pages"
            );
            drop(rows);
            let writer = if in_transaction {
                &mut ours
            } else {
                &mut other
            };
            assert_eq!(writer.execute(change).unwrap(), 300);
            if in_transaction {
                ours.execute("COMMIT").unwrap();
            } else {
                assert!(other.checkpoint().unwrap());
            }
            let sum = ours.query(sql).unwrap().next().unwrap().unwrap();
            let expected = 300 * 301 / 2 + 300 * (pages + 1);
            assert_eq!(sum, [Value::Integer(expected)], "{pages} pages");
        }
    }
}

/// Instructions that are not part of a scan wait on the spot. They must give the same results.
#[test]
fn everything_else_also_works_on_a_slow_disk() {
    let long_text = format!(
        "UPDATE t1 SET b = '{}' || id WHERE id % 50 = 0",
        "z".repeat(900)
    );
    let changes = [
        "CREATE INDEX by_b ON t1(b)",
        "CREATE UNIQUE INDEX by_a ON t2(a, b)",
        &long_text,
        "DELETE FROM t2 WHERE id > 100 AND id < 200",
        "INSERT INTO t2(a, b) SELECT a, b FROM t1 WHERE id < 20",
        "ANALYZE",
        "BEGIN",
        "DELETE FROM t1 WHERE id = 7",
        "ROLLBACK",
        "DROP INDEX by_b",
    ];
    let queries = [
        "SELECT id, a, b FROM t1",
        "SELECT a FROM t2 WHERE a = 120",
        "SELECT id FROM t1 WHERE id = 7",
        "SELECT b FROM t1 WHERE b > 'row 5' ORDER BY b LIMIT 20",
        "SELECT count(*), min(b), max(length(b)) FROM t1 GROUP BY a % 7 ORDER BY a % 7",
        "SELECT t1.id, t2.b FROM t1 JOIN t2 ON t2.a = t1.a WHERE t1.id < 50",
        "SELECT name, sql FROM sqlite_schema",
    ];
    let sql = many_tables(2);
    let (_, slow) = slow_database("async_other", &sql, 8);
    let fast = MemoryDisk::with_database(TempDb::create("async_other_fast", &sql).read());
    let mut slow = open(&slow, 3);
    let mut fast = Database::new(Pager::new(Box::new(fast)).unwrap()).unwrap();
    let all = |db: &Database, sql| {
        let rows = db.query(sql).unwrap();
        rows.collect::<literust::Result<Vec<_>>>().unwrap()
    };
    for change in changes {
        assert_eq!(slow.execute(change).unwrap(), fast.execute(change).unwrap());
        for query in queries {
            assert_eq!(
                all(&slow, query),
                all(&fast, query),
                "{query}\nafter {change}"
            );
        }
    }
}

#[test]
fn waiting_for_nothing_does_not_take_forever() {
    let file = TempDb::create(
        "async_nothing",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1)",
    );
    let db = Database::open(file.path()).unwrap();
    db.wait(); // no query has to wait, so this returns at once
    // An ordinary file never lets a query wait.
    let mut rows = db.query("SELECT a FROM t").unwrap();
    assert!(matches!(rows.poll_next(), Poll::Ready(Some(Ok(_)))));

    let (_, disk) = slow_database("async_nothing_slow", &many_tables(1), 1);
    assert_eq!(disk.wait().unwrap_err().to_string(), "no read is running");
    // The read of another connection is none of our business.
    let (db, other) = (open(&disk, 10), open(&disk, 10));
    let mut rows = other.query("SELECT id FROM t1").unwrap();
    assert!(rows.poll_next().is_pending());
    let time = disk.now();
    db.wait();
    assert_eq!(disk.now(), time);
    other.wait();
    assert!(disk.now() > time);
}

/// Two thousand reads that start together cannot all end at different times.
#[test]
fn reads_that_end_at_the_same_time_both_end() {
    let disk = SimulatedDisk::new(Box::new(MemoryDisk::default()), 1);
    let mut file = disk.create(FileName::Database).unwrap();
    file.set_size(512).unwrap();
    let reads: Vec<Completion> = (0..2000).map(|_| file.start_read(0, 512)).collect();
    for _ in &reads {
        disk.wait().unwrap();
    }
    assert!(reads.iter().all(|read| read.poll().is_ready()));
    let times: HashSet<Duration> = disk.events().iter().map(|event| event.time).collect();
    assert!(times.len() < reads.len());
}

#[test]
fn a_slow_disk_only_changes_the_reads() {
    let changes = |disk: &TestDisk, slow: Box<dyn Disk>| {
        let mut db = Database::new(Pager::new(slow).unwrap()).unwrap();
        db.execute("INSERT INTO t1(a) VALUES (1); DELETE FROM t1 WHERE id < 50")
            .unwrap();
        assert!(db.checkpoint().unwrap());
        // The salt of the log is random, so its bytes are always different.
        let without_bytes = |(name, operation)| match operation {
            Operation::Write { offset, bytes } => (name, "write", offset, bytes.len()),
            Operation::SetSize(size) => (name, "size", size, 0),
            Operation::Sync => (name, "sync", 0, 0),
        };
        let operations = disk.operations().into_iter();
        operations.map(without_bytes).collect::<Vec<_>>()
    };
    let (files, _) = slow_database("async_changes", &many_tables(1), 1);
    let bytes = files.read(FileName::Database);
    let fast = TestDisk::with_database(bytes.clone());
    let slow = TestDisk::with_database(bytes);
    let simulated = SimulatedDisk::new(Box::new(slow.clone()), 1);
    assert_eq!(
        changes(&fast, Box::new(fast.clone())),
        changes(&slow, Box::new(simulated.clone()))
    );
    slow.make_read_only();
    let file = simulated.open(FileName::Database).unwrap().unwrap();
    assert!(file.is_read_only());
}

#[test]
fn a_closed_file_gives_its_lock_back_before_its_reads_end() {
    let disk = SimulatedDisk::new(Box::new(MemoryDisk::default()), 1);
    let mut file = disk.create(FileName::Database).unwrap();
    file.set_size(512).unwrap();
    assert!(file.try_lock(Lock::Exclusive).unwrap());
    let read = file.start_read(0, 512);
    drop(file);

    let mut same_file = disk.open(FileName::Database).unwrap().unwrap();
    assert!(same_file.try_lock(Lock::Exclusive).unwrap());
    disk.wait().unwrap();
    assert!(read.poll().is_pending(), "nobody is there for the bytes");
    assert_eq!(disk.events(), []);
}

/// If a disk forgets a read, the program must not wait for it forever.
#[test]
fn a_lost_read_is_an_error() {
    let (files, _) = slow_database("async_lost", &many_tables(1), 1);
    let disk = TestDisk::with_database(files.read(FileName::Database));
    let pager = Pager::new(Box::new(disk.clone())).unwrap();
    let mut db = Database::new(pager).unwrap();
    // Now the page with the list of tables is in memory, but the start of the table is not.
    db.execute("BEGIN; INSERT INTO t1(a) VALUES (1)").unwrap();
    let mut rows = db.query("SELECT id FROM t1").unwrap();
    disk.lose_reads(true);
    assert!(rows.poll_next().is_pending());
    assert!(matches!(rows.next(), Some(Err(Error::Io(_)))));
    assert!(rows.next().is_none(), "the query is over after an error");
    drop(rows);
    let result = db.execute("UPDATE t1 SET a = 0");
    assert!(matches!(result, Err(Error::Io(_))));

    disk.lose_reads(false);
    let db = Database::new(Pager::new(Box::new(disk.clone())).unwrap()).unwrap();
    let mut cursor = db.table("t1").unwrap();
    assert!(cursor.seek(5).unwrap());
    disk.lose_reads(true);
    while let Ok(is_row) = cursor.advance() {
        assert!(is_row);
    }
    disk.lose_reads(false);
    assert!(cursor.first().unwrap());
    assert_eq!(cursor.rowid(), Some(1));
}

/// The salt of the log and the search for a free rowid need random numbers.
#[test]
fn a_seed_also_decides_about_random_numbers_in_the_files() {
    let run = |seed| {
        let files = MemoryDisk::with_database(TempDb::create("async_random", START).read());
        let mut db = open(&SimulatedDisk::new(Box::new(files.clone()), seed), 10);
        db.execute("INSERT INTO t(id) VALUES (9223372036854775807); INSERT INTO t(a) VALUES (1)")
            .unwrap();
        let mut rows = db.query("SELECT min(id) FROM t").unwrap();
        let rowid = rows.next().unwrap().unwrap().remove(0);
        (files.read(FileName::Log)[16..24].to_vec(), rowid)
    };
    let ((salt, rowid), (other_salt, other_rowid)) = (run(1), run(2));
    assert_eq!(run(1), (salt.clone(), rowid.clone()));
    assert_ne!(salt, other_salt);
    assert_ne!(rowid, other_rowid);
}

/// The rows that a table must have: the id, and then `a` and `b`.
type Model = BTreeMap<i64, (i64, String)>;

const START: &str = "PRAGMA page_size = 512; PRAGMA journal_mode = WAL;
    CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT);
    CREATE INDEX by_a ON t(a);";

/// A query, and a second way to calculate its result.
type Question = (&'static str, fn(&Model) -> Vec<ResultRow>);

const QUESTIONS: [Question; 5] = [
    ("SELECT id, a, b FROM t", |model| {
        let rows = model.iter();
        rows.map(|(id, (a, b))| vec![integer(*id), integer(*a), Value::Text(b.clone())])
            .collect()
    }),
    ("SELECT count(*), total(a) FROM t", |model| {
        #[expect(clippy::cast_precision_loss, reason = "the numbers are small")]
        let total = model.values().map(|(a, _)| *a as f64).sum();
        vec![vec![integer(model.len()), Value::Real(total)]]
    }),
    ("SELECT id FROM t WHERE length(b) > 20", |model| {
        let long = model.iter().filter(|(_, (_, b))| b.len() > 20);
        long.map(|(id, _)| vec![integer(*id)]).collect()
    }),
    ("SELECT b, id FROM t ORDER BY b DESC, id", |model| {
        let mut rows: Vec<_> = model.iter().map(|(id, (_, b))| (b, id)).collect();
        rows.sort_by(|(b1, id1), (b2, id2)| b2.cmp(b1).then(id1.cmp(id2)));
        let rows = rows.into_iter();
        rows.map(|(b, id)| vec![Value::Text(b.clone()), integer(*id)])
            .collect()
    }),
    // The search in the inner loop waits on the spot, while other scans have running reads.
    (
        "SELECT x.id FROM t x CROSS JOIN t y ON y.id = x.a WHERE x.b > ''",
        |model| {
            let found = model.iter().filter(|(_, (a, _))| model.contains_key(a));
            found.map(|(id, _)| vec![integer(*id)]).collect()
        },
    ),
];

fn integer(number: impl TryInto<i64>) -> Value {
    Value::Integer(number.try_into().ok().unwrap())
}

struct RunningQuery<'db> {
    reader: usize,
    rows: Rows<'db>,
    found: Vec<ResultRow>,
    expected: Vec<ResultRow>,
}

impl RunningQuery<'_> {
    /// Takes up to `count` rows. Returns [`Poll::Ready`] when the query is over.
    fn go_on(&mut self, count: usize) -> Poll<literust::Result<()>> {
        for _ in 0..count {
            match ready!(self.rows.poll_next()) {
                Some(row) => self.found.push(row?),
                None => return Poll::Ready(Ok(())),
            }
        }
        Poll::Pending
    }
}

/// Shows how to repeat a failed simulation.
struct ShowSeed(u64);

impl Drop for ShowSeed {
    fn drop(&mut self) {
        if thread::panicking() {
            let seed = self.0;
            eprintln!("repeat it with SEED={seed} cargo test random_simulations");
        }
    }
}

/// What one simulation did. Two runs with one seed must be equal.
#[derive(Debug, PartialEq)]
struct Outcome {
    events: Vec<ReadEvent>,
    log: Vec<String>,
    files: [Vec<u8>; 2],
}

/// Lets readers and writers take turns, and compares each query with the model.
#[expect(
    clippy::too_many_lines,
    reason = "it is one loop with one arm for each action"
)]
fn simulate(start: &[u8], seed: u64) -> Outcome {
    const READERS: usize = 3;
    let _show_seed = ShowSeed(seed);
    let mut rng = Rng(seed);
    let files = MemoryDisk::with_database(start.to_vec());
    let disk = SimulatedDisk::new(Box::new(files.clone()), rng.next());

    let readers: Vec<Database> = (0..READERS)
        .map(|_| open(&disk, 1 + rng.below(20)))
        .collect();
    let mut writers: Vec<Database> = (0..2).map(|_| open(&disk, 1 + rng.below(20))).collect();
    let mut committed = Model::new();
    let mut in_transaction = [false; 2];
    // The state that a writer sees, if it has changed something in its transaction.
    let mut uncommitted: [Option<Model>; 2] = [None, None];
    // The state that a reader sees while it has queries.
    let mut snapshots: [Model; READERS] = Default::default();
    let mut running: Vec<RunningQuery<'_>> = Vec::new();
    let mut log = Vec::new();

    // The table starts with some pages.
    change(&mut writers[0], &mut committed, &mut rng, 150).unwrap();
    let error_percent = [0, 0, 1, 5][rng.below(4)];
    disk.set_error_percent(error_percent);
    let allows_errors = |err: &Error| error_percent > 0 && matches!(err, Error::Io(_));

    for _ in 0..600 {
        match rng.below(20) {
            0..=1 if running.len() < 8 => {
                let reader = rng.below(READERS);
                let (sql, answer) = QUESTIONS[rng.below(QUESTIONS.len())];
                if !running.iter().any(|query| query.reader == reader) {
                    snapshots[reader].clone_from(&committed);
                }
                match readers[reader].query(sql) {
                    Ok(rows) => running.push(RunningQuery {
                        reader,
                        rows,
                        found: Vec::new(),
                        expected: answer(&snapshots[reader]),
                    }),
                    Err(err) => assert!(allows_errors(&err), "{err}"),
                }
            }
            2..=9 if !running.is_empty() => {
                let i = rng.below(running.len());
                if let Poll::Ready(result) = running[i].go_on(rng.below(100)) {
                    let query = running.swap_remove(i);
                    match result {
                        Ok(()) => assert_eq!(query.found, query.expected),
                        Err(ref err) => assert!(allows_errors(err), "{err}"),
                    }
                    log.push(format!("reader {}: {result:?}", query.reader));
                }
            }
            10..=15 => {
                for _ in 0..=rng.below(10) {
                    readers[rng.below(READERS)].wait();
                }
            }
            16 if !running.is_empty() && rng.below(3) == 0 => {
                running.swap_remove(rng.below(running.len()));
                log.push("a query goes away".to_owned());
            }
            17 => {
                let i = rng.below(2);
                let is_new = writers[i].execute("BEGIN").is_ok();
                assert_eq!(is_new, !in_transaction[i]);
                in_transaction[i] = true;
            }
            18 => {
                let i = rng.below(2);
                let count = 1 + rng.below(10);
                let mut model = uncommitted[i].clone().unwrap_or_else(|| committed.clone());
                let result = change(&mut writers[i], &mut model, &mut rng, count);
                log.push(format!("writer {i}: {result:?}"));
                match result {
                    Ok(_) if in_transaction[i] => uncommitted[i] = Some(model),
                    Ok(_) => committed = model,
                    Err(Error::Locked) => assert!(in_transaction[1 - i], "nobody else writes"),
                    Err(err) => assert!(allows_errors(&err), "{err}"),
                }
            }
            _ => {
                let i = rng.below(2);
                let end = ["COMMIT", "ROLLBACK", ""][rng.below(3)];
                if end.is_empty() {
                    let result = writers[i].checkpoint();
                    if matches!(result, Ok(true)) {
                        assert!(running.is_empty(), "a query still needs the old pages");
                    }
                    log.push(format!("writer {i}: checkpoint {result:?}"));
                } else {
                    let result = writers[i].execute(end);
                    log.push(format!("writer {i}: {end} {result:?}"));
                    in_transaction[i] = false;
                    let model = uncommitted[i].take();
                    if let (Ok(_), "COMMIT", Some(model)) = (result, end, model) {
                        committed = model;
                    }
                }
            }
        }
    }

    disk.set_error_percent(0);
    for query in running {
        match query.rows.collect::<literust::Result<Vec<_>>>() {
            Ok(rest) => assert_eq!([query.found, rest].concat(), query.expected),
            // A read that has started before can still fail.
            Err(err) => assert!(allows_errors(&err), "{err}"),
        }
    }
    let log_file = files.read(FileName::Log); // the checkpoint makes it empty
    drop((readers, writers));
    assert!(open(&disk, 10).checkpoint().unwrap(), "nobody else is here");
    let result = TempDb::new(&format!("simulation_{seed}_result"));
    result.write(&files.read(FileName::Database));
    assert_healthy(&result);
    let rows = sqlite_rows(&result.connect(), "SELECT id, id, a, b FROM t", []);
    let rows: Vec<ResultRow> = rows.into_iter().map(|(_, values)| values).collect();
    assert_eq!(rows, QUESTIONS[0].1(&committed));
    Outcome {
        events: disk.events(),
        log,
        files: [files.read(FileName::Database), log_file],
    }
}

/// Runs one random statement, and does the same with the model if it works.
fn change(
    db: &mut Database,
    model: &mut Model,
    rng: &mut Rng,
    count: usize,
) -> literust::Result<u64> {
    let first = i64::try_from(rng.below(200)).unwrap();
    let last = first + i64::try_from(count).unwrap();
    let mut new = model.clone();
    let sql = match rng.below(if model.is_empty() { 1 } else { 4 }) {
        0 | 1 => {
            let mut rows = Vec::new();
            for id in first..last {
                let a = i64::from(rng.next_u32() % 300);
                let len = if rng.below(10) == 0 { 2000 } else { 30 };
                let b = format!("{} {}", rng.below(1000), "x".repeat(rng.below(len)));
                rows.push(format!("({id}, {a}, '{b}')"));
                new.insert(id, (a, b));
            }
            format!("INSERT OR REPLACE INTO t VALUES {}", rows.join(", "))
        }
        2 => {
            for (_, (a, _)) in new.range_mut(first..last) {
                *a += 1;
            }
            format!("UPDATE t SET a = a + 1 WHERE id >= {first} AND id < {last}")
        }
        _ => {
            new.retain(|id, _| !(first..last).contains(id));
            format!("DELETE FROM t WHERE id >= {first} AND id < {last}")
        }
    };
    let changed = db.execute(&sql)?;
    *model = new;
    Ok(changed)
}

/// `SEED=5` repeats one simulation, and `SIMULATIONS=10000` runs more of them.
#[test]
fn random_simulations_find_no_wrong_row() {
    let variable = |name| env::var(name).ok().map(|text| text.parse().unwrap());
    let seeds = match variable("SEED") {
        Some(seed) => seed..seed + 1,
        None => 0..variable("SIMULATIONS").unwrap_or(60),
    };
    let start = TempDb::create("simulation", START).read();
    let mut finished = 0;
    let mut slept = Duration::ZERO;
    for seed in seeds {
        let outcome = simulate(&start, seed);
        let is_end = |line: &&String| line.starts_with("reader") && line.ends_with("Ok(())");
        finished += outcome.log.iter().filter(is_end).count();
        slept += outcome.events.last().unwrap().time;
        if seed % 10 == 0 {
            assert!(
                outcome == simulate(&start, seed),
                "seed {seed} gave two different runs"
            );
        }
    }
    println!("{finished} queries finished, after {slept:?} of simulated time");
}
