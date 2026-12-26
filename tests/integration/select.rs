//! `ORDER BY`, aggregate functions, `GROUP BY`, and joins.

use std::fmt::Write;
use std::thread;

use literust::{Database, Error, Value};

use crate::change::Pair;
use crate::index::{our_plan, sorted, sqlite_plan};
use crate::query::{OPERANDS, SHAPES, assert_same, open_both, random_table, run, sqlite_run};
use crate::support::{Rng, TempDb, TestDisk, random_expr};

fn pick<'a>(rng: &mut Rng, list: &[&'a str]) -> &'a str {
    list[rng.below(list.len())]
}

fn small_expr(rng: &mut Rng, operands: &[&str]) -> String {
    let depth = [0, 0, 0, 1, 1, 2][rng.below(6)];
    random_expr(rng, depth, &SHAPES, operands)
}

fn order_by(terms: &[String]) -> String {
    if terms.is_empty() {
        return String::new();
    }
    format!(" ORDER BY {}", terms.join(", "))
}

/// Returns up to three random `ORDER BY` terms.
fn random_order(
    rng: &mut Rng,
    columns: usize,
    mut term: impl FnMut(&mut Rng) -> String,
) -> Vec<String> {
    let count = [0, 1, 1, 2, 3][rng.below(5)];
    (0..count)
        .map(|_| {
            let mut sql = match rng.below(4) {
                0 => (rng.below(columns) + 1).to_string(),
                _ => term(rng),
            };
            sql += pick(rng, &["", "", "", " COLLATE NOCASE", " COLLATE RTRIM"]);
            sql += pick(rng, &["", "", " ASC", " DESC", " DESC"]);
            sql += pick(rng, &["", "", "", " NULLS FIRST", " NULLS LAST"]);
            sql
        })
        .collect()
}

fn random_limit(rng: &mut Rng) -> &'static str {
    pick(
        rng,
        &[
            "",
            "",
            "",
            "",
            " LIMIT 1",
            " LIMIT 5",
            " LIMIT 3 OFFSET 2",
            " LIMIT 7 OFFSET 30",
            " LIMIT -1 OFFSET 4",
            " LIMIT 4 OFFSET -3",
            " LIMIT 0",
        ],
    )
}

/// Returns a random call of an aggregate function.
fn random_call(rng: &mut Rng) -> String {
    let name = pick(
        rng,
        &[
            "count",
            "sum",
            "sum",
            "avg",
            "total",
            "min",
            "min",
            "max",
            "max",
            "group_concat",
        ],
    );
    match rng.below(12) {
        0 | 1 => "count(*)".to_owned(),
        2 => "string_agg(s, c)".to_owned(),
        3 => "group_concat(n, x)".to_owned(),
        _ => format!("{name}({})", small_expr(rng, &OPERANDS)),
    }
}

fn grouped_query(rng: &mut Rng) -> String {
    let calls: Vec<String> = (0..4).map(|_| random_call(rng)).collect();
    // Most expressions use the results. The others read a column from a row of the group.
    let mut operands: Vec<&str> = calls.iter().map(String::as_str).collect();
    operands.extend(["n", "s", "c", "1", "'a'"]);
    let columns: Vec<String> = (0..3).map(|_| small_expr(rng, &operands)).collect();
    let mut sql = format!("SELECT {}, {} FROM t", calls[0], columns.join(", "));
    if rng.below(3) == 0 {
        write!(sql, " WHERE {}", small_expr(rng, &OPERANDS)).unwrap();
    }
    let keys: Vec<String> = (0..rng.below(4))
        .map(|_| small_expr(rng, &OPERANDS))
        .collect();
    if !keys.is_empty() {
        write!(sql, " GROUP BY {}", keys.join(", ")).unwrap();
    }
    if rng.below(3) == 0 {
        write!(sql, " HAVING {}", small_expr(rng, &operands)).unwrap();
    }
    // The order of groups with the same values is free. With all keys, no two groups are equal.
    let mut order = match rng.below(2) {
        0 => Vec::new(),
        _ => random_order(rng, 4, |rng| small_expr(rng, &operands)),
    };
    let direction = pick(rng, &["", " DESC", " NULLS LAST"]);
    order.extend(keys.iter().map(|key| format!("{key}{direction}")));
    sql + &order_by(&order) + random_limit(rng)
}

fn sorted_query(rng: &mut Rng) -> String {
    let expr = |rng: &mut Rng| small_expr(rng, &OPERANDS);
    let mut sql = format!("SELECT id, {}, {} FROM t", expr(rng), expr(rng));
    if rng.below(3) == 0 {
        write!(sql, " WHERE {}", expr(rng)).unwrap();
    }
    sql += &order_by(&random_order(rng, 3, expr));
    sql + random_limit(rng)
}

/// How many random queries each thread compares.
const QUERIES: usize = 2_000;

/// Without an index, both engines read the rows in the same order, and both keep it for rows with
/// the same key. So even the order of equal rows must be the same.
#[test]
fn random_sorts_and_groups_are_the_same_as_in_sqlite() {
    thread::scope(|scope| {
        for seed in 0..4 {
            scope.spawn(move || {
                let mut rng = Rng(1000 + seed);
                let db = random_table(&format!("select_random_{seed}"), &mut rng);
                let (ours, conn) = (Database::open(db.path()).unwrap(), db.connect());
                let (mut with_rows, mut errors) = (0, 0);
                for i in 0..QUERIES {
                    let sql = if i % 2 == 0 {
                        grouped_query(&mut rng)
                    } else {
                        sorted_query(&mut rng)
                    };
                    match assert_same(&ours, &conn, &sql) {
                        Some(rows) => with_rows += usize::from(rows > 0),
                        None => errors += 1,
                    }
                }
                assert!(
                    with_rows > QUERIES / 2 && errors < QUERIES / 5,
                    "{with_rows}, {errors}"
                );
            });
        }
    });
}

/// Three small tables with many equal values, so that the joins find something.
fn join_tables(rng: &mut Rng) -> String {
    let mut sql = "CREATE TABLE a(id INTEGER PRIMARY KEY, n INT, s TEXT, x);
        CREATE TABLE b(n INT, s TEXT COLLATE NOCASE, x, y REAL);
        CREATE TABLE c(id INTEGER PRIMARY KEY, a INT, b TEXT, z);"
        .to_owned();
    let values = [
        "NULL", "0", "1", "1", "2", "3", "4", "'1'", "'2'", "'a'", "'A'", "'b'", "'b '", "1.0",
        "2.5", "x'61'",
    ];
    for (table, first, count) in [("a", "NULL, ", 14), ("b", "", 11), ("c", "NULL, ", 8)] {
        for _ in 0..count {
            let row: Vec<&str> = (0..if table == "b" { 4 } else { 3 })
                .map(|_| pick(rng, &values))
                .collect();
            writeln!(
                sql,
                "INSERT INTO {table} VALUES ({first}{});",
                row.join(", ")
            )
            .unwrap();
        }
    }
    for (i, columns) in [
        "a(n)",
        "a(s, x)",
        "b(n, s)",
        "b(s DESC)",
        "b(x COLLATE NOCASE, y)",
        "c(a, b, z)",
        "c(b)",
        "a(x, n DESC)",
    ]
    .iter()
    .enumerate()
    {
        if rng.below(2) == 0 {
            writeln!(sql, "CREATE INDEX i{i} ON {columns};").unwrap();
        }
    }
    if rng.below(2) == 0 {
        sql += "ANALYZE;";
    }
    sql
}

/// The columns of each table, and one that is different in every row.
const JOIN_COLUMNS: [(&str, &[&str]); 3] = [
    ("a", &["id", "n", "s", "x", "rowid"]),
    ("b", &["rowid", "n", "s", "x", "y"]),
    ("c", &["id", "a", "b", "z"]),
];

fn join_query(rng: &mut Rng) -> String {
    let count = [2, 2, 2, 3, 3, 4][rng.below(6)];
    let tables: Vec<usize> = (0..count).map(|_| rng.below(3)).collect();
    let mut columns = Vec::new();
    let mut ids = Vec::new();
    for (i, table) in tables.iter().enumerate() {
        let (_, names) = JOIN_COLUMNS[*table];
        ids.push(format!("t{i}.{}", names[0]));
        columns.push(
            names
                .iter()
                .map(|name| format!("t{i}.{name}"))
                .collect::<Vec<_>>(),
        );
    }
    let any = |rng: &mut Rng| {
        let names = &columns[rng.below(count)];
        names[rng.below(names.len())].clone()
    };
    // Conditions between two tables, or between a table and a value.
    let condition = |rng: &mut Rng| {
        let op = pick(rng, &["=", "=", "=", "=", "=", "<", ">=", "IS", "<>"]);
        let right = match rng.below(5) {
            0 => pick(rng, &["1", "2", "'a'", "'b'", "NULL", "'1'"]).to_owned(),
            1 => format!("{} + 1", any(rng)),
            2 => format!("{} COLLATE NOCASE", any(rng)),
            _ => any(rng),
        };
        match rng.below(12) {
            0 => format!("{} BETWEEN {} AND {right}", any(rng), any(rng)),
            1 => format!("({} {op} {right} OR {} = {})", any(rng), any(rng), any(rng)),
            2 => format!("{} IN ({right}, {})", any(rng), any(rng)),
            _ => format!("{} {op} {right}", any(rng)),
        }
    };

    let mut from = String::new();
    for (i, table) in tables.iter().enumerate() {
        let name = JOIN_COLUMNS[*table].0;
        from += match (i, rng.below(3)) {
            (0, _) => "",
            (_, 0) => ", ",
            (_, 1) => " JOIN ",
            _ => " CROSS JOIN ",
        };
        write!(from, "{name} AS t{i}").unwrap();
        // Most joins have a condition, or there are too many rows.
        if i > 0 && rng.below(6) > 0 {
            write!(from, " ON {}", condition(rng)).unwrap();
            if rng.below(4) == 0 {
                write!(from, " AND {}", condition(rng)).unwrap();
            }
        }
    }
    let filter = match rng.below(3) {
        0 => String::new(),
        _ => format!(" WHERE {}", condition(rng)),
    };
    if rng.below(4) == 0 {
        // Equal keys can still look different, such as 'a' and 'A', or 1 and 1.0. Which one of
        // them represents the group depends on the order of the loops, and that is free.
        let key = any(rng);
        return format!(
            "SELECT count({key}), sum(typeof({key}) = 'text'), count(*), count({}), total({})
            FROM {from}{filter} GROUP BY {key} HAVING count(*) > {} ORDER BY {key} {}{}",
            any(rng),
            ids[0],
            rng.below(3),
            pick(rng, &["", "DESC"]),
            pick(rng, &["", "", " LIMIT 3"])
        );
    }
    // With all rowids at the end, no two rows are equal.
    let (first, second) = (any(rng), any(rng));
    format!(
        "SELECT {first}, {second}, {ids} FROM {from}{filter}
        ORDER BY {first} {}, {second} {}, {ids}{}",
        pick(rng, &["", "", "DESC"]),
        pick(rng, &["", "", "DESC", "COLLATE BINARY"]),
        pick(rng, &["", "", " LIMIT 5", " LIMIT 10 OFFSET 7"]),
        ids = ids.join(", ")
    )
}

#[test]
fn random_joins_are_the_same_as_in_sqlite() {
    thread::scope(|scope| {
        for seed in 0..4 {
            scope.spawn(move || {
                let mut rng = Rng(2000 + seed);
                for round in 0..8 {
                    let sql = join_tables(&mut rng);
                    let name = format!("select_join_{seed}_{round}");
                    let (_db, ours, conn) = open_both(&name, &sql);
                    let mut with_rows = 0;
                    for _ in 0..200 {
                        let sql = join_query(&mut rng);
                        let rows = assert_same(&ours, &conn, &sql).expect(&sql);
                        with_rows += usize::from(rows > 0);
                    }
                    assert!(with_rows > 80, "{with_rows}");
                }
            });
        }
    });
}

/// Sums are exact as long as possible, and a rounding error does not get lost.
#[test]
fn random_sums_are_the_same_as_in_sqlite() {
    let numbers = [
        "0",
        "1",
        "-1",
        "3",
        "9223372036854775807",
        "-9223372036854775807 - 1",
        "4611686018427387904",
        "-4611686018427387904",
        "9007199254740993",
        "-9007199254740991",
        "0.1",
        "0.2",
        "-0.3",
        "1e16",
        "-1e16",
        "1e300",
        "-1e300",
        "1.7e308",
        "9e999",
        "-9e999",
        "123456789.123456789",
        "NULL",
        "'12'",
        "'1e3'",
        "'abc'",
        "x'3132'",
        "4503599627370497",
        "1e-300",
        "-0.0",
        "9223372036854775807.0",
    ];
    let db = TempDb::create("select_sums", "CREATE TABLE t(g, x)");
    let conn = db.connect();
    conn.execute_batch("BEGIN").unwrap();
    let mut rng = Rng(3000);
    for group in 0..1_500 {
        // Few different numbers find more special cases, such as two infinities.
        let few: Vec<&str> = (0..=rng.below(5))
            .map(|_| pick(&mut rng, &numbers))
            .collect();
        let rows: Vec<String> = (0..rng.below(12))
            .map(|_| format!("({group}, {})", pick(&mut rng, &few)))
            .collect();
        if rows.is_empty() {
            continue;
        }
        let sql = format!("INSERT INTO t VALUES {}", rows.join(", "));
        conn.execute_batch(&sql).unwrap();
    }
    conn.execute_batch("CREATE INDEX i ON t(g); COMMIT")
        .unwrap();
    let ours = Database::open(db.path()).unwrap();
    let sql =
        "SELECT g, avg(x), total(x), count(x), typeof(sum(CAST(x AS REAL))) FROM t GROUP BY g";
    assert!(assert_same(&ours, &conn, sql).unwrap() > 1_000);
    let (mut sums, mut errors) = (0, 0);
    for group in 0..1_500 {
        let sql = format!("SELECT sum(x), typeof(sum(x)) FROM t WHERE g = {group}");
        let result = run(&ours, &sql).map_err(|error| error.to_string());
        let expected = sqlite_run(&conn, &sql).map_err(|error| error.to_string());
        assert_eq!(result, expected, "{sql}");
        match result {
            Ok(_) => sums += 1,
            Err(_) => errors += 1,
        }
    }
    assert!(sums > 1_000 && errors > 50, "{sums}, {errors}");
}

#[test]
fn aggregates_without_rows_still_give_one_row() {
    let sql = "CREATE TABLE t(a, b); CREATE TABLE full(a, b);
        INSERT INTO full VALUES (2, 'two'), (NULL, 'none'), (3, 'three'), (1, 'one'), (3, 'last')";
    let (_db, ours, conn) = open_both("select_empty", sql);
    for (sql, rows) in [
        (
            "SELECT count(*), count(a), sum(a), total(a), avg(a), min(a), group_concat(a) FROM t",
            1,
        ),
        ("SELECT a, count(*) FROM t", 1),
        ("SELECT count(*) FROM t HAVING count(*) > 0", 0),
        ("SELECT 'x', count(a) FROM t HAVING count(*) = 0", 1),
        ("SELECT count(*) FROM t GROUP BY a", 0),
        ("SELECT count(*) FROM t GROUP BY 'constant'", 0),
        ("SELECT count(*), max(5), sum(1.5)", 1),
        ("SELECT count(*) WHERE 0", 1),
        ("SELECT count(*) FROM full LIMIT 0", 0),
        ("SELECT count(*) FROM full LIMIT 5 OFFSET 1", 0),
        // Other columns come from the row with the smallest or largest value.
        ("SELECT b, max(a) FROM full", 1),
        ("SELECT b, min(a) FROM full", 1),
        ("SELECT min(a), max(a), b FROM full", 1),
        ("SELECT max(a), min(a), b FROM full", 1),
        ("SELECT b, count(*) FROM full ORDER BY max(a)", 1),
        ("SELECT min(a), b FROM full HAVING max(a) > 0", 1),
        ("SELECT b, max(a) FROM full WHERE a IS NULL", 1),
        ("SELECT b, max(a) FROM full WHERE a > 100", 1),
        ("SELECT max(a) + 1, b FROM full GROUP BY a > 2", 3),
        ("SELECT a, max(a, 2), b FROM full GROUP BY max(a, 2)", 3),
        ("SELECT max(DISTINCT a) FROM full", 1),
    ] {
        assert_eq!(assert_same(&ours, &conn, sql), Some(rows), "{sql}");
    }
}

const NAME_TABLES: &str =
    "CREATE TABLE t(a, b COLLATE NOCASE); CREATE TABLE u(a, c); CREATE TABLE r(rowid, x);
        INSERT INTO t VALUES (1, 'x'), (2, 'B'), (3, 'a'), (-2, 'A'), (NULL, 'b');
        INSERT INTO u VALUES (1, 10), (2, 20), (2, 30), (4, 40);
        INSERT INTO r VALUES (7, 1), (6, 2)";

/// Queries with every kind of name. Many of them are mistakes.
const NAME_QUERIES: [&str; 93] = [
    "SELECT a AS b, b AS a FROM t ORDER BY a",
    "SELECT a AS b, b AS a FROM t ORDER BY a + 0",
    "SELECT a AS b, b AS a FROM t ORDER BY a COLLATE BINARY",
    "SELECT -a AS n FROM t WHERE n > 0 ORDER BY n",
    "SELECT -a AS n, count(*) FROM t GROUP BY n HAVING n < 2 ORDER BY n",
    "SELECT -a AS a, count(*) FROM t GROUP BY a",
    "SELECT abs(a) AS n FROM t GROUP BY N ORDER BY n DESC",
    "SELECT count(*) AS n FROM t GROUP BY n",
    "SELECT count(*) AS n FROM t WHERE n > 1",
    "SELECT count(*) AS n FROM t GROUP BY a > 0 HAVING n > 1 ORDER BY n",
    "SELECT a FROM t ORDER BY 1",
    "SELECT a FROM t ORDER BY +1",
    "SELECT a FROM t ORDER BY 1 + 0",
    "SELECT a FROM t ORDER BY 2",
    "SELECT a FROM t ORDER BY 0",
    "SELECT a FROM t ORDER BY -1",
    "SELECT a FROM t ORDER BY 1 COLLATE NOCASE",
    "SELECT a FROM t ORDER BY 1.0",
    "SELECT a FROM t ORDER BY '2'",
    "SELECT a FROM t ORDER BY 4294967297",
    "SELECT a, b FROM t ORDER BY b, 3",
    "SELECT * FROM t ORDER BY 2, 1",
    "SELECT a FROM t GROUP BY 1",
    "SELECT a FROM t GROUP BY 2",
    "SELECT a, count(*) FROM t GROUP BY 2",
    "SELECT a, b FROM t GROUP BY b, 5",
    "SELECT 1 FROM t HAVING a",
    "SELECT a FROM t HAVING a > 1",
    "SELECT a FROM t GROUP BY a HAVING a > 1",
    "SELECT a FROM t WHERE count(*) > 1",
    "SELECT a FROM t WHERE sum(a)",
    "SELECT a FROM t ORDER BY count(*)",
    "SELECT a FROM t HAVING count(*) > 1",
    "SELECT a FROM t ORDER BY max(b)",
    "SELECT a FROM t ORDER BY missing(1)",
    "SELECT a FROM t ORDER BY rowid, abs()",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY a, abs()",
    "SELECT a FROM t GROUP BY sum(a)",
    "SELECT sum(count(*)) FROM t",
    "SELECT sum(a + max(b)) FROM t",
    "SELECT sum() FROM t",
    "SELECT sum(a, b) FROM t",
    "SELECT sum(*) FROM t",
    "SELECT count(a, b) FROM t",
    "SELECT count() FROM t",
    "SELECT group_concat() FROM t",
    "SELECT group_concat(a, b, a) FROM t",
    "SELECT string_agg(a) FROM t",
    "SELECT min() FROM t",
    "SELECT max(*) FROM t",
    "SELECT abs(*) FROM t",
    "SELECT total(a) FROM t LIMIT count(*)",
    "SELECT a FROM t LIMIT a",
    "SELECT a FROM t, u",
    "SELECT t.a, u.a FROM t, u WHERE t.a = u.a",
    "SELECT * FROM t, u WHERE t.a = u.a ORDER BY c",
    "SELECT u.*, t.b, u.* FROM t JOIN u ON u.a = t.a ORDER BY 2",
    "SELECT x.* FROM t, u",
    "SELECT t.* FROM t AS x",
    "SELECT * FROM t, t",
    "SELECT * FROM t, t AS t",
    "SELECT t.a FROM t, t",
    "SELECT * FROM t x, t y WHERE x.a = y.a ORDER BY x.a",
    "SELECT x.a, y.a FROM t x JOIN t y ON x.b = y.b ORDER BY x.a, y.a",
    "SELECT rowid FROM t, u",
    "SELECT t.rowid, u.oid FROM t, u ORDER BY 1, 2",
    "SELECT rowid FROM t, r ORDER BY rowid",
    "SELECT r.rowid, r._rowid_, rowid FROM t, r ORDER BY 1, 2, 3",
    "SELECT c FROM t, u ORDER BY c, b, t.a",
    "SELECT t.c FROM t, u",
    "SELECT v.c FROM t, u",
    "SELECT 1 AS q FROM t JOIN u ON q",
    "SELECT t.a + 1 AS q FROM t JOIN u ON u.a = q ORDER BY 1",
    "SELECT t.a + 1 AS c FROM t JOIN u ON u.a * 10 = c ORDER BY 1",
    "SELECT count(*) AS q FROM t JOIN u ON q",
    "SELECT 1 AS q FROM t JOIN u ON u.a = t.a WHERE q",
    "SELECT t.a FROM t JOIN u ON u.a = v.a JOIN u AS v ORDER BY 1",
    "SELECT t.a, v.c FROM t JOIN u ON u.a = v.a JOIN u AS v ON v.a = t.a ORDER BY 1, 2",
    "SELECT * FROM t JOIN missing",
    "SELECT * FROM t JOIN u ON missing",
    "SELECT a AS x, a AS x FROM t ORDER BY x",
    "SELECT a AS x, b AS x FROM t ORDER BY x",
    "SELECT a x, max(b) FROM t GROUP BY x ORDER BY max(b), x",
    "SELECT b, count(*) FROM t GROUP BY b ORDER BY b",
    "SELECT b COLLATE BINARY, count(*) FROM t GROUP BY 1 ORDER BY 1",
    "SELECT b, count(*) FROM t GROUP BY b COLLATE BINARY ORDER BY 1, 2, b COLLATE BINARY",
    "SELECT b, count(*) FROM t GROUP BY b HAVING b = 'A'",
    "SELECT min(b), max(b), b = 'X' FROM t",
    "SELECT max(b COLLATE BINARY), min(b COLLATE BINARY) FROM t",
    "SELECT min(a) = '1', typeof(max(a)) FROM t WHERE a > 0",
    "SELECT a + 1, a + 1 IN (2) FROM t GROUP BY a + 1",
    "SELECT T.A FROM t GROUP BY t.a ORDER BY a",
    "SELECT \"a\", [b] FROM t GROUP BY a, B ORDER BY t.b, T.a",
];

#[test]
fn names_mean_the_same_as_in_sqlite() {
    let (_db, ours, conn) = open_both("select_names", NAME_TABLES);
    let results = NAME_QUERIES.map(|sql| assert_same(&ours, &conn, sql));
    let works = results.iter().flatten().count();
    assert!(works > 40, "{works}");
}

const NAME_MISTAKES: [(&str, &str); 16] = [
    (
        "SELECT a FROM t ORDER BY 2",
        "1st ORDER BY term out of range - should be between 1 and 1",
    ),
    (
        "SELECT a, b FROM t ORDER BY 1, 3",
        "2nd ORDER BY term out of range - should be between 1 and 2",
    ),
    (
        "SELECT a, b, a, a FROM t GROUP BY 1, 2, 0",
        "3rd GROUP BY term out of range - should be between 1 and 4",
    ),
    (
        "SELECT a FROM t HAVING a",
        "HAVING clause on a non-aggregate query",
    ),
    (
        "SELECT a FROM t GROUP BY count(*)",
        "aggregate functions are not allowed in the GROUP BY clause",
    ),
    (
        "SELECT a, count(*) FROM t GROUP BY 2",
        "aggregate functions are not allowed in the GROUP BY clause",
    ),
    (
        "SELECT a FROM t WHERE count(*)",
        "misuse of aggregate function count()",
    ),
    (
        "SELECT a FROM t ORDER BY count(*)",
        "misuse of aggregate: count()",
    ),
    (
        "SELECT sum(count(*)) FROM t",
        "misuse of aggregate function count()",
    ),
    (
        "SELECT sum() FROM t",
        "wrong number of arguments to function sum()",
    ),
    (
        "SELECT sum(*) FROM t",
        "wrong number of arguments to function sum()",
    ),
    ("SELECT a FROM t, u", "ambiguous column name: a"),
    ("SELECT rowid FROM t, u", "ambiguous column name: rowid"),
    ("SELECT t.a FROM t, t", "ambiguous column name: t.a"),
    ("SELECT v.c FROM t, u", "no such column: v.c"),
    ("SELECT v.* FROM t, u", "no such table: v"),
];

#[test]
fn mistakes_have_the_messages_of_sqlite() {
    let (_db, ours, conn) = open_both("select_mistakes", NAME_TABLES);
    for (sql, message) in NAME_MISTAKES {
        let theirs = sqlite_run(&conn, sql).unwrap_err().to_string();
        assert_eq!(run(&ours, sql).unwrap_err().to_string(), message, "{sql}");
        assert!(theirs.starts_with(message), "{theirs}\n{sql}");
    }
}

/// The query must read all rows before the statement changes the same table.
#[test]
fn an_insert_can_use_any_query() {
    let mut pair = Pair::new("select_insert");
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b); CREATE INDEX i ON t(a);
        CREATE TABLE log(id INTEGER PRIMARY KEY, x, y);
        INSERT INTO t(a, b) VALUES (3, 'c'), (1, 'a'), (2, 'b'), (1, 'd');
        INSERT INTO log(x, y) SELECT a, b FROM t ORDER BY a DESC, b LIMIT 3;
        INSERT INTO log(x, y) SELECT a, count(*) FROM t GROUP BY a;
        INSERT INTO log(x, y) SELECT x.b, y.b FROM t x JOIN t y ON x.a = y.a ORDER BY 1, 2;
        INSERT INTO t(a, b) SELECT a + 1, b || '!' FROM t ORDER BY b DESC;
        INSERT INTO t(a, b) SELECT sum(a), group_concat(b) FROM t;
        INSERT INTO t(a, b) SELECT t.a, log.y FROM t, log WHERE log.x = t.a AND log.id < 9;
        INSERT INTO t(a) SELECT max(a) FROM t WHERE 0;",
    );
    pair.finish(&["t", "log"]);
}

/// Rows of many sizes, about 8 MB, so that the sort needs its temporary file.
fn large_table(name: &str) -> Pair {
    let mut pair = Pair::new(name);
    pair.conn
        .execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b TEXT);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 40000)
            INSERT INTO t SELECT i, (i * 7919) % 1009,
                printf('%.*c', (i * 31) % 389, 'abcdefghij') || i FROM n;
            INSERT INTO t SELECT 50000 + id, a, printf('%.*c', 9000 + id, b) FROM t WHERE id < 20;",
        )
        .unwrap();
    pair.reload();
    pair
}

#[test]
fn sorts_can_be_larger_than_the_memory() {
    const SORT: &str = "SELECT id, a, b FROM t ORDER BY a DESC";
    let pair = large_table("select_large");
    let Pair {
        ours, file, conn, ..
    } = &pair;
    let queries = [
        SORT,
        "SELECT id, b FROM t ORDER BY b, id LIMIT 20000 OFFSET 15000",
        "SELECT id FROM t ORDER BY length(b) DESC, a LIMIT 10",
        "SELECT b, count(*), sum(id) FROM t GROUP BY substr(b, -2) ORDER BY 2, 1",
        "SELECT a, group_concat(b) FROM t GROUP BY a",
    ];
    for sql in queries {
        assert!(assert_same(ours, conn, sql) >= Some(10), "{sql}");
    }

    // A small result does not need the file, and a large one does.
    file.fail_after_temporary(Some(0));
    assert_same(ours, conn, queries[2]).unwrap();
    assert!(matches!(run(ours, SORT), Err(Error::Io(_))));

    // Count the operations, and then let some of them fail.
    file.fail_after_temporary(Some(1_000_000));
    let expected = run(ours, SORT).unwrap();
    let used = 1_000_000 - file.temporary_left().unwrap();
    assert!((100..2_000).contains(&used), "{used}");
    for count in (0..used).step_by(used / 12) {
        file.fail_after_temporary(Some(count));
        assert!(matches!(run(ours, SORT), Err(Error::Io(_))), "{count}");
    }
    file.fail_after_temporary(None);
    assert_eq!(run(ours, SORT).unwrap(), expected);
}

/// The file of a sort has no name, or it goes away with the last handle.
#[test]
fn temporary_files_disappear() {
    let files = || {
        let files = std::fs::read_dir(std::env::temp_dir()).unwrap();
        let names = files.map(|file| file.unwrap().file_name().into_string());
        names
            .filter(|name| {
                name.as_ref()
                    .is_ok_and(|name| name.starts_with("literust-"))
            })
            .count()
    };
    let db = TempDb::new("select_temporary");
    db.write(&large_table("select_temporary_copy").file.bytes());
    let (ours, conn) = (Database::open(db.path()).unwrap(), db.connect());
    let sql = "SELECT id, b FROM t ORDER BY b";
    assert!(assert_same(&ours, &conn, sql) > Some(40_000));
    assert_eq!(files(), 0);
}

#[test]
fn plans_for_joins_and_orders_have_the_words_of_sqlite() {
    let mut pair = Pair::new("select_plans");
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b, c TEXT COLLATE NOCASE);
        CREATE INDEX i ON t(a, b); CREATE INDEX n ON t(c);
        CREATE TABLE u(id INTEGER PRIMARY KEY, t INT, x UNIQUE, y);
        CREATE INDEX d ON u(y DESC);",
    );
    // SQLite can build an index for a single join. We can not.
    pair.conn
        .execute_batch("PRAGMA automatic_index = OFF")
        .unwrap();
    for sql in [
        "SELECT * FROM t ORDER BY id",
        "SELECT * FROM t ORDER BY rowid, a",
        "SELECT * FROM t ORDER BY b",
        "SELECT * FROM t ORDER BY a",
        "SELECT * FROM t ORDER BY a, b, id",
        "SELECT * FROM t ORDER BY c",
        "SELECT * FROM t WHERE b = 5 ORDER BY a",
        "SELECT a FROM t ORDER BY a",
        "SELECT a, b FROM t ORDER BY a, b",
        "SELECT a, b FROM t ORDER BY a, b, id",
        "SELECT a, b FROM t WHERE a = 5 ORDER BY b",
        "SELECT * FROM t WHERE a = 5 ORDER BY b",
        "SELECT * FROM t WHERE a = 5 ORDER BY a, b",
        "SELECT * FROM t WHERE a = 5 ORDER BY id",
        "SELECT * FROM t WHERE id = 5 ORDER BY b",
        "SELECT * FROM t WHERE c = 'x' ORDER BY id",
        "SELECT c FROM t ORDER BY c",
        "SELECT c FROM t ORDER BY c COLLATE BINARY",
        "SELECT * FROM u WHERE x = 5 ORDER BY t",
        "SELECT * FROM u WHERE x IS NULL ORDER BY t",
        "SELECT y FROM u ORDER BY y DESC",
        "SELECT y FROM u WHERE y > 5 ORDER BY y DESC",
        "SELECT count(*) FROM t WHERE a = 5",
        "SELECT a, count(*) FROM t GROUP BY a",
        "SELECT a, count(*) FROM t GROUP BY a ORDER BY a",
        "SELECT a, count(*) FROM t GROUP BY a ORDER BY count(*)",
        "SELECT a, sum(id), max(c) FROM t GROUP BY a",
        "SELECT b, count(*) FROM t GROUP BY b",
        "SELECT b, count(*) FROM t GROUP BY b ORDER BY b",
        "SELECT b, count(*) FROM t GROUP BY b ORDER BY b DESC",
        "SELECT b, count(*) FROM t GROUP BY b ORDER BY 2",
        "SELECT sum(b) FROM t",
        "SELECT sum(b) FROM t ORDER BY 1",
        "SELECT * FROM t JOIN u ON u.t = t.id",
        "SELECT * FROM u JOIN t ON u.t = t.id",
        "SELECT * FROM t CROSS JOIN u ON u.t = t.id",
        "SELECT * FROM t, u WHERE u.x = t.b",
        "SELECT * FROM u, t WHERE u.x = t.b",
        "SELECT * FROM t, u WHERE u.x = t.b AND t.id = 5",
        "SELECT * FROM t, u",
        "SELECT * FROM t AS one JOIN t AS two ON two.id = one.b",
        "SELECT * FROM t AS one JOIN t AS two ON two.a = one.b JOIN u ON u.x = two.b",
        "SELECT * FROM t JOIN u ON u.t = t.id WHERE u.x = 5",
        "SELECT * FROM t JOIN u ON u.t = t.id ORDER BY u.id",
        "SELECT * FROM t JOIN u ON u.t = t.id ORDER BY t.b",
        "SELECT * FROM t CROSS JOIN u ON u.x = t.b ORDER BY t.a",
        "SELECT t.id, count(*) FROM u JOIN t ON u.t = t.id GROUP BY t.id",
    ] {
        let ours = our_plan(&pair.ours, sql);
        assert_eq!(ours, sqlite_plan(&pair.conn, sql), "{sql}");
    }

    // SQLite sorts these groups again, although they already have the right order.
    let sql = "SELECT b, a, count(*) FROM t GROUP BY b, a ORDER BY b DESC";
    let plan = our_plan(&pair.ours, sql).join("\n");
    assert_eq!(plan.matches("USE TEMP B-TREE").count(), 1, "{plan}");
}

/// A bad order of the loops would need 27 billion steps here.
#[test]
fn the_planner_finds_a_good_order_for_the_loops() {
    let mut sql = String::new();
    for i in 0..12 {
        write!(
            sql,
            "CREATE TABLE t{i}(id INTEGER PRIMARY KEY, next INT, v);"
        )
        .unwrap();
        write!(
            sql,
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
            INSERT INTO t{i} SELECT i, i % 3000 + 1, i FROM n;"
        )
        .unwrap();
    }
    let (_db, ours, conn) = open_both("select_loops", &sql);
    let tables: Vec<String> = (0..12).map(|i| format!("t{i}")).collect();
    let links: Vec<String> = (1..12)
        .map(|i| format!("t{i}.id = t{}.next", i - 1))
        .collect();
    for tables in [tables.join(", "), {
        let reversed: Vec<&str> = tables.iter().rev().map(String::as_str).collect();
        reversed.join(", ")
    }] {
        let sql = format!(
            "SELECT count(*), sum(t11.v), min(t0.v) FROM {tables} WHERE {} AND t0.v < 1000",
            links.join(" AND ")
        );
        assert_same(&ours, &conn, &sql).unwrap();
        assert!(our_plan(&ours, &sql)[0].contains("SCAN t0"), "{sql}");
    }

    let sql = |count: usize| {
        let names: Vec<String> = (0..count).map(|i| format!("t0 AS x{i}")).collect();
        let links: Vec<String> = (0..count).map(|i| format!("x{i}.id = 5")).collect();
        let (names, links) = (names.join(", "), links.join(" AND "));
        format!("SELECT x{}.v FROM {names} WHERE {links}", count - 1)
    };
    assert_same(&ours, &conn, &sql(64)).unwrap();
    assert_eq!(assert_same(&ours, &conn, &sql(65)), None);
    let message = run(&ours, &sql(65)).unwrap_err().to_string();
    assert_eq!(message, "at most 64 tables in a join");
}

/// The order of rows and groups without `ORDER BY` is free, but they must be the right ones.
#[test]
fn indexes_change_the_order_but_not_the_rows() {
    let mut rng = Rng(77);
    let mut sql = "CREATE TABLE t(a, b, c TEXT COLLATE NOCASE);".to_owned();
    for _ in 0..200 {
        let c = pick(&mut rng, &["'x'", "'X'", "'y'", "NULL", "''"]);
        let (a, b) = (rng.below(12), rng.below(5));
        write!(sql, "INSERT INTO t VALUES ({a}, {b}, {c});").unwrap();
    }
    sql += "CREATE INDEX i ON t(a, b); CREATE INDEX n ON t(c, a DESC);
        CREATE TABLE u(x UNIQUE, y);
        INSERT INTO u VALUES (1, 5), (NULL, 9), (2, 6), (NULL, 3), (NULL, 7);";
    let (_db, ours, conn) = open_both("select_index_order", &sql);
    for sql in [
        "SELECT a, count(*), sum(b) FROM t GROUP BY a",
        "SELECT b, a, count(*) FROM t GROUP BY b, a",
        "SELECT lower(c), count(*), sum(a) FROM t GROUP BY c",
        "SELECT lower(c), a, count(*) FROM t GROUP BY c, a",
        "SELECT x.a, count(*) FROM t x JOIN t y ON x.a = y.a GROUP BY x.a",
        "SELECT x.a, y.b FROM t x JOIN t y ON x.a = y.b WHERE x.b = 1",
    ] {
        let expected = sorted(sqlite_run(&conn, sql).unwrap());
        assert_eq!(sorted(run(&ours, sql).unwrap()), expected, "{sql}");
    }
    for order in [
        "a",
        "a, b",
        "a DESC, b",
        "c, a DESC",
        "c NULLS LAST",
        "c DESC, a",
        "b, c",
    ] {
        // The numbers of rows with the same key depend on the plan. The keys do not.
        let keys = order.replace(" DESC", "").replace(" NULLS LAST", "");
        let keys = keys.replace('c', "lower(c)");
        let sql = format!("SELECT {keys} FROM t ORDER BY {order}");
        assert_same(&ours, &conn, &sql).unwrap();
        let sql = format!("SELECT {keys} FROM t WHERE a > 3 AND c > '' ORDER BY {order} LIMIT 9");
        assert_same(&ours, &conn, &sql).unwrap();
    }
    // Even a unique index can find many rows with NULL, so they still need a sort.
    for sql in [
        "SELECT y FROM u WHERE x IS NULL ORDER BY y",
        "SELECT p.y, q.y FROM u p, u q WHERE p.x IS NULL AND q.x IS p.x ORDER BY p.y, q.y",
    ] {
        assert_same(&ours, &conn, sql).unwrap();
    }
}

#[test]
fn a_broken_file_stops_a_sort() {
    let mut pair = Pair::new("select_broken");
    pair.run_all("CREATE TABLE t(a); INSERT INTO t VALUES (3), (1), (2);");
    let disk = TestDisk::with_database(pair.file.saved_bytes());
    let database = crate::change::open(&disk);
    for reads in 0..4 {
        disk.fail_after_reads(Some(reads));
        for sql in ["SELECT a FROM t ORDER BY a", "SELECT sum(a) FROM t"] {
            if let Err(error) = run(&database, sql) {
                assert!(matches!(error, Error::Io(_)), "{error}");
            }
        }
    }
    disk.fail_after_reads(None);
    let rows = run(&database, "SELECT a FROM t ORDER BY a DESC").unwrap();
    assert_eq!(
        rows,
        [
            [Value::Integer(3)],
            [Value::Integer(2)],
            [Value::Integer(1)]
        ]
    );
}
