//! Measures what an index saves in searches, and what it costs in changes.
//!
//! Run it with `cargo bench --bench indexes`. It needs about three minutes, and prints the tables
//! of `docs/benchmarks/step-09-indexes.md`. A word after `--` runs only one half, as in
//! `cargo bench --bench indexes -- searches`. The other half is `changes`.

mod common;

use std::path::Path;
use std::{env, fs};

use common::{
    Engine, LiteRust, PEOPLE, Sqlite, TABLE, TempDir, change, compare, fill, read_all, timed,
};

const INDEXES: [&str; 3] = [
    "CREATE INDEX by_name ON people(name)",
    "CREATE INDEX by_city ON people(city, name)",
    "CREATE INDEX by_note ON people(note, name)",
];

fn main() {
    let dir = TempDir::new();
    let source = dir.join("source.db");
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

fn searches(dir: &TempDir, source: &Path) {
    let indexed = dir.join("indexed.db");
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
