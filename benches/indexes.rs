//! Measures what an index saves in searches, and what it costs in changes.
//!
//! Run it with `cargo bench`. It needs about three minutes and prints the tables of
//! `docs/BENCHMARKS.md`. `cargo bench -- searches` and `cargo bench -- changes` run one half. SQLite does the same work on a copy of the same file, with a cache of
//! nearly the same size. Every answer of the two engines is compared, so a fast but wrong run
//! stops the program.

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fs, process};

use literust::format::header::PageSize;
use literust::pager::Pager;
use literust::{Database, Value};
use rusqlite::Connection;
use rusqlite::types::ValueRef;

const PEOPLE: u32 = 50_000;
/// Both engines do each task this many times, in turns. The tables show the median.
const ROUNDS: usize = 7;

const TABLE: &str = "(id INTEGER PRIMARY KEY, name TEXT, city TEXT, note TEXT)";
const INDEXES: [&str; 3] = [
    "CREATE INDEX by_name ON people(name)",
    "CREATE INDEX by_city ON people(city, name)",
    "CREATE INDEX by_note ON people(note, name)",
];

/// The two things that a program does with a database.
trait Engine {
    fn open(path: &Path) -> Self;
    fn change(&mut self, sql: &str);
    /// Returns the number of rows, and a checksum of their values.
    fn read(&self, sql: &str) -> (usize, u64);
}

struct LiteRust(Database);

impl Engine for LiteRust {
    fn open(path: &Path) -> Self {
        Self(Database::open(path).unwrap())
    }

    fn change(&mut self, sql: &str) {
        self.0.execute(sql).unwrap();
    }

    fn read(&self, sql: &str) -> (usize, u64) {
        let mut result = (0, 0);
        for row in self.0.query(sql).unwrap() {
            result.0 += 1;
            for value in row.unwrap() {
                add(
                    &mut result.1,
                    match &value {
                        Value::Text(text) => text.as_bytes(),
                        other => panic!("unexpected value {other:?}"),
                    },
                );
            }
        }
        result
    }
}

struct Sqlite(Connection);

impl Engine for Sqlite {
    fn open(path: &Path) -> Self {
        Self(Connection::open(path).unwrap())
    }

    fn change(&mut self, sql: &str) {
        self.0.execute_batch(sql).unwrap();
    }

    fn read(&self, sql: &str) -> (usize, u64) {
        let mut result = (0, 0);
        // liteRust has no prepared statements, so SQLite compiles each query again too.
        let mut statement = self.0.prepare(sql).unwrap();
        let columns = statement.column_count();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            result.0 += 1;
            for column in 0..columns {
                match row.get_ref(column).unwrap() {
                    ValueRef::Text(text) => add(&mut result.1, text),
                    other => panic!("unexpected value {other:?}"),
                }
            }
        }
        result
    }
}

/// Adds a text to a checksum that does not depend on the order of the rows.
fn add(sum: &mut u64, text: &[u8]) {
    let hash = text.iter().fold(17_u64, |hash, byte| {
        hash.wrapping_mul(31).wrapping_add(u64::from(*byte))
    });
    *sum = sum.wrapping_add(hash);
}

/// The times of all rounds for one engine.
struct Times(Vec<Duration>);

impl Times {
    /// Formats the median and the range, for one of `count` operations.
    fn show(&mut self, count: u32) -> String {
        self.0.sort_unstable();
        let time = |round: usize| self.0[round].as_secs_f64() * 1e6 / f64::from(count);
        let [low, middle, high] = [0, ROUNDS / 2, ROUNDS - 1].map(time);
        let (scale, unit) = if middle >= 1000.0 {
            (1000.0, "ms")
        } else {
            (1.0, "µs")
        };
        let [low, middle, high] = [low, middle, high].map(|time| time / scale);
        format!("{middle:.1} {unit} ({low:.1} to {high:.1})")
    }
}

/// Runs both engines in turns, and prints a row of a table.
fn compare<T: PartialEq + std::fmt::Debug>(
    name: &str,
    count: u32,
    mut ours: impl FnMut() -> (Duration, T),
    mut theirs: impl FnMut() -> (Duration, T),
) {
    let (mut our_times, mut their_times) = (Vec::new(), Vec::new());
    for round in 0..ROUNDS {
        // Whoever comes second could find a warmer processor, so they take turns.
        let ((our_time, our_result), (their_time, their_result)) = if round % 2 == 0 {
            let first = ours();
            (first, theirs())
        } else {
            let first = theirs();
            (ours(), first)
        };
        assert_eq!(our_result, their_result, "{name}");
        our_times.push(our_time);
        their_times.push(their_time);
    }
    let (ours, theirs) = (Times(our_times).show(count), Times(their_times).show(count));
    println!("| {name} | {ours} | {theirs} |");
}

fn timed<T>(work: impl FnOnce() -> T) -> (Duration, T) {
    let start = Instant::now();
    let result = black_box(work());
    (start.elapsed(), result)
}

/// A directory that disappears at the end.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = env::temp_dir().join(format!("literust-bench-{}", process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// Returns a copy of a database, so that two engines never share a file.
    fn copy(&self, from: &Path, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::copy(from, &path).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn main() {
    let dir = TempDir::new();
    let source = dir.0.join("source.db");
    fill(&source);
    // Cargo adds an argument of its own, which starts with `--`.
    let part = env::args().skip(1).find(|arg| !arg.starts_with("--"));
    let wants = |name: &str| part.as_deref().is_none_or(|part| part == name);
    if wants("searches") {
        searches(&dir, &source);
    }
    if wants("changes") {
        loads(&dir, &source);
        index_creation(&dir, &source);
    }
}

/// Creates the table of lesson 9. The names are in a mixed order.
fn fill(path: &Path) {
    Pager::create_file(path, PageSize::DEFAULT).unwrap();
    let mut db = Database::open(path).unwrap();
    db.execute(&format!("CREATE TABLE people{TABLE}; BEGIN"))
        .unwrap();
    let note = "some longer text ".repeat(4);
    for id in 1..=PEOPLE {
        let name = id * 7919 % PEOPLE;
        let city = u64::from(id) * u64::from(id) % 200;
        db.execute(&format!(
            "INSERT INTO people VALUES ({id}, 'person {name:05}', 'city {city}', '{note}')"
        ))
        .unwrap();
    }
    db.execute("COMMIT").unwrap();
}

fn searches(dir: &TempDir, source: &Path) {
    let indexed = dir.0.join("indexed.db");
    fs::copy(source, &indexed).unwrap();
    LiteRust::open(&indexed).change(INDEXES[0]);

    println!("\n| Search in 50,000 rows | Pages | liteRust | SQLite |");
    println!("|---|---|---|---|");
    let one = |i: u32| {
        let name = i * 1237 % PEOPLE;
        format!("SELECT note FROM people WHERE name = 'person {name:05}'")
    };
    let by_id = |i: u32| {
        let id = i * 1237 % PEOPLE + 1;
        format!("SELECT note FROM people WHERE id = {id}")
    };
    let one_percent = |i: u32| {
        let from = i * 1237 % (PEOPLE - 500);
        let to = from + 500;
        format!(
            "SELECT note FROM people WHERE name >= 'person {from:05}' AND name < 'person {to:05}'"
        )
    };
    let most = |_| "SELECT note FROM people WHERE name > 'person 1'".to_owned();
    let (alone, begin) = ("", "BEGIN");
    search(dir, "One name, no index", source, alone, 10, one);
    search(dir, "One name, index", &indexed, alone, 2000, one);
    search(dir, "One id", source, alone, 2000, by_id);
    // The locks and the checks of the file happen only once here.
    search(dir, "One name, index, `BEGIN`", &indexed, begin, 2000, one);
    search(dir, "One id, `BEGIN`", source, begin, 2000, by_id);
    search(dir, "500 names, no index", source, alone, 10, one_percent);
    search(dir, "500 names, index", &indexed, alone, 100, one_percent);
    search(dir, "40,000 names, no index", source, alone, 5, most);
    search(dir, "40,000 names, index", &indexed, alone, 5, most);
}

fn search(
    dir: &TempDir,
    name: &str,
    path: &Path,
    start: &str,
    count: u32,
    sql: impl Fn(u32) -> String,
) {
    let mut ours = LiteRust::open(&dir.copy(path, "ours.db"));
    let mut theirs = Sqlite::open(&dir.copy(path, "theirs.db"));
    // A program that has saved something has a log, and each query must look into it.
    for sql in ["CREATE TABLE used(a)", start] {
        ours.change(sql);
        theirs.change(sql);
    }
    let pages = |db: &LiteRust| {
        let stats = db.0.cache_stats();
        stats.hits + stats.misses
    };
    ours.read(&sql(0));
    let before = pages(&ours);
    ours.read(&sql(0));
    let name = format!("{name} | {}", pages(&ours) - before);

    let queries: Vec<String> = (0..count).map(sql).collect();
    compare(
        &name,
        count,
        || timed(|| read_all(&ours, &queries)),
        || timed(|| read_all(&theirs, &queries)),
    );
}

fn read_all(engine: &impl Engine, queries: &[String]) -> (usize, u64) {
    let mut sum = (0, 0_u64);
    for sql in queries {
        let (rows, checksum) = engine.read(sql);
        assert!(rows > 0, "{sql}");
        sum = (sum.0 + rows, sum.1.wrapping_add(checksum));
    }
    sum
}

/// Fills a table in one transaction. The time is for one row.
fn loads(dir: &TempDir, source: &Path) {
    println!("\n| Insert 50,000 rows | liteRust, each row | SQLite, each row |");
    println!("|---|---|---|");
    // The rows come from another table, so we measure the trees and not the parser. The
    // condition stops SQLite from copying whole records without a look at them.
    let mut setup = format!("ALTER TABLE people RENAME TO old; CREATE TABLE people{TABLE};");
    for count in 0..=INDEXES.len() {
        let path = dir.copy(source, "empty.db");
        Sqlite::open(&path).change(&setup);
        let insert = "INSERT INTO people SELECT * FROM old WHERE id > 0";
        let check = "SELECT name, city, note FROM people WHERE id > 0";
        let name = format!("{count} indexes");
        let name = if count == 1 { "1 index" } else { &name };
        compare(
            name,
            PEOPLE,
            || change::<LiteRust>(dir, &path, insert, check),
            || change::<Sqlite>(dir, &path, insert, check),
        );
        if let Some(index) = INDEXES.get(count) {
            setup = format!("{setup}{index};");
        }
    }
}

fn index_creation(dir: &TempDir, source: &Path) {
    println!("\n| 50,000 rows | liteRust | SQLite |");
    println!("|---|---|---|");
    let check = "SELECT name FROM people WHERE name >= ''";
    compare(
        "`CREATE INDEX` on the name",
        1,
        || change::<LiteRust>(dir, source, INDEXES[0], check),
        || change::<Sqlite>(dir, source, INDEXES[0], check),
    );
}

/// Measures one change on a new copy of a database. The commit is part of the time.
fn change<E: Engine>(
    dir: &TempDir,
    from: &Path,
    sql: &str,
    check: &str,
) -> (Duration, (usize, u64)) {
    let path = dir.copy(from, "change.db");
    let mut engine = E::open(&path);
    engine.read("SELECT 'warm'");
    let (time, ()) = timed(|| engine.change(sql));
    let result = engine.read(check);
    assert_eq!(result.0, PEOPLE as usize);
    (time, result)
}
