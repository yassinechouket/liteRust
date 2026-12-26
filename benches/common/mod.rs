//! The parts that all benchmarks share: two engines with the same tasks, a clock, and the data.
//!
//! Every benchmark compares the results of the two engines. So a fast but wrong run stops the
//! program.
//!
//! This code only uses functions that liteRust has since step 7. So [`progress`](../progress.rs)
//! can also measure older steps.

#![allow(
    dead_code,
    unreachable_pub,
    reason = "each benchmark is its own program and uses only some parts"
)]

use std::fmt::Debug;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::{env, fs, process};

use literust::{Database, Value};
use rusqlite::Connection;
use rusqlite::types::ValueRef;

pub const PEOPLE: u32 = 50_000;
/// Both engines do each task this many times, in turns. The tables show the median.
pub const ROUNDS: usize = 7;

pub const TABLE: &str = "(id INTEGER PRIMARY KEY, name TEXT, city TEXT, note TEXT)";

/// The number of rows, and a checksum of their values.
pub type Answer = (usize, u64);

/// The two things that a program does with a database.
pub trait Engine: Sized {
    fn open(path: &Path) -> Self;
    /// Runs statements, or returns the message of an error.
    fn try_change(&mut self, sql: &str) -> Result<(), String>;
    fn read(&self, sql: &str) -> Answer;

    fn change(&mut self, sql: &str) {
        self.try_change(sql).unwrap();
    }
}

pub struct LiteRust(pub Database);

impl Engine for LiteRust {
    fn open(path: &Path) -> Self {
        Self(Database::open(path).unwrap())
    }

    fn try_change(&mut self, sql: &str) -> Result<(), String> {
        let result = self.0.execute(sql);
        result.map(|_| ()).map_err(|error| error.to_string())
    }

    fn read(&self, sql: &str) -> Answer {
        let mut answer = Checksum::new(sql);
        for row in self.0.query(sql).unwrap() {
            answer.start_row();
            for value in row.unwrap() {
                answer.add(match &value {
                    Value::Null => ValueRef::Null,
                    Value::Integer(n) => ValueRef::Integer(*n),
                    Value::Real(x) => ValueRef::Real(*x),
                    Value::Text(text) => ValueRef::Text(text.as_bytes()),
                    Value::Blob(bytes) => ValueRef::Blob(bytes),
                });
            }
        }
        answer.finish()
    }
}

pub struct Sqlite(pub Connection);

impl Engine for Sqlite {
    fn open(path: &Path) -> Self {
        Self(Connection::open(path).unwrap())
    }

    fn try_change(&mut self, sql: &str) -> Result<(), String> {
        let result = self.0.execute_batch(sql);
        result.map_err(|error| error.to_string())
    }

    fn read(&self, sql: &str) -> Answer {
        let mut answer = Checksum::new(sql);
        // liteRust has no prepared statements, so SQLite compiles each query again too.
        let mut statement = self.0.prepare(sql).unwrap();
        let columns = statement.column_count();
        let mut rows = statement.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            answer.start_row();
            for column in 0..columns {
                answer.add(row.get_ref(column).unwrap());
            }
        }
        answer.finish()
    }
}

/// A checksum of rows. The order of the rows only counts if the query asks for one.
struct Checksum {
    is_ordered: bool,
    rows: usize,
    sum: u64,
    row: u64,
}

impl Checksum {
    fn new(sql: &str) -> Self {
        Self {
            is_ordered: sql.contains("ORDER BY"),
            rows: 0,
            sum: 0,
            row: 0,
        }
    }

    fn start_row(&mut self) {
        self.end_row();
        self.rows += 1;
        self.row = 17;
    }

    fn add(&mut self, value: ValueRef<'_>) {
        let (kind, bytes) = match &value {
            ValueRef::Null => (0, &[][..]),
            ValueRef::Integer(n) => (1, &n.to_le_bytes()[..]),
            ValueRef::Real(x) => (2, &x.to_le_bytes()[..]),
            ValueRef::Text(bytes) => (3, *bytes),
            ValueRef::Blob(bytes) => (4, *bytes),
        };
        let add = |hash: u64, byte: &u8| hash.wrapping_mul(31).wrapping_add(u64::from(*byte));
        self.row = bytes.iter().fold(add(self.row, &kind), add);
    }

    fn end_row(&mut self) {
        if self.is_ordered {
            self.sum = self.sum.wrapping_mul(31);
        }
        self.sum = self.sum.wrapping_add(self.row);
    }

    fn finish(mut self) -> Answer {
        self.end_row();
        (self.rows, self.sum)
    }
}

/// The times of all rounds for one engine.
#[derive(Default)]
pub struct Times(pub Vec<Duration>);

impl Times {
    /// Formats the median and the range, for one of `count` operations.
    pub fn show(&mut self, count: u32) -> String {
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
pub fn compare<T: PartialEq + Debug>(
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

pub fn timed<T>(work: impl FnOnce() -> T) -> (Duration, T) {
    let start = Instant::now();
    let result = black_box(work());
    (start.elapsed(), result)
}

/// Runs queries one after the other. Each of them must find something.
pub fn read_all(engine: &impl Engine, queries: &[String]) -> Answer {
    let mut sum = (0, 0_u64);
    for sql in queries {
        let (rows, checksum) = engine.read(sql);
        assert!(rows > 0, "{sql}");
        sum = (sum.0 + rows, sum.1.wrapping_add(checksum));
    }
    sum
}

/// A directory that disappears at the end.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        let path = env::temp_dir().join(format!("literust-bench-{}", process::id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// Returns a copy of a database, so that two engines never share a file.
    pub fn copy(&self, from: &Path, name: &str) -> PathBuf {
        let path = self.join(name);
        fs::copy(from, &path).unwrap();
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Creates the table of lesson 9. The names are in a mixed order.
pub fn fill(path: &Path) {
    let mut db = Sqlite::open(path);
    db.change(&format!("CREATE TABLE people{TABLE}; BEGIN"));
    let note = "some longer text ".repeat(4);
    for id in 1..=PEOPLE {
        let name = id * 7919 % PEOPLE;
        let city = u64::from(id) * u64::from(id) % 200;
        db.change(&format!(
            "INSERT INTO people VALUES ({id}, 'person {name:05}', 'city {city}', '{note}')"
        ));
    }
    db.change("COMMIT");
}

/// Measures one change on a new copy of a database. The commit is part of the time.
pub fn change<E: Engine>(dir: &TempDir, from: &Path, sql: &str, check: &str) -> (Duration, Answer) {
    let path = dir.copy(from, "change.db");
    let mut engine = E::open(&path);
    engine.read("SELECT 'warm'");
    let (time, ()) = timed(|| engine.change(sql));
    let result = engine.read(check);
    assert_eq!(result.0, PEOPLE as usize);
    (time, result)
}
