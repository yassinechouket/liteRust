//! Measures many threads that change rows of one table at the same time.
//!
//! Run it with `cargo bench --bench writers`. It needs about three minutes, and prints the
//! tables of `docs/benchmarks/step-12-concurrent-writers.md`.
//!
//! Every thread has its own connection, and adds 1 to rows until the time is over. At the end,
//! the sum of all rows must be the number of commits, so no change is lost.

mod common;

use std::fs::File;
use std::io::Write;
use std::iter;
use std::path::Path;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use common::{Engine, LiteRust, Sqlite, TempDir};
use literust::{Database, VersionStore};

const ROUNDS: usize = 7;
/// How long each round of each engine lasts.
const TIME: Duration = Duration::from_millis(500);
const ROWS: u64 = 10_000;
/// How many milliseconds a thread waits if the database is locked, before it tries again.
///
/// These are the numbers of SQLite. It can wait on its own, but liteRust cannot. So the benchmark
/// does it for both, and nobody waits longer than the round.
const DELAYS: [u64; 11] = [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50];

/// Who can write.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    /// SQLite with a log. One connection writes, and the others wait for the lock.
    Sqlite,
    /// liteRust without a version store, with the same rule.
    OneWriter,
    /// liteRust with a version store.
    ManyWriters,
}

const WAYS: [Way; 3] = [Way::Sqlite, Way::OneWriter, Way::ManyWriters];

/// What the threads do.
#[derive(Clone, Copy)]
struct Task {
    /// The statement that changes the row `{id}`.
    sql: &'static str,
    /// The number of rows that all threads choose from. With `None`, each thread has its own rows.
    shared_rows: Option<u64>,
}

/// What the threads of one round have done.
#[derive(Default)]
struct Work {
    commits: u64,
    conflicts: u64,
    /// The time until the last commit.
    time: Duration,
}

/// One row of a table, with a result for each round.
struct Row {
    name: u64,
    threads: u64,
    task: Task,
    speeds: [Vec<f64>; WAYS.len()],
    conflicts: Vec<f64>,
}

impl Row {
    fn new(name: u64, threads: u64, task: Task) -> Self {
        Self {
            name,
            threads,
            task,
            speeds: [const { Vec::new() }; WAYS.len()],
            conflicts: Vec::new(),
        }
    }
}

fn main() {
    let dir = TempDir::new();
    let from = dir.join("rows.db");
    fill(&from);

    let by_id = "UPDATE rows SET n = n + 1 WHERE id = {id}";
    let by_name = "UPDATE rows SET n = n + 1 WHERE name = 'row {id}'";
    let own_rows = |sql| {
        let shared_rows = None;
        [1, 4, 8, 16].map(|count| Row::new(count, count, Task { sql, shared_rows }))
    };
    let shared_rows = [1, 10, 100, 1000].map(|rows| {
        let (sql, shared_rows) = (by_id, Some(rows));
        Row::new(rows, 8, Task { sql, shared_rows })
    });
    let mut tables = [
        ("Threads that find their own rows by id", own_rows(by_id)),
        (
            "Threads that search the whole table for their own rows",
            own_rows(by_name),
        ),
        ("Rows that 8 threads choose from", shared_rows),
    ];

    let mut disk = Disk::new(&dir);
    let mut syncs = Vec::new();
    // Each round has all rows of all tables. So if something disturbs the computer for a while, it
    // changes only one result of a row, and not the median.
    for round in 0..ROUNDS {
        syncs.push(disk.syncs_per_second());
        for row in tables.iter_mut().flat_map(|(_, rows)| rows) {
            for i in 0..WAYS.len() {
                // Another one starts each time.
                let i = (i + round) % WAYS.len();
                disk.wait_until_fast();
                let work = run(&dir, &from, WAYS[i], row.threads, row.task);
                row.speeds[i].push(per_second(work.commits, work.time));
                if WAYS[i] == Way::ManyWriters {
                    row.conflicts.push(ratio(work.conflicts, work.commits));
                }
            }
        }
    }

    println!("Commits per second, median of {ROUNDS} rounds");
    println!(
        "One thread without a database, which appends 40 bytes and then syncs: {}",
        show(&mut syncs)
    );
    for (title, rows) in tables {
        println!(
            "\n| {title} | SQLite | liteRust, one writer | liteRust, many writers | Conflicts for each commit |\n\
            |---|---|---|---|---|"
        );
        for mut row in rows {
            let [sqlite, one, many] = row.speeds.map(|mut speeds| show(&mut speeds));
            row.conflicts.sort_by(f64::total_cmp);
            let conflicts = row.conflicts[ROUNDS / 2];
            println!(
                "| {} | {sqlite} | {one} | {many} | {conflicts:.2} |",
                row.name
            );
        }
    }
}

fn fill(path: &Path) {
    let mut db = Sqlite::open(path);
    db.change(&format!(
        "PRAGMA journal_mode = wal;
        CREATE TABLE rows(id INTEGER PRIMARY KEY, name TEXT, n INT);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {ROWS})
        INSERT INTO rows SELECT i, 'row ' || i, 0 FROM n"
    ));
}

/// Writes to the disk without a database.
///
/// The file grows with each write, like a log. To overwrite the same place again and again would
/// be slower.
struct Disk {
    file: File,
    /// The shortest time for [`Disk::PROBE`] syncs.
    fastest: Duration,
}

impl Disk {
    const PROBE: u64 = 20;

    fn new(dir: &TempDir) -> Self {
        let file = File::create(dir.join("sync")).unwrap();
        let fastest = Duration::MAX;
        Self { file, fastest }
    }

    fn sync(&mut self) {
        self.file.write_all(&[1; 40]).unwrap();
        self.file.sync_data().unwrap();
    }

    /// One thread cannot commit more often than this.
    fn syncs_per_second(&mut self) -> f64 {
        self.wait_until_fast();
        let (start, mut count) = (Instant::now(), 0);
        while start.elapsed() < TIME {
            self.sync();
            count += 1;
        }
        per_second(count, start.elapsed())
    }

    /// Waits while the disk is much slower than before, but not longer than about 30 seconds.
    ///
    /// After some ten thousand syncs, an SSD can be slow for many seconds, also without a
    /// database. Then every way would only show how slow the disk is.
    fn wait_until_fast(&mut self) {
        for _ in 0..60 {
            let start = Instant::now();
            (0..Self::PROBE).for_each(|_| self.sync());
            let time = start.elapsed();
            self.fastest = self.fastest.min(time);
            if time < self.fastest * 3 {
                return;
            }
            thread::sleep(Duration::from_millis(500));
        }
    }
}

fn run(dir: &TempDir, from: &Path, way: Way, threads: u64, task: Task) -> Work {
    let path = dir.copy(from, "writers.db");
    let store = Arc::new(VersionStore::default());
    let round = Round {
        begin: match way {
            Way::ManyWriters => "BEGIN CONCURRENT",
            _ => "BEGIN IMMEDIATE",
        },
        threads,
        task,
        ready: Barrier::new(usize::try_from(threads).unwrap()),
    };
    let start = &|thread| match way {
        Way::Sqlite => {
            let mut db = Sqlite::open(&path);
            // A commit must survive a power cut, as in liteRust.
            db.change("PRAGMA synchronous = full; PRAGMA busy_timeout = 0");
            round.work(&mut db, thread)
        }
        Way::OneWriter => round.work(&mut LiteRust::open(&path), thread),
        Way::ManyWriters => {
            let db = Database::open_shared(&path, &store).unwrap();
            round.work(&mut LiteRust(db), thread)
        }
    };
    let all = thread::scope(|scope| {
        let running: Vec<_> = (0..threads)
            .map(|thread| scope.spawn(move || start(thread)))
            .collect();
        let mut all = Work {
            time: TIME,
            ..Work::default()
        };
        for thread in running {
            let one = thread.join().unwrap();
            all.commits += one.commits;
            all.conflicts += one.conflicts;
            all.time = all.time.max(one.time);
        }
        all
    });
    check(&path, all.commits);
    all
}

/// What all threads of one round know.
struct Round {
    begin: &'static str,
    threads: u64,
    task: Task,
    ready: Barrier,
}

impl Round {
    /// Changes rows until the time is over.
    fn work(&self, engine: &mut impl Engine, thread: u64) -> Work {
        let mut work = Work::default();
        let mut random = thread + 1;
        engine.read("SELECT sum(n) FROM rows"); // fills the cache
        self.ready.wait();
        let start = Instant::now();
        while start.elapsed() < TIME {
            random = random
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let row = random >> 33;
            let id = match self.task.shared_rows {
                Some(rows) => row % rows,
                None => row % (ROWS / self.threads) * self.threads + thread,
            };
            let sql = self.task.sql.replace("{id}", &(id + 1).to_string());
            let sql = format!("{}; {sql}; COMMIT", self.begin);
            let mut delays = DELAYS.iter().chain(iter::repeat(&100));
            // Who still waits at the end gives up. Otherwise, the result would mostly show how long
            // the last one sleeps.
            while start.elapsed() < TIME {
                let Err(error) = engine.try_change(&sql) else {
                    work.commits += 1;
                    work.time = start.elapsed();
                    break;
                };
                if error.contains("locked") {
                    let delay = delays.next().expect("they never end");
                    thread::sleep(Duration::from_millis(*delay));
                } else {
                    assert!(error.contains("changed the same row"), "{error}");
                    work.conflicts += 1;
                }
            }
        }
        work
    }
}

/// SQLite must find every commit in the file.
fn check(path: &Path, commits: u64) {
    let db = Sqlite::open(path);
    let sum: i64 =
        db.0.query_row("SELECT sum(n) FROM rows", [], |row| row.get(0))
            .unwrap();
    assert_eq!(sum.cast_unsigned(), commits);
}

fn ratio(part: u64, whole: u64) -> f64 {
    let small = |n: u64| f64::from(u32::try_from(n).unwrap());
    small(part) / small(whole)
}

fn per_second(count: u64, time: Duration) -> f64 {
    ratio(count, 1) / time.as_secs_f64()
}

/// Formats the median and the range.
fn show(speeds: &mut [f64]) -> String {
    speeds.sort_by(f64::total_cmp);
    let [low, middle, high] = [speeds[0], speeds[ROUNDS / 2], speeds[ROUNDS - 1]];
    format!("{middle:.0} ({low:.0} to {high:.0})")
}
