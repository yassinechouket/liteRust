//! Measures the same tasks in every step of the project.
//!
//! `python benches/progress.py` builds this program with the code of several steps, runs them in
//! turns, and prints the table of `docs/benchmarks/README.md`.
//!
//! `cargo bench --bench progress` measures only the current code, once for each task. It prints
//! the name of each task and the time of one operation in microseconds. With `-- sqlite`, SQLite
//! does the same tasks.

mod common;

use std::path::Path;
use std::{env, fs};

use common::{Engine, LiteRust, PEOPLE, Sqlite, TABLE, TempDir, change, fill, read_all, timed};

fn main() {
    let dir = TempDir::new();
    if env::args().any(|arg| arg == "sqlite") {
        measure::<Sqlite>(&dir);
    } else {
        measure::<LiteRust>(&dir);
    }
}

fn measure<E: Engine>(dir: &TempDir) {
    let source = dir.join("source.db");
    fill(&source);
    let can = |sql: &str| {
        let path = dir.join("small.db");
        let _ = fs::remove_file(&path);
        Sqlite::open(&path).change("CREATE TABLE t(a); CREATE TABLE u(a)");
        E::open(&path).try_change(sql).is_ok()
    };
    let has_transactions = can("BEGIN; COMMIT");
    let has_index = can("CREATE INDEX i ON t(a)");
    let has_sort = can("INSERT INTO t SELECT a FROM u ORDER BY a");
    let has_groups = can("INSERT INTO t SELECT count(*) FROM u GROUP BY a");
    let has_joins = can("INSERT INTO t SELECT u.a FROM t JOIN u ON u.a = t.a");

    let by_id = |i: u32| {
        format!(
            "SELECT note FROM people WHERE id = {}",
            i * 1237 % PEOPLE + 1
        )
    };
    let by_name = |i: u32| {
        let name = i * 1237 % PEOPLE;
        format!("SELECT note FROM people WHERE name = 'person {name:05}'")
    };
    let one = |sql: &'static str| move |_: u32| sql.to_owned();

    let name = "Scan 50,000 rows for one name";
    queries::<E>(dir, name, true, &source, "", 5, by_name);
    let name = "Search one id";
    queries::<E>(dir, name, true, &source, "", 200, by_id);
    let name = "Search one id in a transaction";
    queries::<E>(dir, name, has_transactions, &source, "BEGIN", 200, by_id);

    let indexed = dir.join("indexed.db");
    fs::copy(&source, &indexed).unwrap();
    Sqlite::open(&indexed).change("CREATE INDEX by_name ON people(name)");
    let name = "Search one name with an index";
    queries::<E>(dir, name, has_index, &indexed, "", 1000, by_name);
    let sql = one("SELECT note FROM people WHERE name > 'person 1'");
    let name = "Read 40,000 rows through an index";
    queries::<E>(dir, name, has_index, &indexed, "", 1, sql);

    let sql = one("SELECT id, note FROM people ORDER BY name");
    queries::<E>(dir, "Sort 50,000 rows", has_sort, &source, "", 1, sql);
    let sql = one("SELECT city, count(*), max(name) FROM people GROUP BY city");
    let name = "Group 50,000 rows by city";
    queries::<E>(dir, name, has_groups, &source, "", 1, sql);
    let sql = one("SELECT b.note FROM people a JOIN people b ON b.id = a.id + 1");
    let name = "Join 50,000 rows by id";
    queries::<E>(dir, name, has_joins, &source, "", 1, sql);

    let check = "SELECT name, city, note FROM people WHERE id > 0";
    let mut setup = format!("ALTER TABLE people RENAME TO old; CREATE TABLE people{TABLE};");
    for (name, indexes) in [
        ("Insert one of 50,000 rows", ""),
        (
            "Insert one of 50,000 rows, 2 indexes",
            "CREATE INDEX by_name ON people(name); CREATE INDEX by_city ON people(city, name);",
        ),
    ] {
        setup += indexes;
        let path = dir.copy(&source, "empty.db");
        Sqlite::open(&path).change(&setup);
        let insert = "INSERT INTO people SELECT * FROM old WHERE id > 0";
        report(name, indexes.is_empty() || has_index, || {
            change::<E>(dir, &path, insert, check).0.as_secs_f64() / f64::from(PEOPLE)
        });
    }
    let create = "CREATE INDEX by_name ON people(name)";
    report("`CREATE INDEX` for 50,000 rows", has_index, || {
        change::<E>(dir, &source, create, check).0.as_secs_f64()
    });
}

/// Measures queries on a copy of a database, and reports the time of one query.
fn queries<E: Engine>(
    dir: &TempDir,
    name: &str,
    is_possible: bool,
    path: &Path,
    start: &str,
    count: u32,
    sql: impl Fn(u32) -> String,
) {
    report(name, is_possible, || {
        let mut engine = E::open(&dir.copy(path, "query.db"));
        engine.change("CREATE TABLE used(a)");
        if !start.is_empty() {
            engine.change(start);
        }
        let queries: Vec<String> = (0..count).map(sql).collect();
        // The first query fills the cache.
        read_all(&engine, &queries[..1]);
        let (time, _) = timed(|| read_all(&engine, &queries));
        time.as_secs_f64() / f64::from(count)
    });
}

fn report(name: &str, is_possible: bool, seconds: impl FnOnce() -> f64) {
    if is_possible {
        println!("{name}\t{:.2}", seconds() * 1e6);
    } else {
        println!("{name}\t-");
    }
}
