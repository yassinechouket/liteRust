//! Measures sorts, groups, and joins.
//!
//! Run it with `cargo bench --bench queries`. It needs about a minute, and prints the tables of
//! `docs/benchmarks/step-10-sort-group-join.md`.

mod common;

use std::path::Path;

use common::{Engine, LiteRust, Sqlite, TempDir, compare, fill, read_all, timed};

fn main() {
    let dir = TempDir::new();
    let path = dir.join("source.db");
    fill(&path);
    let mut db = Sqlite::open(&path);
    // Each person has two visits, in a mixed order.
    db.change(
        "CREATE TABLE visits(id INTEGER PRIMARY KEY, person INTEGER, place TEXT);
        INSERT INTO visits SELECT id, id * 7919 % 50000 + 1, 'place ' || (id % 100) FROM people;
        INSERT INTO visits SELECT id + 50000, id * 104729 % 50000 + 1, 'place ' || (id % 77)
            FROM people;",
    );
    drop(db);
    sorts(&dir, &path);
    groups(&dir, &path);
    joins(&dir, &path);
}

fn sorts(dir: &TempDir, path: &Path) {
    header("Sort 50,000 rows");
    let run = |name, setup, sql| query(dir, path, name, setup, sql);
    run(
        "Read them without a sort",
        "",
        "SELECT id, name FROM people",
    );
    run("By number", "", "SELECT id FROM people ORDER BY -id");
    run("By name", "", "SELECT id, name FROM people ORDER BY name");
    run(
        "By name, with a note of 68 characters, 7 MB",
        "",
        "SELECT id, name, note FROM people ORDER BY name",
    );
    run(
        "By city and name, `NOCASE`",
        "",
        "SELECT id FROM people ORDER BY city COLLATE NOCASE DESC, name",
    );
    run(
        "By name, only the first 10",
        "",
        "SELECT id, name FROM people ORDER BY name LIMIT 10",
    );
    let index = "CREATE INDEX by_name ON people(name)";
    run(
        "By name, with an index",
        index,
        "SELECT id, name FROM people ORDER BY name",
    );
    run(
        "By name, only the first 10, with an index",
        index,
        "SELECT id, name FROM people ORDER BY name LIMIT 10",
    );
}

fn groups(dir: &TempDir, path: &Path) {
    header("Group 50,000 rows");
    let run = |name, setup, sql| query(dir, path, name, setup, sql);
    run("`count(*)`, one group", "", "SELECT count(*) FROM people");
    run(
        "`sum`, `min`, `max`, `avg`, one group",
        "",
        "SELECT sum(id), min(id), max(id), avg(id) FROM people",
    );
    let by_city = "SELECT city, count(*) FROM people GROUP BY city";
    run("By city, 33 groups", "", by_city);
    run(
        "By name, 50,000 groups",
        "",
        "SELECT name, count(*) FROM people GROUP BY name",
    );
    run(
        "By city, with an index",
        "CREATE INDEX by_city ON people(city)",
        by_city,
    );
}

fn joins(dir: &TempDir, path: &Path) {
    header("Join people with their visits");
    let run = |name, setup, sql| query(dir, path, name, setup, sql);
    let visits_of_one = "SELECT p.city, v.place FROM people p JOIN visits v ON v.person = p.id
        WHERE p.name = 'person 04242'";
    let by_name = "CREATE INDEX by_name ON people(name)";
    let both = format!("{by_name}; CREATE INDEX by_person ON visits(person)");
    let counted = format!("{by_name}; ANALYZE");
    run("Visits of one person, two indexes", &both, visits_of_one);
    run(
        "The same, but the loop over the visits is outside",
        &both,
        "SELECT p.city, v.place FROM visits v CROSS JOIN people p ON v.person = p.id
        WHERE p.name = 'person 04242'",
    );
    run(
        "Visits of one person, no index on visits",
        by_name,
        visits_of_one,
    );
    run("The same, after `ANALYZE`", &counted, visits_of_one);
    run(
        "All 100,000 visits, each with its person",
        "",
        "SELECT p.city, v.place FROM visits v JOIN people p ON p.id = v.person",
    );
    run(
        "Number of visits for each city, the largest first",
        "",
        "SELECT p.city, count(*) FROM visits v JOIN people p ON p.id = v.person
        GROUP BY p.city ORDER BY count(*) DESC, p.city",
    );
}

fn header(title: &str) {
    println!("\n| {title} | liteRust | SQLite |\n|---|---|---|");
}

/// Compares one query. `setup` prepares the file.
fn query(dir: &TempDir, path: &Path, name: &str, setup: &str, sql: &str) {
    let source = dir.copy(path, "setup.db");
    Sqlite::open(&source).change(setup);
    let mut ours = LiteRust::open(&dir.copy(&source, "ours.db"));
    let mut theirs = Sqlite::open(&dir.copy(&source, "theirs.db"));
    // A program that has saved something has a log, and each query must look into it.
    ours.change("CREATE TABLE used(a)");
    theirs.change("CREATE TABLE used(a)");
    let queries = [sql.to_owned()];
    // The first round only fills the caches.
    assert_eq!(
        read_all(&ours, &queries),
        read_all(&theirs, &queries),
        "{name}"
    );
    compare(
        name,
        1,
        || timed(|| read_all(&ours, &queries)),
        || timed(|| read_all(&theirs, &queries)),
    );
}
