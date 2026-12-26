use std::thread;

use literust::{Database, Error, Value};
use rusqlite::Connection;

use crate::change::{Pair, open, sqlite_execute};
use crate::query::{VALUES, run, sqlite_run};
use crate::support::{Rng, TempDb, TestDisk, assert_healthy, pragma};

/// Returns the plan as SQLite's shell shows it, one line for each step.
fn plan_of(rows: Vec<Vec<Value>>) -> Vec<String> {
    let details = rows.into_iter().map(|row| match row.into_iter().last() {
        Some(Value::Text(detail)) => detail,
        other => panic!("{other:?}"),
    });
    details.collect()
}

pub fn our_plan(db: &Database, sql: &str) -> Vec<String> {
    plan_of(run(db, &format!("EXPLAIN QUERY PLAN {sql}")).unwrap())
}

pub fn sqlite_plan(conn: &Connection, sql: &str) -> Vec<String> {
    plan_of(sqlite_run(conn, &format!("EXPLAIN QUERY PLAN {sql}")).unwrap())
}

/// Lets SQLite plan with the same numbers as liteRust.
///
/// Our build of SQLite also stores samples of the values, which liteRust does not have.
pub fn forget_samples(conn: &Connection) {
    conn.execute_batch("DELETE FROM sqlite_stat4; ANALYZE sqlite_schema;")
        .unwrap();
}

/// Sorts rows, because the order of a result without `ORDER BY` depends on the plan.
pub fn sorted(rows: Vec<Vec<Value>>) -> Vec<String> {
    let mut rows: Vec<String> = rows.into_iter().map(|row| format!("{row:?}")).collect();
    rows.sort();
    rows
}

/// The first half of the goal of step 9: an index changes the plan, but not the result.
#[test]
fn searches_find_the_same_rows_as_scans() {
    let threads: Vec<_> = (0..6)
        .map(|seed| thread::spawn(move || search_at_random(seed)))
        .collect();
    let mut sums = [0; 4];
    for thread in threads {
        for (sum, count) in sums.iter_mut().zip(thread.join().unwrap()) {
            *sum += count;
        }
    }
    let [found, searches, comparable, same_plans] = sums;
    assert!(found > 1000, "{found}");
    assert!(searches > 1000, "{searches}");
    // The planner of SQLite knows more, for example that a rowid is never NULL.
    assert!(
        same_plans * 10 > comparable * 9,
        "{same_plans} of {comparable}"
    );
}

/// Returns how many searches had a result, how many used an index, how many plans we can compare
/// with SQLite, and how many of them are the same.
fn search_at_random(seed: u64) -> [usize; 4] {
    const COLUMNS: [&str; 9] = ["id", "n", "r", "s", "c", "e", "x", "d", "b"];
    const OPERATORS: [&str; 7] = ["=", "=", "<", "<=", ">", ">=", "IS"];
    let mut pair = Pair::with_page_size(&format!("index_searches_{seed}"), 1024);
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, n INT, r REAL, s TEXT, c TEXT COLLATE NOCASE,
            e TEXT COLLATE RTRIM, x, d NUMERIC, b BLOB)",
    );
    let mut rng = Rng(seed);
    for id in 0..250_i64 {
        let mut value = || VALUES[rng.below(VALUES.len())];
        let values: Vec<&str> = (0..8).map(|_| value()).collect();
        let id = [id - 100, id << 40][usize::from(id % 5 == 0)];
        pair.run(&format!(
            "INSERT INTO t VALUES ({id}, {})",
            values.join(", ")
        ))
        .unwrap();
    }
    let without_indexes = open(&TestDisk::with_database(pair.file.saved_bytes()));

    let (mut found, mut searches) = (0, 0);
    let (mut comparable, mut same_plans) = (0, 0);
    for round in 0..10 {
        for i in 0..4 {
            if round > 0 {
                pair.run(&format!("DROP INDEX i{i}")).unwrap();
            }
        }
        for i in 0..4 {
            let columns: Vec<String> = (0..=rng.below(3))
                .map(|_| {
                    let column = COLUMNS[rng.below(COLUMNS.len())];
                    let collation = ["", "", "", " COLLATE NOCASE", " COLLATE BINARY"];
                    let direction = ["", "", " DESC"][rng.below(3)];
                    format!("{column}{}{direction}", collation[rng.below(5)])
                })
                .collect();
            pair.run(&format!("CREATE INDEX i{i} ON t({})", columns.join(", ")))
                .unwrap();
        }
        if round % 3 == 2 {
            pair.run("ANALYZE").unwrap();
            forget_samples(&pair.conn);
        }
        for _ in 0..50 {
            let mut conditions = Vec::new();
            for _ in 0..=rng.below(3) {
                let column = COLUMNS[rng.below(COLUMNS.len())];
                let mut value = || VALUES[rng.below(VALUES.len())];
                let (a, b) = (value(), value());
                let collation = ["", "", "", "", " COLLATE NOCASE", " COLLATE BINARY"];
                let collation = collation[rng.below(6)];
                conditions.push(match rng.below(8) {
                    0 => format!("{column} BETWEEN {a} AND {b}"),
                    1 => format!("{a} {} {column}{collation}", OPERATORS[rng.below(7)]),
                    2 => format!("{column} IS NULL"),
                    3 => format!("({column}{collation} > {a} OR {column} = {b})"),
                    _ => format!("{column}{collation} {} {a}", OPERATORS[rng.below(7)]),
                });
            }
            let result = ["*", "id, n", "rowid", "s, c", "r, x"][rng.below(5)];
            let sql = format!("SELECT {result} FROM t WHERE {}", conditions.join(" AND "));
            let rows = sorted(run(&pair.ours, &sql).unwrap());
            let ours = our_plan(&pair.ours, &sql);
            let expected = sorted(sqlite_run(&pair.conn, &sql).unwrap());
            assert_eq!(rows, expected, "{sql}\n{ours:?}");
            assert_eq!(rows, sorted(run(&without_indexes, &sql).unwrap()), "{sql}");

            found += usize::from(!rows.is_empty());
            searches += usize::from(ours[0].contains("INDEX i"));
            if sql.contains(" OR ") {
                continue; // SQLite can use one index for each side
            }
            comparable += 1;
            let theirs = sqlite_plan(&pair.conn, &sql);
            same_plans += usize::from(ours == theirs);
        }
    }
    pair.finish(&["t"]);
    [found, searches, comparable, same_plans]
}

/// A table definition, and the columns that a random change can use.
const TABLES: [&str; 8] = [
    "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, b, c)",
    "CREATE TABLE t(a TEXT PRIMARY KEY, b INT, c REAL UNIQUE)",
    "CREATE TABLE t(a COLLATE NOCASE, b, c, UNIQUE (a, b DESC), UNIQUE (c))",
    "CREATE TABLE t(a INT, b, c UNIQUE, PRIMARY KEY (b, a), UNIQUE (c DESC))",
    "CREATE TABLE t(a INT, b TEXT, c ANY UNIQUE, PRIMARY KEY (a, b)) STRICT",
    "CREATE TABLE t(a INTEGER PRIMARY KEY DESC, b REAL CHECK ((b < 90)), c NOT NULL)",
    "CREATE TABLE t(a, b, c)",
    "CREATE TABLE t(b UNIQUE ON_CONFLICT, a UNIQUE COLLATE RTRIM, c INTEGER PRIMARY KEY)",
];

#[test]
fn random_changes_keep_every_index_complete() {
    let threads: Vec<_> = (0..8)
        .map(|first| {
            thread::spawn(move || {
                let counts = (first..48).step_by(8).map(change_at_random);
                counts.fold((0, 0), |sum, count| (sum.0 + count.0, sum.1 + count.1))
            })
        })
        .collect();
    let counts = threads.into_iter().map(|thread| thread.join().unwrap());
    let (changed, failed) = counts.fold((0, 0), |sum, n| (sum.0 + n.0, sum.1 + n.1));
    assert!(changed > 5000, "{changed}");
    assert!(failed > 300, "{failed}");
}

/// Returns how many rows changed, and how many statements failed.
fn change_at_random(seed: u64) -> (u64, u64) {
    const INDEXES: [&str; 7] = [
        "(a)",
        "(b DESC, a)",
        "(c COLLATE NOCASE, b)",
        "(c, c DESC, a)",
        "(a, b, c)",
        "(b)",
        "(c DESC)",
    ];
    let long = "x".repeat(600);
    let (mut changed, mut failed) = (0, 0);
    let mut rng = Rng(seed);
    let mut pair = Pair::with_page_size(&format!("index_changes_{seed}"), 512);
    let table = TABLES[rng.below(TABLES.len())].replace(" ON_CONFLICT", "");
    pair.run(&table).unwrap();
    for step in 0..150 {
        let mut value = || match rng.below(12) {
            0 => "NULL".to_owned(),
            1 => format!("'{}'", ["a", "A", "b ", "b", ""][rng.below(5)]),
            2 => format!("'{long}{}'", rng.below(30)),
            3 => format!("{}.5", rng.below(100)),
            4 => format!("'{}'", rng.below(100)),
            _ => rng.below(100).to_string(),
        };
        let (a, b, c) = (value(), value(), value());
        let conflict = [
            "",
            "",
            " OR REPLACE",
            " OR REPLACE",
            " OR IGNORE",
            " OR FAIL",
        ];
        let conflict = conflict[rng.below(6)];
        let column = ["a", "b", "c"][rng.below(3)];
        // SQLite changes some rows already during the search, in the order of the index. This
        // matters if a conflict stops the statement or skips a row.
        let limit = if conflict.ends_with("REPLACE") { 4 } else { 2 };
        let filter = match rng.below(limit) {
            0 => format!("rowid = {}", rng.below(60)),
            1 => format!("rowid > {}", rng.below(60)),
            2 => format!("{column} = {c}"),
            _ => format!("{column} > {c}"),
        };
        let sql = match rng.below(16) {
            0 => {
                let name = rng.below(4);
                let unique = ["", "", "", "UNIQUE "][rng.below(4)];
                let columns = INDEXES[rng.below(INDEXES.len())];
                format!("CREATE {unique}INDEX IF NOT EXISTS i{name} ON t{columns}")
            }
            1 if step > 60 => format!("DROP INDEX IF EXISTS i{}", rng.below(4)),
            2 => format!("DELETE FROM t WHERE {column} > {c} AND rowid < 80"),
            3 => format!("UPDATE{conflict} t SET {column} = {a} WHERE {filter}"),
            4 => format!("UPDATE{conflict} t SET a = b, b = a, c = {a} WHERE {filter}"),
            5 => format!(
                "UPDATE{conflict} t SET rowid = rowid + {} WHERE {filter}",
                1 + step % 7
            ),
            6 => {
                format!(
                    "INSERT{conflict} INTO t(a, b, c) SELECT b, a, c FROM t WHERE rowid > {step} / 3"
                )
            }
            7 => {
                let rowid = rng.below(60);
                format!("INSERT{conflict} INTO t(rowid, a, b) VALUES ({rowid}, {a}, {b})")
            }
            8 => "ANALYZE".to_owned(),
            _ => format!("INSERT{conflict} INTO t(a, b, c) VALUES ({a}, {b}, {c})"),
        };
        match pair.run(&sql) {
            Ok(count) => changed += count,
            Err(_) => failed += 1,
        }
        pair.assert_same_rows("t", &format!("seed {seed}, step {step}: {sql}"));
    }
    pair.finish(&["t"]);
    (changed, failed)
}

/// The second half of the goal of step 9: a search reads only a few pages.
#[test]
fn an_index_saves_most_of_the_page_reads() {
    let mut pair = Pair::new("index_pages");
    pair.run_all("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, city TEXT, note TEXT)");
    pair.run_all("BEGIN");
    for id in 0..10_000 {
        let name = (id * 7919) % 10_000;
        let sql = format!(
            "INSERT INTO t VALUES ({id}, 'n{name:05}', 'c{}', '{id:0100}')",
            id % 50
        );
        pair.ours.execute(&sql).unwrap();
    }
    pair.ours.execute("COMMIT").unwrap();
    let reads = |file: &TestDisk, sql: &str| {
        // A new connection has an empty cache.
        let db = open(file);
        let rows = sorted(run(&db, sql).unwrap());
        let plan = our_plan(&db, sql);
        let db = open(file);
        run(&db, sql).unwrap();
        (rows, plan, db.cache_stats().misses)
    };
    let queries = [
        ("SELECT note FROM t WHERE name = 'n04242'", 10),
        ("SELECT id FROM t WHERE name > 'n09990'", 6),
        (
            "SELECT note FROM t WHERE city = 'c7' AND name < 'n00500'",
            20,
        ),
    ];
    let file = TestDisk::with_database(pair.file.saved_bytes());
    let before = queries.map(|(sql, _)| reads(&file, sql));
    let mut db = open(&file);
    db.execute("CREATE INDEX by_name ON t(name); CREATE INDEX by_city ON t(city, name)")
        .unwrap();
    drop(db);
    for ((sql, limit), (rows, plan, misses)) in queries.into_iter().zip(before) {
        let (new_rows, new_plan, new_misses) = reads(&file, sql);
        assert_eq!(rows, new_rows, "{sql}");
        assert_eq!(plan, ["SCAN t"]);
        assert!(new_plan[0].starts_with("SEARCH t USING"), "{new_plan:?}");
        assert!(misses > 300, "{sql}: {misses}");
        assert!(new_misses <= limit, "{sql}: {new_misses}");
    }
}

/// A comparison can convert the stored value first, and then the order of the index is wrong.
#[test]
fn searches_convert_values_like_comparisons() {
    let mut pair = Pair::new("index_affinity");
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, s TEXT, n INT, r REAL, x);
        INSERT INTO t(s, n, r, x) VALUES
            ('5', '5', 5, '5'), ('05', '05', '05', '05'), ('5.0', 5.0, 5.5, 5), ('10', 10, 10, '10'),
            ('9', 9, 9, 9), ('x', 'x', 'x', 'x'), (NULL, NULL, NULL, NULL),
            (9007199254740992, 9007199254740992, 9007199254740992, 9007199254740992),
            (9007199254740993, 9007199254740993, 9007199254740993, 9007199254740993);",
    );
    // Some entries exist before the rows, because both ways of writing them must agree. The
    // real number 7.0 becomes an integer on the disk to save space.
    let new_row = "INSERT INTO t(s, n, r, x) VALUES (7, 7, 7, 7)";
    let mut without_indexes = open(&TestDisk::with_database(pair.file.saved_bytes()));
    without_indexes.execute(new_row).unwrap();
    pair.run_all(
        "CREATE INDEX si ON t(s); CREATE INDEX ni ON t(n);
        CREATE INDEX ri ON t(r); CREATE INDEX xi ON t(x);",
    );
    pair.run(new_row).unwrap();
    let values = [
        "5",
        "'5'",
        "'05'",
        "9007199254740993",
        "CAST('5' AS INTEGER)",
        "CAST(9 AS INTEGER)",
        "CAST(5 AS TEXT)",
        "CAST('9007199254740993' AS INTEGER)",
        "CAST(9 AS REAL)",
        "CAST('5' AS BLOB)",
        "5.5",
        "-1e300",
        "9e999",
    ];
    for column in ["s", "n", "r", "x", "id"] {
        for (op, value) in ["=", "IS", "<", "<=", ">", ">="]
            .into_iter()
            .flat_map(|op| values.map(|value| (op, value)))
        {
            // An index has all columns of the second query.
            for result in ["*", column] {
                let sql = format!("SELECT {result} FROM t WHERE {column} {op} {value}");
                let plan = our_plan(&pair.ours, &sql);
                assert_eq!(plan, sqlite_plan(&pair.conn, &sql), "{sql}");
                let rows = sorted(run(&pair.ours, &sql).unwrap());
                let expected = sorted(sqlite_run(&pair.conn, &sql).unwrap());
                assert_eq!(rows, expected, "{sql}\n{plan:?}");
                assert_eq!(rows, sorted(run(&without_indexes, &sql).unwrap()), "{sql}");
            }
        }
    }

    // If both sides have a `COLLATE`, the left one counts.
    pair.run_all(
        "INSERT INTO t(s) VALUES ('X'), ('x '), ('y');
        CREATE INDEX si_nocase ON t(s COLLATE NOCASE);",
    );
    for collations in [["NOCASE", "BINARY"], ["BINARY", "NOCASE"]] {
        let [left, right] = collations;
        for sql in [
            format!("SELECT s FROM t WHERE 'x' COLLATE {left} = s COLLATE {right}"),
            format!("SELECT s FROM t WHERE s COLLATE {left} = 'x' COLLATE {right}"),
            format!("SELECT s FROM t WHERE 'Y' COLLATE {left} > s COLLATE {right}"),
        ] {
            let plan = our_plan(&pair.ours, &sql);
            assert_eq!(plan, sqlite_plan(&pair.conn, &sql), "{sql}");
            let rows = sorted(run(&pair.ours, &sql).unwrap());
            let expected = sorted(sqlite_run(&pair.conn, &sql).unwrap());
            assert_eq!(rows, expected, "{sql}\n{plan:?}");
        }
    }
    pair.finish(&["t"]);
}

/// A search calculates its values before the loop, and a scan perhaps never. So a value that can
/// fail must not become part of a search. SQLite is less careful, and returns an error for some
/// of these queries as soon as there is an index.
#[test]
fn an_index_never_brings_an_error() {
    const FAILS: &str = "abs(-9223372036854775808)";
    let mut pair = Pair::new("index_errors");
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b); INSERT INTO t(a, b) VALUES (1, 1);",
    );
    let conditions = [
        format!("0 AND a = {FAILS}"),
        format!("0 AND id = {FAILS}"),
        format!("b = 2 AND a = 1 + {FAILS}"),
        format!("a > 5 AND a < {FAILS}"),
        format!("b = 2 AND a BETWEEN 0 AND {FAILS}"),
        "0 AND a = ('x' LIKE 'y' ESCAPE 'zz')".to_owned(),
        "0 AND a = CAST(x'ff' AS TEXT)".to_owned(),
        "0 AND a = x'ff' || 'x'".to_owned(),
        "0 AND a = upper(x'ff')".to_owned(),
        "0 AND a = hex(replace('x', 'x', 'y'))".to_owned(),
    ];
    for indexes in ["", "CREATE INDEX i ON t(a); CREATE INDEX j ON t(b, a);"] {
        pair.ours.execute(indexes).unwrap();
        for condition in &conditions {
            let sql = format!("SELECT * FROM t WHERE {condition}");
            let rows = run(&pair.ours, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            assert!(rows.is_empty(), "{sql}");
            let sql = format!("DELETE FROM t WHERE {condition}");
            assert_eq!(pair.ours.execute(&sql).unwrap(), 0, "{sql}");
        }
    }
    // In a join, the value can come from another table, and nobody knows its type before.
    pair.run_all("CREATE TABLE u(b); INSERT INTO u VALUES (x'ff');");
    for value in [
        "u.b || 'x'",
        "lower(u.b)",
        "CAST(u.b AS TEXT)",
        "u.b",
        "u.b + 1",
    ] {
        let sql = format!("SELECT * FROM u CROSS JOIN t WHERE t.b = 2 AND t.a = {value}");
        let rows = run(&pair.ours, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert!(rows.is_empty(), "{sql}");
    }
    // Most functions cannot fail, so they can be part of a search.
    for value in [
        "lower('X')",
        "x'ff'",
        "CAST('5' AS INT) + 1",
        "length('abc')",
    ] {
        let plan = our_plan(&pair.ours, &format!("SELECT * FROM t WHERE a = {value}"));
        assert_eq!(plan, ["SEARCH t USING INDEX i (a=?)"], "{value}");
    }
}

/// A row and its entry in an index always change together. If one is missing, the file is damaged.
#[test]
fn a_change_notices_the_wrong_index() {
    // The search ends on no entry, or on the entry of another row.
    for (name, fill) in [
        ("index_empty", ""),
        ("index_wrong", "INSERT INTO other VALUES (8), (9);"),
    ] {
        let mut pair = Pair::new(name);
        pair.conn
            .execute_batch(&format!(
                "CREATE TABLE t(a); CREATE TABLE other(a); INSERT INTO t VALUES (1), (2); {fill}
                CREATE INDEX i ON t(a); CREATE INDEX j ON other(a); PRAGMA writable_schema = ON;
                UPDATE sqlite_schema SET rootpage =
                    (SELECT rootpage FROM sqlite_schema WHERE name = 'j') WHERE name = 'i';",
            ))
            .unwrap();
        pair.reload();
        for sql in ["DELETE FROM t WHERE rowid = 1", "UPDATE t SET a = 3"] {
            let error = pair.ours.execute(sql).unwrap_err();
            assert!(matches!(error, Error::Corrupt(_)), "{name}, {sql}: {error}");
        }
        // The failed statements changed nothing.
        let rows = run(&pair.ours, "SELECT a FROM t WHERE a + 0 > 0").unwrap();
        assert_eq!(rows.len(), 2, "{name}");
    }
}

#[test]
fn dropping_an_index_forgets_its_statistics() {
    let mut pair = Pair::new("index_samples");
    pair.conn
        .execute_batch(
            "CREATE TABLE t(a, b); CREATE INDEX i ON t(a); CREATE INDEX j ON t(b);
            INSERT INTO t VALUES (1, 1), (1, 2), (2, 3); ANALYZE;",
        )
        .unwrap();
    pair.reload();
    pair.ours.execute("DROP INDEX i").unwrap();
    for table in ["sqlite_stat1", "sqlite_stat4"] {
        let rows = run(&pair.ours, &format!("SELECT idx FROM {table}")).unwrap();
        assert!(!rows.is_empty(), "{table}");
        let is_other = |row: &Vec<Value>| *row == [Value::Text("j".to_owned())];
        assert!(rows.iter().all(is_other), "{table}: {rows:?}");
    }
}

#[test]
fn plans_have_the_words_of_sqlite() {
    let mut pair = Pair::new("index_plans");
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b, c TEXT COLLATE NOCASE, d INT, e);
        CREATE INDEX i ON t(a, b); CREATE INDEX n ON t(c); CREATE UNIQUE INDEX u ON t(d, e DESC);
        CREATE TABLE s(x PRIMARY KEY, y UNIQUE);
        CREATE TABLE q(u UNIQUE, v, w); CREATE INDEX v ON q(v);
        CREATE TABLE two(x, y); CREATE INDEX x ON two(x);",
    );
    let queries = [
        "SELECT * FROM q WHERE u = 1 AND v = 2",
        "SELECT * FROM t",
        "SELECT * FROM t AS other WHERE other.a = 1",
        "SELECT * FROM t WHERE a = 1 AND b > 2",
        "SELECT * FROM t WHERE a = 1 AND b > 2 AND b <= 3",
        "SELECT * FROM t WHERE b = 1 AND a BETWEEN 1 AND 2",
        "SELECT a, b FROM t",
        "SELECT a, b, id FROM t WHERE b = 5",
        "SELECT * FROM t WHERE b = 5",
        "SELECT * FROM t WHERE id = 5",
        "SELECT * FROM t WHERE rowid > 5 AND 9 > rowid",
        "SELECT * FROM t WHERE a IS NULL",
        "SELECT * FROM t WHERE a IS 5",
        "SELECT * FROM t WHERE c = 'x'",
        "SELECT * FROM t WHERE c = 'x' COLLATE BINARY",
        "SELECT * FROM t WHERE c > 5",
        "SELECT * FROM t WHERE d = '5' AND e < 3",
        "SELECT * FROM t WHERE d = 5 AND e = 3 AND a = 1",
        "SELECT * FROM t WHERE d + 0 = 5",
        "SELECT * FROM t WHERE 5 BETWEEN a AND 9",
        "SELECT * FROM t WHERE 5 BETWEEN 1 AND a",
        "SELECT * FROM t WHERE a = b",
        "SELECT * FROM t WHERE a = 1 OR b = 2",
        "SELECT * FROM s WHERE x = 1 AND y = 2",
        "SELECT 1",
        "SELECT 1 LIMIT 0",
        "INSERT INTO s VALUES (1, 2)",
        "INSERT INTO s SELECT a, b FROM t WHERE a > 5",
        "UPDATE t SET b = 1 WHERE a = 5",
        "UPDATE t SET a = a + 1 WHERE a > 5",
        "DELETE FROM t WHERE id = 5",
        "DELETE FROM t WHERE c < 'x'",
    ];
    for sql in queries {
        // To find the rows that change, an index alone is enough for us. SQLite deletes them
        // at the same time, so it needs the table too.
        let ours = our_plan(&pair.ours, sql);
        let is_change = sql.starts_with("UPDATE") || sql.starts_with("DELETE");
        let covering = if is_change { "COVERING " } else { "" };
        let ours: Vec<String> = ours.iter().map(|line| line.replace(covering, "")).collect();
        assert_eq!(ours, sqlite_plan(&pair.conn, sql), "{sql}");
    }
    // With a few rows, a search has less to offer.
    pair.run_all(
        "INSERT INTO two VALUES (1, 1), (2, 2);
        INSERT INTO t(a, b, c, d) VALUES (1, 1, 1, 1), (1, 2, 2, 2), (1, 3, 3, 3), (1, 4, 4, 4);
        ANALYZE;",
    );
    forget_samples(&pair.conn);
    for (sql, plan) in [
        ("SELECT * FROM t WHERE a = 1", "SCAN t"),
        (
            "SELECT * FROM t WHERE d = 1",
            "SEARCH t USING INDEX u (d=?)",
        ),
        ("SELECT a, b FROM t", "SCAN t USING COVERING INDEX i"),
        ("SELECT * FROM two WHERE x = 1", "SCAN two"),
    ] {
        assert_eq!(our_plan(&pair.ours, sql), [plan], "{sql}");
        assert_eq!(sqlite_plan(&pair.conn, sql), [plan], "{sql}");
    }
}

#[test]
fn analyze_counts_like_sqlite() {
    let mut pair = Pair::new("index_analyze");
    let counts = "SELECT tbl, idx, stat FROM sqlite_stat1";
    pair.run("ANALYZE").unwrap();
    assert_eq!(
        run(&pair.ours, counts).unwrap(),
        sqlite_run(&pair.conn, counts).unwrap()
    );
    pair.run_all(
        "CREATE TABLE t(a, b COLLATE NOCASE, c UNIQUE); CREATE INDEX ab ON t(a, b DESC);
        CREATE INDEX b ON t(b); CREATE TABLE plain(a); CREATE TABLE empty(a UNIQUE);
        INSERT INTO plain VALUES (1), (2);",
    );
    let mut rng = Rng(4);
    for count in [1, 1, 8, 30, 200] {
        for _ in 0..count {
            let a = ["NULL", "1", "2.0", "2", "'x'"][rng.below(5)];
            let b = ["NULL", "'x'", "'X'", "'y'"][rng.below(4)];
            pair.run(&format!("INSERT INTO t(a, b) VALUES ({a}, {b})"))
                .unwrap();
        }
        let sql = "UPDATE t SET c = rowid WHERE rowid % 9 > 0";
        assert!(pair.run(sql).is_ok());
        pair.run("ANALYZE").unwrap();
        let ours = sorted(run(&pair.ours, counts).unwrap());
        assert_eq!(ours, sorted(sqlite_run(&pair.conn, counts).unwrap()));
        assert_eq!(ours.len(), 4);
    }
    pair.run("DROP INDEX ab").unwrap();
    let ours = sorted(run(&pair.ours, counts).unwrap());
    assert_eq!(ours, sorted(sqlite_run(&pair.conn, counts).unwrap()));
    assert_eq!(ours.len(), 3);

    // Anybody can write nonsense into the table, and SQLite can write more words.
    for stat in [
        "''",
        "'x'",
        "NULL",
        "5",
        "x'31'",
        "'-1 -5'",
        "'0 0'",
        "'5 2 unordered'",
    ] {
        let sql = format!("UPDATE sqlite_stat1 SET stat = {stat}");
        pair.ours.execute(&sql).unwrap();
        let rows = run(&pair.ours, "SELECT a FROM t WHERE b = 'x'").unwrap();
        assert!(rows.len() > 50, "{stat}");
    }
    pair.ours
        .execute("UPDATE sqlite_stat1 SET idx = 5, tbl = NULL")
        .unwrap();
    run(&pair.ours, "SELECT a FROM t WHERE b = 'x'").unwrap();
}

#[test]
fn definitions_have_the_same_mistakes_as_in_sqlite() {
    let mut pair = Pair::new("index_definitions");
    pair.conn
        .execute_batch(
            "CREATE TABLE t(a, b); CREATE INDEX i ON t(a); CREATE VIEW v AS SELECT 1 AS a;
            CREATE TRIGGER g AFTER INSERT ON v BEGIN SELECT 1; END;
            CREATE TABLE u(a UNIQUE); INSERT INTO t VALUES (1, 2), (1, 3), (NULL, 2);",
        )
        .unwrap_err();
    pair.conn
        .execute_batch("CREATE TABLE u(a UNIQUE); INSERT INTO t VALUES (1, 2), (1, 3), (NULL, 2);")
        .unwrap();
    pair.reload();
    for (sql, message) in [
        ("CREATE INDEX x ON t(rowid)", "no such column: rowid"),
        ("CREATE INDEX x ON t(a, zz)", "no such column: zz"),
        ("CREATE INDEX T ON t(a)", "there is already a table named T"),
        (
            "CREATE INDEX IF NOT EXISTS t ON t(a)",
            "there is already a table named t",
        ),
        ("CREATE INDEX v ON t(a)", "there is already a table named v"),
        ("CREATE INDEX I ON t(b)", "index I already exists"),
        ("CREATE INDEX x ON nope(a)", "no such table: main.nope"),
        (
            "CREATE INDEX IF NOT EXISTS i ON nope(a)",
            "no such table: main.nope",
        ),
        (
            "CREATE INDEX sqlite_x ON t(a)",
            "object name reserved for internal use: sqlite_x",
        ),
        (
            "CREATE INDEX x ON sqlite_schema(name)",
            "table sqlite_master may not be indexed",
        ),
        ("CREATE INDEX x ON v(a)", "views may not be indexed"),
        (
            "CREATE INDEX x ON t(a COLLATE foo)",
            "no such collation sequence: foo",
        ),
        (
            "CREATE UNIQUE INDEX x ON t(a)",
            "UNIQUE constraint failed: t.a",
        ),
        ("DROP INDEX nope", "no such index: nope"),
        ("DROP INDEX t", "no such index: t"),
        (
            "DROP INDEX sqlite_autoindex_u_1",
            "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped",
        ),
        ("CREATE TABLE n(a, UNIQUE (zz))", "no such column: zz"),
    ] {
        assert_eq!(pair.run(sql), Err(message.to_owned()), "{sql}");
    }
    for sql in [
        "CREATE INDEX IF NOT EXISTS i ON t(nope)",
        "CREATE UNIQUE INDEX x ON t(a, b)",
        "DROP INDEX IF EXISTS nope",
        "CREATE INDEX g ON t(b)",
        "DROP INDEX G",
        "create  unique index if not exists \"odd name\" on t ( b, a desc ) -- end\n;",
        "CREATE INDEX /* 1 */ late /* 2 */ ON t(a) /* 3 */",
        "CREATE TABLE many(a UNIQUE UNIQUE, b PRIMARY KEY, c, UNIQUE (b DESC), UNIQUE (a, b),
            UNIQUE (a COLLATE NOCASE), UNIQUE (b, a), UNIQUE (A, B))",
        "CREATE TABLE \"a b\"(id INTEGER, x, PRIMARY KEY (id), UNIQUE (id), UNIQUE (id, x))",
        "INSERT INTO many VALUES (1, 2, 3), (NULL, NULL, 3), (NULL, NULL, 3)",
    ] {
        // The comments must stay, so this cannot use `run_all`.
        pair.run(sql).unwrap();
    }
    pair.finish(&["t", "u", "many", "a b"]);
}

#[test]
fn a_broken_rule_names_the_index_that_sqlite_names() {
    let mut pair = Pair::new("index_conflicts");
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a UNIQUE, b, c, UNIQUE (b, c));
        CREATE UNIQUE INDEX late ON t(c); CREATE TABLE s(a INT PRIMARY KEY, b INT) STRICT;
        INSERT INTO t VALUES (1, 1, 1, 1), (2, 2, 2, 2), (3, NULL, NULL, NULL);",
    );
    for (sql, message) in [
        ("INSERT INTO t VALUES (1, 1, 1, 1)", "t.id"),
        ("INSERT INTO t VALUES (9, 1, 1, 1)", "t.c"),
        ("UPDATE t SET b = 1, c = 1 WHERE id = 2", "t.c"),
        ("UPDATE t SET a = 1", "t.a"),
        ("INSERT INTO t(a) VALUES (9), (9)", "t.a"),
        ("INSERT INTO s VALUES (1, 1), (1, 2)", "s.a"),
    ] {
        let message = format!("UNIQUE constraint failed: {message}");
        assert_eq!(pair.run(sql), Err(message), "{sql}");
    }
    let message = "NOT NULL constraint failed: s.a";
    let sql = "INSERT INTO s VALUES (NULL, 1)";
    assert_eq!(pair.run(sql), Err(message.to_owned()));
    pair.run_all(
        "DROP INDEX late; INSERT INTO t(a) VALUES (NULL), (NULL);
        UPDATE t SET a = a, b = b, c = c; UPDATE t SET id = id + 1 WHERE id = 5;",
    );
    let message = "UNIQUE constraint failed: t.b, t.c";
    let sql = "INSERT INTO t VALUES (9, 9, 1, 1)";
    assert_eq!(pair.run(sql), Err(message.to_owned()));
    // One new row can replace more than one old row, but it counts only once.
    let sql = "INSERT OR REPLACE INTO t VALUES (1, 2, 9, 9)";
    assert_eq!(pair.run(sql), Ok(1));
    pair.assert_same_rows("t", sql);
    pair.finish(&["t", "s"]);
}

#[test]
fn deleted_entries_give_their_pages_back() {
    let mut pair = Pair::with_page_size("index_free", 512);
    pair.run_all("CREATE TABLE t(a, b); BEGIN;");
    for i in 0..600 {
        // Some entries need overflow pages.
        let size = if i % 40 == 0 { 700 } else { 20 };
        let text = "x".repeat(2 * size);
        pair.run(&format!("INSERT INTO t VALUES ('{text}{i}', {i})"))
            .unwrap();
    }
    pair.run_all("COMMIT;");
    let free_pages = |pair: &Pair| -> (u32, u32) {
        let copy = TempDb::new("index_free_copy");
        copy.write(&pair.file.saved_bytes());
        let conn = copy.connect();
        assert_eq!(pragma::<String>(&conn, "integrity_check"), "ok");
        (pragma(&conn, "freelist_count"), pragma(&conn, "page_count"))
    };
    let (_, table_pages) = free_pages(&pair);
    pair.run("CREATE INDEX i ON t(a)").unwrap();
    let (free, with_index) = free_pages(&pair);
    assert_eq!(free, 0);
    pair.run("DROP INDEX i").unwrap();
    assert_eq!(free_pages(&pair), (with_index - table_pages, with_index));

    pair.run("CREATE INDEX i ON t(a)").unwrap();
    pair.run("DELETE FROM t").unwrap();
    // The table, the index, and the schema need one page each.
    assert_eq!(free_pages(&pair), (with_index - 3, with_index));
    assert_eq!(
        run(&pair.ours, "SELECT a FROM t WHERE a > ''")
            .unwrap()
            .len(),
        0
    );
}

/// Queries can ignore an index that we cannot read, but changes cannot.
#[test]
fn unknown_kinds_of_indexes_only_stop_changes() {
    let mut pair = Pair::new("index_unknown");
    pair.conn
        .execute_batch(
            "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 2), (3, 4);
            CREATE INDEX partial ON t(a) WHERE a > 2; CREATE INDEX computed ON t(a + b);",
        )
        .unwrap();
    pair.reload();
    let rows = run(&pair.ours, "SELECT b FROM t WHERE a = 1").unwrap();
    assert_eq!(rows, [[Value::Integer(2)]]);
    assert_eq!(
        our_plan(&pair.ours, "SELECT b FROM t WHERE a = 1"),
        ["SCAN t"]
    );
    for sql in [
        "INSERT INTO t VALUES (5, 6)",
        "UPDATE t SET a = 1",
        "DELETE FROM t",
    ] {
        let error = pair.ours.execute(sql).unwrap_err();
        assert!(matches!(error, Error::Unsupported(_)), "{sql}: {error}");
    }
    pair.run("DROP INDEX partial").unwrap();
    pair.run("DROP INDEX computed").unwrap();
    pair.run("INSERT INTO t VALUES (5, 6)").unwrap();

    // A trigger can have the name of an index, and it stays.
    pair.conn
        .execute_batch(
            "CREATE INDEX twin ON t(a);
            CREATE TRIGGER twin AFTER INSERT ON t BEGIN SELECT 1; END;",
        )
        .unwrap();
    pair.reload();
    pair.run("DROP INDEX twin").unwrap();
    let left = "SELECT type, name FROM sqlite_schema WHERE name = 'twin'";
    assert_eq!(run(&pair.ours, left).unwrap().len(), 1);
    pair.finish(&["t"]);
}

/// Old versions of SQLite wrote `DESC` into the definition, but sorted upwards.
#[test]
fn old_files_have_no_descending_indexes() {
    let db = TempDb::new("index_legacy");
    let conn = db.connect();
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_LEGACY_FILE_FORMAT,
        true,
    )
    .unwrap();
    conn.execute_batch(
        "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'x'), (2, 'y'), (3, 'z');
        CREATE INDEX i ON t(a DESC);",
    )
    .unwrap();
    drop(conn);
    assert_eq!(db.read()[47], 1);
    let ours = Database::open(db.path()).unwrap();
    let sql = "SELECT b FROM t WHERE a >= 2";
    assert_eq!(our_plan(&ours, sql), ["SEARCH t USING INDEX i (a>?)"]);
    let rows = run(&ours, sql).unwrap();
    assert_eq!(rows, sqlite_run(&db.connect(), sql).unwrap());
    assert_eq!(rows.len(), 2);
}

/// Reads and changes a file with random damage. Every result is fine, except a panic or a hang.
#[test]
fn damaged_indexes_never_cause_a_panic() {
    let mut pair = Pair::with_page_size("index_damaged", 512);
    pair.run_all("CREATE TABLE t(a, b UNIQUE); CREATE INDEX i ON t(a, b DESC); BEGIN;");
    pair.run(&format!(
        "INSERT INTO t VALUES ('{}', 'long')",
        "x".repeat(900)
    ))
    .unwrap();
    for i in 0..300 {
        pair.run(&format!(
            "INSERT INTO t VALUES ({} || 'some text', {i})",
            i % 30
        ))
        .unwrap();
    }
    pair.run_all("DELETE FROM t WHERE b % 7 = 3; COMMIT;");
    let original = pair.file.saved_bytes();
    let counts = thread::scope(|scope| {
        let threads: Vec<_> = (0..4)
            .map(|first| {
                let original = &original;
                scope.spawn(move || change_damaged_files((first..1500).step_by(4), original))
            })
            .collect();
        let counts = threads.into_iter().map(|thread| thread.join().unwrap());
        counts.fold((0, 0), |sum, n| (sum.0 + n.0, sum.1 + n.1))
    });
    let (errors, wrong) = counts;
    assert!(errors > 500, "{errors}");
    assert!(wrong > 50, "{wrong}");
}

/// Returns how many errors there were, and how many indexes did not match their table.
fn change_damaged_files(seeds: impl Iterator<Item = u64>, original: &[u8]) -> (u32, u32) {
    let (mut errors, mut wrong) = (0, 0);
    for seed in seeds {
        let mut rng = Rng(seed);
        let mut bytes = original.to_vec();
        for _ in 0..=rng.below(5) {
            let page = 1 + rng.below(bytes.len() / 512 - 1);
            let area = [16, 512][rng.below(2)];
            let at = page * 512 + rng.below(area);
            bytes[at] = rng.next().to_le_bytes()[0] >> rng.below(8);
        }
        let mut db = open(&TestDisk::with_database(bytes));
        for _ in 0..6 {
            let n = rng.below(310);
            let sql = match rng.below(9) {
                0 => format!("INSERT OR REPLACE INTO t VALUES ({n}, {n})"),
                1 => format!("UPDATE t SET a = {n} WHERE b > {n}"),
                2 => format!("UPDATE OR REPLACE t SET b = b + 1 WHERE b < {n}"),
                3 => format!("DELETE FROM t WHERE b = {n}"),
                4 => "DROP INDEX i".to_owned(),
                5 => "ANALYZE".to_owned(),
                6 => "CREATE INDEX new ON t(b, a)".to_owned(),
                7 => format!("SELECT * FROM t WHERE b >= {n}"),
                _ => "SELECT a, b FROM t WHERE a > '2'".to_owned(),
            };
            match db.execute(&sql) {
                Err(Error::Corrupt(message)) if message.contains("does not match") => wrong += 1,
                Err(_) => errors += 1,
                Ok(_) => {}
            }
        }
    }
    (errors, wrong)
}

#[test]
fn a_cursor_walks_over_the_entries_of_an_index() {
    let mut pair = Pair::with_page_size("index_cursor", 512);
    pair.run_all("CREATE TABLE t(a); CREATE INDEX i ON t(a DESC);");
    for i in 0..300 {
        pair.run(&format!("INSERT INTO t VALUES ({})", i * 7 % 300))
            .unwrap();
    }
    let mut index = pair.ours.index("I").unwrap();
    let mut entries = Vec::new();
    let mut levels = Vec::new();
    let mut found = index.first().unwrap();
    while found {
        entries.push(index.entry().unwrap().unwrap()[0].clone());
        levels.push(index.path().count());
        found = index.advance().unwrap();
    }
    assert_eq!(
        entries,
        (0..300).rev().map(Value::Integer).collect::<Vec<_>>()
    );
    // Some entries are on interior pages, which a table tree does not have.
    assert!(levels.contains(&1) && levels.contains(&2), "{levels:?}");
    drop(index);

    // After an error, a cursor is not on an entry.
    let mut errors = 0;
    let bytes = pair.file.saved_bytes();
    for page in 2..bytes.len() / 512 {
        let mut bytes = bytes.clone();
        bytes[page * 512] = 0;
        let db = open(&TestDisk::with_database(bytes));
        let Ok(mut index) = db.index("i") else {
            continue;
        };
        let mut result = index.first();
        while let Ok(true) = result {
            result = index.advance();
        }
        errors += u32::from(result.is_err());
        assert_eq!(index.entry().unwrap(), None);
        assert_eq!(index.path().count(), 0);
    }
    assert!(errors > 5, "{errors}");

    let error = pair.ours.index("t").unwrap_err();
    assert_eq!(error.to_string(), "no such index: t");
    assert!(sqlite_execute(&pair.conn, "DROP INDEX t").is_err());
}

/// `CREATE INDEX` fills the pages from the bottom, so the ends of the pages need care.
#[test]
fn new_indexes_have_a_correct_tree_for_every_size() {
    let load = |pair: &Pair, rows: usize, longest: usize| {
        let sql = format!(
            "BEGIN; DROP TABLE IF EXISTS t; CREATE TABLE t(a, b);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})
            INSERT INTO t SELECT (i * 7919) % 1009, printf('%.*c', (i * i * 31) % {longest}, 'x')
            FROM n WHERE {rows} > 0; COMMIT;"
        );
        pair.conn.execute_batch(&sql).unwrap();
    };
    thread::scope(|scope| {
        // With small pages, one more row can fill a page, or a whole level of the tree.
        for first in 0..4 {
            scope.spawn(move || {
                let mut pair = Pair::with_page_size(&format!("index_load_{first}"), 512);
                for rows in (first..260).step_by(4) {
                    load(&pair, rows, 300);
                    pair.reload();
                    pair.run("CREATE INDEX i ON t(b, a DESC)").unwrap();
                    let file = TempDb::new(&format!("index_load_{first}_ours"));
                    file.write(&pair.file.saved_bytes());
                    assert_healthy(&file);
                }
            });
        }
        for (page_size, rows, longest) in [
            (512, 9_000, 40),
            (1024, 3_000, 2_000),
            (4096, 20_000, 90),
            (65_536, 500, 40_000),
        ] {
            scope.spawn(move || {
                let mut pair = Pair::with_page_size(&format!("index_load_{page_size}"), page_size);
                load(&pair, rows, longest);
                pair.reload();
                for sql in [
                    "CREATE INDEX i ON t(a, b COLLATE NOCASE)",
                    "CREATE INDEX j ON t(b DESC)",
                ] {
                    pair.run(sql).unwrap();
                }
                // Full pages must also survive later changes.
                let pages = pair.file.saved_bytes().len() / page_size;
                let expected: usize = pragma::<i64>(&pair.conn, "page_count").try_into().unwrap();
                assert!(
                    pages <= expected + expected / 50,
                    "{pages}, SQLite: {expected}"
                );
                pair.run("DELETE FROM t WHERE a BETWEEN 100 AND 180")
                    .unwrap();
                pair.run("INSERT INTO t SELECT a + 1, b || a FROM t WHERE a < 50")
                    .unwrap();
                pair.finish(&["t"]);
            });
        }
    });
}

#[test]
fn a_failed_create_index_leaves_nothing() {
    let mut pair = Pair::new("index_load_fails");
    pair.conn
        .execute_batch(
            "CREATE TABLE t(a, b);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 30000)
            INSERT INTO t SELECT (i * 7919) % 30011, printf('%.*c', i % 200, 'x') FROM n;
            INSERT INTO t VALUES (NULL, 1), (NULL, 1);",
        )
        .unwrap();
    pair.reload();
    let before = pair.file.saved_bytes();
    // The last row has a value that another row already has.
    pair.run("INSERT INTO t VALUES (17, 1)").unwrap();
    pair.run("CREATE UNIQUE INDEX i ON t(a)").unwrap_err();
    pair.run("DELETE FROM t WHERE b = 1 AND a = 17").unwrap();
    // More than 3 MB of entries need the temporary file.
    let create = "CREATE UNIQUE INDEX i ON t(a, b)";
    for operations in [0, 1, 20, 60] {
        pair.file.fail_after_temporary(Some(operations));
        assert!(matches!(pair.ours.execute(create), Err(Error::Io(_))));
    }
    pair.file.fail_after_temporary(None);
    assert_eq!(pair.file.saved_bytes().len(), before.len());
    pair.run(create).unwrap();
    pair.run("DROP INDEX i").unwrap();
    pair.run("CREATE UNIQUE INDEX i ON t(a)").unwrap();
    pair.finish(&["t"]);
}

/// The disk fails at every possible moment of `CREATE INDEX`.
#[test]
fn a_new_index_is_complete_or_not_there() {
    let theirs = TempDb::with_page_size("index_disk_errors", 512);
    let conn = theirs.connect();
    conn.execute_batch(
        "CREATE TABLE t(a, b);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
        INSERT INTO t SELECT i * 7919 % 307, printf('%.*c', i % 90, 'x') FROM n;",
    )
    .unwrap();
    let create = "CREATE UNIQUE INDEX i ON t(b, a)";
    let count = "SELECT count(*) FROM sqlite_schema WHERE type = 'index'";
    for (fails_to_read, in_transaction) in [(true, false), (true, true), (false, false)] {
        let mut failures = 0;
        loop {
            let disk = TestDisk::with_database(theirs.read());
            let mut db = open(&disk);
            if in_transaction {
                db.execute("BEGIN; INSERT INTO t VALUES (500, 'new')")
                    .unwrap();
            }
            if fails_to_read {
                disk.fail_after_reads(Some(failures));
            } else {
                disk.fail_after(Some(failures));
            }
            let result = db.execute(create);
            disk.fail_after_reads(None);
            disk.fail_after(None);
            if in_transaction {
                db.execute("COMMIT").unwrap();
            }
            drop(db);

            let copy = TempDb::with_page_size("index_disk_errors_copy", 512);
            copy.write(&disk.saved_bytes());
            assert_healthy(&copy);
            let conn = copy.connect();
            let rows: i64 = conn
                .query_row("SELECT count(*) FROM t", [], |row| row.get(0))
                .unwrap();
            assert_eq!(rows, if in_transaction { 301 } else { 300 });
            let indexes: i64 = conn.query_row(count, [], |row| row.get(0)).unwrap();
            // If only the last sync fails, the complete index is already in the log.
            if fails_to_read || result.is_ok() {
                assert_eq!(indexes, i64::from(result.is_ok()), "{failures}: {result:?}");
            }
            if result.is_ok() {
                break;
            }
            failures += 1;
        }
        assert!(failures > 20, "only {failures} moments");
    }
}
