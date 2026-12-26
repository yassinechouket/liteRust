use std::fmt::Write;
use std::thread;

use literust::{Database, Error, Value};
use rusqlite::Connection;

use crate::support::{Rng, TempDb, from_sqlite, random_expr, to_sqlite};

type Rows = Vec<Vec<Value>>;

pub fn run(db: &Database, sql: &str) -> literust::Result<Rows> {
    db.query(sql)?.collect()
}

pub fn sqlite_run(conn: &Connection, sql: &str) -> rusqlite::Result<Rows> {
    let mut statement = conn.prepare(sql)?;
    let count = statement.column_count();
    statement
        .query_map([], |row| {
            (0..count)
                .map(|i| Ok(from_sqlite(row.get_ref(i)?)))
                .collect()
        })?
        .collect()
}

/// Asserts that both engines give the same rows, or that both give an error.
///
/// Returns the number of rows, or `None` after an error.
fn assert_same(db: &Database, conn: &Connection, sql: &str) -> Option<usize> {
    match (run(db, sql), sqlite_run(conn, sql)) {
        (Ok(ours), Ok(expected)) => {
            assert_eq!(ours, expected, "\n{sql}\n{}", listing(db, sql));
            Some(ours.len())
        }
        (Err(Error::Unsupported(reason)), Ok(_)) => panic!("not supported: {reason}\n{sql}"),
        (Err(_), Err(_)) => None,
        // `abs()` can fail. `0 AND abs(x)` may skip it, and the engines decide differently.
        (Err(error), Ok(_)) if is_overflow(&error.to_string()) => None,
        (Ok(_), Err(error)) if is_overflow(&error.to_string()) => None,
        (ours, expected) => panic!("{ours:?}, but SQLite: {expected:?}\n{sql}"),
    }
}

fn is_overflow(message: &str) -> bool {
    message == "integer overflow"
}

fn listing(db: &Database, sql: &str) -> String {
    let mut text = String::new();
    for row in run(db, &format!("EXPLAIN {sql}")).unwrap() {
        let [
            Value::Integer(address),
            Value::Text(opcode),
            Value::Text(operands),
        ] = &row[..]
        else {
            panic!("{row:?}");
        };
        let line = format!("{address:<3} {opcode:<14} {operands}");
        writeln!(text, "{}", line.trim_end()).unwrap();
    }
    text
}

/// The columns have every affinity and every collation. The first rows are older than the last
/// three columns.
const TABLE: &str = "
    CREATE TABLE t(id INTEGER PRIMARY KEY, n INT, r REAL, s TEXT, c TEXT COLLATE NOCASE,
        e TEXT COLLATE RTRIM, x, d NUMERIC, b BLOB);
";

const NEW_COLUMNS: &str = "
    ALTER TABLE t ADD COLUMN f INT DEFAULT '7';
    ALTER TABLE t ADD COLUMN g REAL DEFAULT 2;
    ALTER TABLE t ADD COLUMN h TEXT DEFAULT -1.5;
";

pub const VALUES: [&str; 40] = [
    "NULL",
    "NULL",
    "0",
    "1",
    "-1",
    "2",
    "7",
    "10",
    "9",
    "-3",
    "255",
    "9223372036854775807",
    "-9223372036854775807 - 1",
    "9007199254740993",
    "4611686018427387904",
    "0.0",
    "0.5",
    "-2.5",
    "2.0",
    "10.0",
    "1e300",
    "9007199254740992.0",
    "9223372036854775807.0",
    "0.1",
    "1e15",
    "123456789012345678.0",
    "''",
    "'a'",
    "'A'",
    "'a '",
    "'abc'",
    "'10'",
    "' 9 '",
    "'1e1'",
    "'2x'",
    "'-3.5kg'",
    "'é日'",
    "x''",
    "x'41'",
    "x'3130'",
];

pub const OPERANDS: [&str; 62] = [
    "id",
    "n",
    "r",
    "s",
    "c",
    "e",
    "x",
    "d",
    "b",
    "f",
    "g",
    "h",
    "id",
    "n",
    "r",
    "s",
    "c",
    "e",
    "x",
    "t.x",
    "rowid",
    "NULL",
    "TRUE",
    "FALSE",
    "0",
    "1",
    "2",
    "-1",
    "3",
    "10",
    "64",
    "9223372036854775807",
    "9007199254740993",
    "0.0",
    "0.5",
    "-2.5",
    "2.0",
    "10.0",
    "1e300",
    "9223372036854775807.0",
    "0.1",
    "''",
    "'a'",
    "'A'",
    "'a '",
    "'abc'",
    "'10'",
    "' 9 '",
    "'1e1'",
    "'2x'",
    "'%'",
    "'_'",
    "'*'",
    "'[a-c]'",
    "'é'",
    "'integer'",
    "'Inf'",
    "x''",
    "x'41'",
    "x'3130'",
    "0x10",
    "1000000000000000000000",
];

pub const SHAPES: [&str; 86] = [
    "(@ OR @)",
    "(@ AND @)",
    "(@ OR @)",
    "(@ AND @)",
    "(NOT @)",
    "(NOT @)",
    "(@ = @)",
    "(@ <> @)",
    "(@ < @)",
    "(@ <= @)",
    "(@ > @)",
    "(@ >= @)",
    "(@ = @)",
    "(@ <> @)",
    "(@ < @)",
    "(@ <= @)",
    "(@ > @)",
    "(@ >= @)",
    "(@ IS @)",
    "(@ IS NOT @)",
    "(@ IS NULL)",
    "(@ IS NOT NULL)",
    "(@ IS TRUE)",
    "(@ IS FALSE)",
    "(@ IS NOT TRUE)",
    "(@ IS NOT FALSE)",
    "(@ & @)",
    "(@ | @)",
    "(@ << @)",
    "(@ >> @)",
    "(@ + @)",
    "(@ - @)",
    "(@ * @)",
    "(@ / @)",
    "(@ % @)",
    "(@ || @)",
    "(- @)",
    "(+ @)",
    "(~ @)",
    "(@ COLLATE NOCASE)",
    "(@ COLLATE BINARY)",
    "(@ COLLATE RTRIM)",
    "(@ LIKE @)",
    "(@ NOT LIKE @)",
    "(@ GLOB @)",
    "(@ LIKE @ ESCAPE 'a')",
    "(@ BETWEEN @ AND @)",
    "(@ NOT BETWEEN @ AND @)",
    "(@ IN (@, @))",
    "(@ IN (@))",
    "(@ NOT IN (@, @, @))",
    "(@ IN ())",
    "CASE WHEN @ THEN @ ELSE @ END",
    "CASE WHEN @ THEN @ WHEN @ THEN @ END",
    "CASE @ WHEN @ THEN @ WHEN @ THEN @ ELSE @ END",
    "CAST(@ AS INTEGER)",
    "CAST(@ AS TEXT)",
    "CAST(@ AS REAL)",
    "CAST(@ AS NUMERIC)",
    "CAST(@ AS BLOB)",
    "abs(@)",
    "coalesce(@, @)",
    "coalesce(@, @, @)",
    "ifnull(@, @)",
    "iif(@, @, @)",
    "if(@, @)",
    "hex(@)",
    "instr(@, @)",
    "length(@)",
    "lower(@)",
    "upper(@)",
    "max(@, @)",
    "min(@, @, @)",
    "nullif(@, @)",
    "replace(@, @, @)",
    "trim(@)",
    "ltrim(@, @)",
    "rtrim(@, @)",
    "trim(@, @)",
    "substr(@, @)",
    "substr(@, @, @)",
    "substring(@, @, @)",
    "typeof(@)",
    "typeof(@)",
    "max(@, @, @)",
    "min(@, @)",
];

fn random_table(name: &str, rng: &mut Rng) -> TempDb {
    let db = TempDb::create(name, TABLE);
    let conn = db.connect();
    for i in 0..24 {
        if i == 12 {
            conn.execute_batch(NEW_COLUMNS).unwrap();
        }
        let values: Vec<&str> = (0..8).map(|_| VALUES[rng.below(VALUES.len())]).collect();
        let sql = format!(
            "INSERT INTO t(id, n, r, s, c, e, x, d, b) VALUES ({}, {})",
            i * 3 - 4,
            values.join(", ")
        );
        conn.execute_batch(&sql).unwrap();
    }
    conn.execute_batch("UPDATE t SET f = n, g = r, h = s WHERE id > 40")
        .unwrap();
    db
}

/// How many random queries each thread compares.
const QUERIES: usize = 2_000;

/// The goal of step 6.
#[test]
fn random_queries_give_the_same_rows_as_sqlite() {
    thread::scope(|scope| {
        for seed in 0..4 {
            scope.spawn(move || random_queries(seed));
        }
    });
}

fn random_queries(seed: u64) {
    let mut rng = Rng(seed);
    let db = random_table(&format!("query_random_{seed}"), &mut rng);
    let (ours, conn) = (Database::open(db.path()).unwrap(), db.connect());
    let (mut with_rows, mut errors) = (0, 0);
    for _ in 0..QUERIES {
        let mut expr = |max_depth: usize| {
            let depth = rng.below(max_depth + 1);
            random_expr(&mut rng, depth, &SHAPES, &OPERANDS)
        };
        let sql = format!(
            "SELECT id, {}, {} FROM t WHERE {}",
            expr(3),
            expr(1),
            expr(3)
        );
        match assert_same(&ours, &conn, &sql) {
            Some(rows) => with_rows += usize::from(rows > 0),
            None => errors += 1,
        }
    }
    assert!(
        with_rows > QUERIES / 3 && errors < QUERIES / 20,
        "{with_rows}, {errors}"
    );
}

/// Without any statement, SQLite would leave the file empty.
const NO_TABLES: &str = "PRAGMA user_version = 1";

/// Opens the same file in both engines.
fn open_both(name: &str, sql: &str) -> (TempDb, Database, Connection) {
    let db = TempDb::create(name, sql);
    let (ours, conn) = (Database::open(db.path()).unwrap(), db.connect());
    (db, ours, conn)
}

fn error(db: &Database, sql: &str) -> String {
    run(db, sql).expect_err(sql).to_string()
}

#[test]
fn numbers_become_the_same_texts_as_in_sqlite() {
    let db = TempDb::create("query_numbers", "CREATE TABLE t(x)");
    let conn = db.connect();
    let mut rng = Rng(61);
    conn.execute_batch("BEGIN").unwrap();
    for i in 0..20_000_u32 {
        let value = match i % 5 {
            // Any bits, so most of these are extremely large or small.
            0 => match f64::from_bits(rng.next()) {
                x if x.is_nan() => Value::Real(f64::INFINITY),
                x => Value::Real(x),
            },
            // The smallest numbers have a different format.
            1 => Value::Real(f64::from_bits(rng.next() >> (12 + rng.below(50)))),
            // Short decimal numbers, which SQLite must print without extra digits.
            2 => Value::Real(f64::from(rng.next_u32() % 1_000_000) / 1_000.0),
            3 => Value::Real(f64::from(rng.next_u32()) / 7.0),
            _ => Value::Text(format!("{}e-{}", rng.next(), rng.below(40))),
        };
        conn.execute("INSERT INTO t VALUES (?1)", [to_sqlite(&value)])
            .unwrap();
    }
    conn.execute_batch("COMMIT").unwrap();
    let ours = Database::open(db.path()).unwrap();
    for sql in [
        "SELECT CAST(x AS TEXT) FROM t WHERE typeof(x) = 'real' AND abs(x) BETWEEN 1e-15 AND 1e25",
        "SELECT CAST(CAST(x AS TEXT) AS REAL) = x FROM t WHERE typeof(x) = 'real'",
        "SELECT x + 0, CAST(x AS INTEGER), CAST(x AS NUMERIC) FROM t WHERE typeof(x) <> 'blob'",
        "SELECT x || '' FROM t WHERE x BETWEEN 0.001 AND 1000",
    ] {
        assert!(assert_same(&ours, &conn, sql) > Some(1_000), "{sql}");
    }

    // SQLite calculates with powers of ten of 64 bits, which are not exact for extreme numbers.
    // The last of 17 digits can then be different, but both texts mean the same number.
    let sql = "SELECT CAST(x AS TEXT) FROM t WHERE typeof(x) = 'real'";
    let (texts, expected) = (run(&ours, sql).unwrap(), sqlite_run(&conn, sql).unwrap());
    let pairs = texts.iter().zip(&expected);
    let different = pairs.filter(|(text, expected)| text != expected).count();
    assert!(different * 500 < texts.len(), "{different}");
}

#[test]
fn patterns_match_like_in_sqlite() {
    const TEXT: [&str; 10] = ["a", "a", "A", "b", "c", "é", "%", "-", "]", "!"];
    const LIKE: [&str; 9] = ["%", "%", "_", "a", "A", "b", "é", "É", "!"];
    const GLOB: [&str; 15] = [
        "*", "*", "?", "a", "A", "é", "[ab]", "[^a]", "[a-c]", "[]a]", "[^]-]", "[a-]", "[", "]",
        "-",
    ];
    let (_db, ours, conn) = open_both("query_patterns", NO_TABLES);
    let mut rng = Rng(62);
    let mut found = 0;
    for _ in 0..6_000 {
        let mut word = |parts: &[&str], len| -> String {
            let len = rng.below(len);
            (0..len).map(|_| parts[rng.below(parts.len())]).collect()
        };
        let text = word(&TEXT, 9);
        let (like, glob) = (word(&LIKE, 7), word(&GLOB, 7));
        let sql = format!(
            "SELECT '{text}' LIKE '{like}', '{text}' LIKE '{like}' ESCAPE '!',
                '{text}' LIKE '{like}' ESCAPE '%', '{text}' GLOB '{glob}'"
        );
        assert_same(&ours, &conn, &sql).unwrap();
        let row = run(&ours, &sql).unwrap().remove(0);
        found += row
            .iter()
            .filter(|value| **value == Value::Integer(1))
            .count();
    }
    assert!(found > 1_000, "{found}");

    // Without the rule that only the last `%` can move, this would take years.
    let slow = format!("SELECT '{}' LIKE '{}b'", "a".repeat(200), "%a".repeat(60));
    assert_same(&ours, &conn, &slow).unwrap();
    let too_long = format!("SELECT 'a' LIKE '{}'", "%".repeat(50_001));
    assert_same(&ours, &conn, &too_long);
    assert_eq!(error(&ours, &too_long), "LIKE or GLOB pattern too complex");
    for (text, pattern, escape) in [
        ("'a'", "'a'", "''"),
        ("'a'", "'a'", "'ab'"),
        ("NULL", "'a'", "'ab'"),
        ("'a'", "NULL", "''"),
    ] {
        let sql = format!("SELECT {text} LIKE {pattern} ESCAPE {escape}");
        assert_same(&ours, &conn, &sql);
        assert_eq!(
            error(&ours, &sql),
            "ESCAPE expression must be a single character"
        );
    }
}

#[test]
fn texts_with_a_zero_byte_end_there_for_some_functions() {
    let (_db, ours, conn) = open_both("query_zero_byte", NO_TABLES);
    let text = "CAST(x'6100626300' AS TEXT)";
    for expr in [
        format!("length({text})"),
        format!("{text} LIKE 'a'"),
        format!("'a' GLOB {text}"),
        format!("hex(upper({text}))"),
        format!("substr({text}, 1, 9)"),
        format!("replace('abc', {text}, 'x')"),
        format!("hex(replace({text}, 'b', 'x'))"),
        format!("trim('caca', {text})"),
        format!("instr({text}, 'b')"),
        format!("{text} = 'a'"),
        format!("{text} = CAST(x'4100626301' AS TEXT) COLLATE NOCASE"),
        format!("{text} < CAST(x'41007A' AS TEXT) COLLATE NOCASE"),
        format!("{text} = 'A' COLLATE NOCASE"),
        "CAST(x'0B696E66' AS TEXT) + 1".to_owned(),
    ] {
        assert_same(&ours, &conn, &format!("SELECT {expr}")).unwrap();
    }
}

#[test]
fn null_means_unknown() {
    let (_db, ours, conn) = open_both("query_null", NO_TABLES);
    let values = ["1", "0", "NULL"];
    for a in values {
        for b in values {
            for op in ["AND", "OR", "=", "<>", "IS", "IS NOT", "<", "+", "||"] {
                // As a value, and as a condition for a jump. `NOT` needs the opposite jump.
                for sql in [
                    format!("SELECT {a} {op} {b}, NOT ({a} {op} {b})"),
                    format!("SELECT 1 WHERE {a} {op} {b}"),
                    format!("SELECT 1 WHERE NOT ({a} {op} {b})"),
                ] {
                    assert_same(&ours, &conn, &sql).unwrap();
                }
            }
        }
    }
    assert_same(&ours, &conn, "SELECT 'a' LIKE 'a' ESCAPE NULL").unwrap();
    let truth = |sql| run(&ours, sql).unwrap().remove(0).remove(0);
    assert_eq!(truth("SELECT NULL AND 0"), Value::Integer(0));
    assert_eq!(truth("SELECT NULL AND 1"), Value::Null);
    assert_eq!(truth("SELECT NULL = NULL"), Value::Null);
    assert_eq!(truth("SELECT 2 NOT IN (1, NULL)"), Value::Null);
}

#[test]
fn texts_are_compared_with_the_same_collation_as_in_sqlite() {
    let (_db, ours, conn) = open_both(
        "query_collations",
        "CREATE TABLE t(b, c COLLATE NOCASE, r COLLATE RTRIM);
        INSERT INTO t VALUES ('a', 'a', 'a'), ('A', 'A ', 'a '), ('é', 'É', 'é ');",
    );
    let texts = [
        "b",
        "c",
        "r",
        "+c",
        "CAST(c AS TEXT)",
        "'A'",
        "'a '",
        "'é'",
        "'a' COLLATE BINARY",
        "'A' COLLATE NOCASE",
        "c COLLATE RTRIM",
        "(c || '')",
        "(b COLLATE NOCASE || '')",
        "upper(r COLLATE RTRIM)",
        "CASE WHEN 1 THEN b ELSE 'x' COLLATE NOCASE END",
    ];
    for a in texts {
        for b in texts {
            for test in [
                format!("{a} = {b}"),
                format!("{a} < {b}"),
                format!("{a} IN ({b})"),
                format!("{a} BETWEEN {b} AND 'a'"),
                format!("max({a}, {b})"),
                format!("nullif({a}, {b})"),
                format!("CASE {a} WHEN {b} THEN 1 END"),
            ] {
                assert_same(&ours, &conn, &format!("SELECT {test} FROM t")).unwrap();
            }
        }
    }
    // `LIKE` is a function with the pattern as its first argument, so the pattern decides.
    for (value, pattern) in [("RTRIM", "BINARY"), ("BINARY", "RTRIM")] {
        let like = format!("'a' COLLATE {value} LIKE 'a' COLLATE {pattern}");
        assert_same(&ours, &conn, &format!("SELECT ({like}) || ' ' = '1'")).unwrap();
    }
}

#[test]
fn functions_count_characters_and_not_bytes() {
    let (_db, ours, conn) = open_both("query_characters", NO_TABLES);
    for expr in [
        "length('é日a')",
        "instr('é日a', 'a')",
        "instr('é日a', '日')",
        "instr(x'C3A961', x'61')",
        "substr('é日a', 2, 1)",
        "substr('é日a', -2)",
        "substr(x'C3A961', 2, 1)",
        "trim('éaé', 'é')",
    ] {
        assert_same(&ours, &conn, &format!("SELECT {expr}")).unwrap();
    }
}

#[test]
fn limit_and_offset_choose_the_same_rows_as_in_sqlite() {
    let (_db, ours, conn) = open_both(
        "query_limit",
        "CREATE TABLE t(a); CREATE TABLE empty(a);
        INSERT INTO t VALUES (1), (2), (3), (4), (5), (6), (7), (8);",
    );
    let numbers = [
        "0",
        "1",
        "3",
        "7",
        "8",
        "9",
        "-1",
        "-5",
        "1 + 1",
        "'2'",
        "2.0",
        "9223372036854775807",
        "-9223372036854775807 - 1",
        "' 3 '",
        "1.5",
        "'x'",
        "''",
        "NULL",
        "x'31'",
        "1e30",
        "a",
    ];
    let mut errors = 0;
    for from in ["FROM t WHERE a <> 4", "FROM t", "FROM empty", "", "WHERE 0"] {
        for limit in numbers {
            let value = if from.contains('t') { "a" } else { "5" };
            let sql = format!("SELECT {value} {from} LIMIT {limit}");
            errors += usize::from(assert_same(&ours, &conn, &sql).is_none());
            for offset in numbers {
                let sql = format!("{sql} OFFSET {offset}");
                errors += usize::from(assert_same(&ours, &conn, &sql).is_none());
            }
        }
    }
    assert!(errors > 500, "{errors}");
    assert_eq!(
        error(&ours, "SELECT a FROM t LIMIT 1.5"),
        "datatype mismatch"
    );
    assert_eq!(error(&ours, "SELECT a FROM t LIMIT a"), "no such column: a");
}

#[test]
fn result_columns_have_the_same_names_as_in_sqlite() {
    let (_db, ours, conn) = open_both(
        "query_names",
        "CREATE TABLE People(Id INTEGER PRIMARY KEY, \"First Name\", AGE);
        CREATE TABLE plain(a, oid);
        INSERT INTO People VALUES (7, 'Ada', 36); INSERT INTO plain VALUES (1, 2);",
    );
    for sql in [
        "SELECT * FROM people",
        "SELECT p.*, id, p.ID, rowid, age AS Years, *, \"first name\" FROM People AS p",
        "SELECT rowid, _ROWID_, oid, plain.oid FROM plain",
        "SELECT people.age, OID FROM PEOPLE",
        "SELECT type, Name, tbl_name, rootpage, sql FROM sqlite_master",
        "SELECT * FROM sqlite_schema",
    ] {
        assert_same(&ours, &conn, sql).unwrap();
        let rows = ours.query(sql).unwrap();
        let statement = conn.prepare(sql).unwrap();
        let names: Vec<&str> = statement.column_names().collect();
        assert_eq!(rows.columns(), names, "{sql}");
    }
    // For other expressions, SQLite uses the text of the query, and we print the tree.
    assert_eq!(ours.query("SELECT 1+2").unwrap().columns(), ["(1 + 2)"]);

    for (sql, expected) in [
        ("SELECT nope FROM people", "no such column: nope"),
        ("SELECT p.nope FROM people p", "no such column: p.nope"),
        // The alias hides the name of the table.
        (
            "SELECT people.age FROM people p",
            "no such column: people.age",
        ),
        ("SELECT people.* FROM people p", "no such table: people"),
        ("SELECT 1 FROM people WHERE nope", "no such column: nope"),
        ("SELECT age", "no such column: age"),
        ("SELECT rowid", "no such column: rowid"),
        ("SELECT *", "no tables specified"),
        ("SELECT * FROM nope", "no such table: nope"),
        ("SELECT nope(1)", "no such function: nope"),
        (
            "SELECT Abs()",
            "wrong number of arguments to function Abs()",
        ),
        (
            "SELECT substr('a')",
            "wrong number of arguments to function substr()",
        ),
        (
            "SELECT ifnull(1, 2, 3)",
            "wrong number of arguments to function ifnull()",
        ),
        (
            "SELECT coalesce(1)",
            "wrong number of arguments to function coalesce()",
        ),
        (
            "SELECT iif(1)",
            "wrong number of arguments to function iif()",
        ),
        (
            "SELECT 1 = 1 COLLATE nope",
            "no such collation sequence: nope",
        ),
        ("SELECT abs(-9223372036854775807 - 1)", "integer overflow"),
    ] {
        assert_same(&ours, &conn, sql);
        assert_eq!(error(&ours, sql), expected, "{sql}");
    }
    assert_eq!(
        error(&ours, "SELECT 1; SELECT 2"),
        "expected one statement, but found 2"
    );
    assert_eq!(error(&ours, ""), "expected one statement, but found 0");
}

/// A table can choose its rowid column, affinities, and collations in many ways.
///
/// The column `z` is in no index. Without it, SQLite would read some rows from an index, and in
/// another order.
#[test]
fn table_definitions_mean_the_same_as_in_sqlite() {
    for (i, columns) in [
        "a INTEGER PRIMARY KEY, b",
        "a integer primary key autoincrement, b",
        "a INTEGER PRIMARY KEY DESC, b",
        "a INT PRIMARY KEY, b",
        "a, b INTEGER, PRIMARY KEY(b)",
        "a, b INTEGER, PRIMARY KEY(B DESC)",
        "a INTEGER, b INTEGER, PRIMARY KEY(a, b)",
        "a INTEGER UNIQUE, b",
        "rowid, b",
        "rowid INTEGER PRIMARY KEY, oid",
        "a VARCHAR(10) COLLATE nocase, b FLOATING POINT",
        "a DOUBLE, b CHARBLOB DEFAULT 5",
        "a BLOB, b DECIMAL(5, 2)",
        "a STRING, b DATE",
        "a \"INTEGER\" PRIMARY KEY, b 'INT'",
        "a [integer], b `TEXT`, PRIMARY KEY(a)",
    ]
    .iter()
    .enumerate()
    {
        let sql = format!(
            "CREATE TABLE t(z, {columns});
            INSERT INTO t VALUES (0, 3, 5), (0, '4', '10'), (0, 2.0, 7.0), (0, '1e1', 12);"
        );
        let (_db, ours, conn) = open_both(&format!("query_definition_{i}"), &sql);
        for sql in [
            "SELECT *, rowid, _rowid_, oid FROM t",
            "SELECT * FROM t WHERE rowid > '2'",
        ] {
            assert_same(&ours, &conn, sql).unwrap();
        }
        for column in ours.query("SELECT * FROM t").unwrap().columns() {
            for test in [
                "typeof(#)",
                "# = '4'",
                "# > 3",
                "# < '10'",
                "# = 'E' COLLATE BINARY",
            ] {
                let expr = test.replace('#', column);
                assert_same(&ours, &conn, &format!("SELECT {expr}, z FROM t")).unwrap();
            }
        }
    }
}

#[test]
fn strict_tables_keep_any_value_in_an_any_column() {
    let (_db, ours, conn) = open_both(
        "query_strict",
        "CREATE TABLE t(a \"ANY\", b INT) STRICT; CREATE TABLE u(a ANY);
        INSERT INTO t VALUES ('1', 1), (1, 2); INSERT INTO u VALUES ('1'), (1);",
    );
    for sql in [
        "SELECT typeof(a), a = 1, a = '1' FROM t",
        "SELECT typeof(a), a = 1, a = '1' FROM u",
    ] {
        assert_same(&ours, &conn, sql).unwrap();
    }
}

#[test]
fn old_rows_get_the_default_of_a_new_column() {
    let mut sql = "CREATE TABLE t(a); INSERT INTO t VALUES (1);".to_owned();
    for (i, column) in [
        "INT DEFAULT '12'",
        "TEXT DEFAULT 12",
        "REAL DEFAULT 3",
        "DEFAULT TRUE",
        "DEFAULT +5",
        "DEFAULT -5",
        "DEFAULT -2.5",
        "DEFAULT 'é'",
        "DEFAULT x'00ff'",
        "DEFAULT NULL",
        "INT",
        "DEFAULT (CAST('7' AS INTEGER))",
        "TEXT DEFAULT -1.50",
        "DEFAULT -9223372036854775808",
        "DEFAULT (- '3x')",
    ]
    .iter()
    .enumerate()
    {
        writeln!(sql, "ALTER TABLE t ADD COLUMN c{i} {column};").unwrap();
    }
    sql += "INSERT INTO t(a) VALUES (2);";
    let (_db, ours, conn) = open_both("query_defaults", &sql);
    assert_eq!(assert_same(&ours, &conn, "SELECT * FROM t"), Some(2));
}

#[test]
fn unsupported_statements_say_what_is_missing() {
    let (_db, ours, _conn) = open_both(
        "query_unsupported",
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT 1; CREATE VIRTUAL TABLE d USING dbstat(main);
        CREATE TABLE w(a PRIMARY KEY) WITHOUT ROWID;
        CREATE TABLE g(a, b AS (a + 1));",
    );
    for (sql, what) in [
        ("SELECT DISTINCT a FROM t", "DISTINCT"),
        ("SELECT 1 FROM t, t AS u", "more than one table"),
        ("SELECT a FROM t GROUP BY a", "GROUP BY"),
        ("SELECT a FROM t ORDER BY a", "ORDER BY"),
        ("SELECT count(*) FROM t", "aggregate functions"),
        ("SELECT MAX(a) FROM t", "aggregate functions"),
        ("SELECT * FROM v", "views"),
        ("SELECT * FROM d", "virtual"),
        ("SELECT * FROM w", "WITHOUT ROWID"),
        ("SELECT * FROM g", "not supported"),
    ] {
        let error = run(&ours, sql).expect_err(sql);
        assert!(matches!(error, Error::Unsupported(_)), "{sql}: {error}");
        assert!(error.to_string().contains(what), "{sql}: {error}");
    }
}

#[test]
fn explain_shows_the_program() {
    let (_db, ours, _conn) = open_both("query_explain", "CREATE TABLE t(a INT, b REAL)");
    let sql = "SELECT b, a + 1 FROM t WHERE a > 5 AND NOT (b = 2 OR a IS NULL) LIMIT 3 OFFSET 1";
    let expected = "\
0   Load           r0 = 3
1   MustBeInt      r0
2   JumpIf         if r0 is false goto 26
3   Load           r1 = 1
4   MustBeInt      r1
5   OpenRead       cursor 0 = table at page 2
6   Rewind         cursor 0 to the first row, if empty goto 26
7   Column         r2 = cursor 0 column 0
8   Load           r3 = 5
9   JumpIfCompare  if r2 <= r3 as numbers or null goto 25
10  Column         r4 = cursor 0 column 1
11  RealAffinity   r4 = real(r4)
12  Load           r5 = 2
13  JumpIfCompare  if r4 = r5 as numbers or null goto 25
14  Column         r6 = cursor 0 column 0
15  Load           r7 = NULL
16  JumpIfCompare  if r6 is r7 as numbers or null goto 25
17  SkipRow        if r1 > 0 then r1 -= 1, goto 25
18  Column         r8 = cursor 0 column 1
19  RealAffinity   r8 = real(r8)
20  Column         r10 = cursor 0 column 0
21  Load           r11 = 1
22  Add            r9 = r10 + r11
23  ResultRow      r8 to r9
24  CountRow       r0 -= 1, if r0 = 0 goto 26
25  Next           cursor 0 to the next row, if found goto 7
26  Halt
";
    let actual = listing(&ours, sql);
    assert_eq!(actual, expected, "\n{actual}");
    let rows = ours.query("EXPLAIN SELECT 1").unwrap();
    assert_eq!(rows.columns(), ["addr", "opcode", "operands"]);
}

/// A value is only decoded when the query needs it. SQLite gives back any bytes as a text.
#[test]
fn a_damaged_text_only_stops_queries_that_read_it() {
    let (_db, mut ours, conn) = open_both(
        "query_unread",
        "CREATE TABLE t(a, bad, b, long);
         INSERT INTO t VALUES (1, CAST(x'ff' AS TEXT), 'x', NULL),
             (2, CAST(x'ff' AS TEXT), 'y', hex(zeroblob(9000)));
         CREATE INDEX i ON t(b, bad);",
    );
    for sql in [
        "SELECT a, b, long FROM t",
        "SELECT rowid FROM t",
        "SELECT a FROM t WHERE b = 'y'",
        "SELECT a, b FROM t WHERE b > 'x'",
        "SELECT length(long), b FROM t WHERE a = 2",
    ] {
        assert_same(&ours, &conn, sql);
    }
    for sql in [
        "SELECT bad FROM t",
        "SELECT * FROM t",
        "SELECT a FROM t WHERE b = 'x' AND bad = 'z'",
    ] {
        assert!(error(&ours, sql).contains("not valid UTF-8"), "{sql}");
    }
    drop(conn);
    let result = ours.execute("DELETE FROM t WHERE a = 1");
    assert!(result.unwrap_err().to_string().contains("UTF-8"));
}

/// A row is ready before the machine looks at the next one.
#[test]
fn rows_come_one_at_a_time() {
    let (_db, ours, _conn) = open_both(
        "query_lazy",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1), (-9223372036854775807 - 1), (3);",
    );
    let mut rows = ours.query("SELECT abs(a) FROM t").unwrap();
    assert_eq!(rows.next().unwrap().unwrap(), [Value::Integer(1)]);
    assert!(rows.next().unwrap().is_err());
    // After an error, the program is over.
    assert!(rows.next().is_none());

    let mut rows = ours.query("SELECT a FROM t LIMIT 1").unwrap();
    assert!(rows.next().is_some());
    assert!(rows.next().is_none());
    assert!(rows.next().is_none());
}

#[test]
fn a_function_cannot_fill_the_memory() {
    let (_db, ours, _conn) = open_both("query_too_big", NO_TABLES);
    // The inner `replace` returns 1 MB. The outer one would return a little more than 1 GB.
    let long = "x".repeat(1_001);
    let text = format!("replace(replace('{long}', 'x', '{long}'), 'x', '{long}')");
    assert_eq!(
        error(&ours, &format!("SELECT {text}")),
        "string or blob too big"
    );
}
