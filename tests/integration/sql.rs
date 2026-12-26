use literust::sql::ast::{Expr, ResultColumn, Statement};
use literust::sql::parse;
use literust::{Error, Value};
use rusqlite::Connection;
use rusqlite::types::Value as SqliteValue;

use crate::support::{Rng, random_expr};

/// All keywords of SQLite, from `sqlite3_keyword_name`.
const KEYWORDS: &str = "ABORT ACTION ADD AFTER ALL ALTER ALWAYS ANALYZE AND AS ASC ATTACH \
    AUTOINCREMENT BEFORE BEGIN BETWEEN BY CASCADE CASE CAST CHECK COLLATE COLUMN COMMIT CONFLICT \
    CONSTRAINT CREATE CROSS CURRENT CURRENT_DATE CURRENT_TIME CURRENT_TIMESTAMP DATABASE DEFAULT \
    DEFERRABLE DEFERRED DELETE DESC DETACH DISTINCT DO DROP EACH ELSE END ESCAPE EXCEPT EXCLUDE \
    EXCLUSIVE EXISTS EXPLAIN FAIL FILTER FIRST FOLLOWING FOR FOREIGN FROM FULL GENERATED GLOB \
    GROUP GROUPS HAVING IF IGNORE IMMEDIATE IN INDEX INDEXED INITIALLY INNER INSERT INSTEAD \
    INTERSECT INTO IS ISNULL JOIN KEY LAST LEFT LIKE LIMIT MATCH MATERIALIZED NATURAL NO NOT \
    NOTHING NOTNULL NULL NULLS OF OFFSET ON OR ORDER OTHERS OUTER OVER PARTITION PLAN PRAGMA \
    PRECEDING PRIMARY QUERY RAISE RANGE RECURSIVE REFERENCES REGEXP REINDEX RELEASE RENAME \
    REPLACE RESTRICT RETURNING RIGHT ROLLBACK ROW ROWS SAVEPOINT SELECT SET TABLE TEMP TEMPORARY \
    THEN TIES TO TRANSACTION TRIGGER UNBOUNDED UNION UNIQUE UPDATE USING VACUUM VALUES VIEW \
    VIRTUAL WHEN WHERE WINDOW WITH WITHOUT";

/// Statements that together use every part of the grammar, and how liteRust prints them.
const STATEMENTS: [(&str, &str); 25] = [
    (
        "SELECT DISTINCT a , t . b AS x , t . * , * FROM t AS t , u v JOIN u ON t . a = u . a WHERE a > 1",
        "SELECT DISTINCT a, t.b AS x, t.*, * FROM t AS t JOIN u AS v JOIN u ON (t.a = u.a) WHERE (a > 1)",
    ),
    (
        "SELECT ALL a y , count ( * ) FROM t CROSS JOIN u INNER JOIN u AS w ON 1 GROUP BY a , b HAVING count ( DISTINCT b ) > 1",
        "SELECT a AS y, count(*) FROM t CROSS JOIN u JOIN u AS w ON 1 GROUP BY a, b HAVING (count(DISTINCT b) > 1)",
    ),
    (
        "SELECT a FROM t ORDER BY a DESC NULLS LAST , b ASC NULLS FIRST , c LIMIT 10 OFFSET 5",
        "SELECT a FROM t ORDER BY a DESC NULLS LAST, b NULLS FIRST, c LIMIT 10 OFFSET 5",
    ),
    (
        "SELECT max ( a , b ) , abs ( - a ) FROM t LIMIT 5 , 10",
        "SELECT max(a, b), abs((-a)) FROM t LIMIT 10 OFFSET 5",
    ),
    (
        "SELECT a NOT LIKE 'x%' ESCAPE '!' , b GLOB '*' , a NOT IN ( 1 , 2 ) , a IN ( ) , c NOTNULL FROM t",
        "SELECT (NOT (a LIKE 'x%' ESCAPE '!')), (b GLOB '*'), (NOT (a IN (1, 2))), (a IN ()), (c IS NOT NULL) FROM t",
    ),
    (
        "SELECT a BETWEEN 1 AND 2 AND b , a NOT BETWEEN b AND c , a IS NOT NULL , a NOT NULL , b ISNULL FROM t",
        "SELECT ((a BETWEEN 1 AND 2) AND b), (NOT (a BETWEEN b AND c)), (a IS NOT NULL), (a IS NOT NULL), (b IS NULL) FROM t",
    ),
    (
        "SELECT a IS NOT DISTINCT FROM b , a IS DISTINCT FROM b , a IS TRUE , NOT FALSE FROM t",
        "SELECT (a IS b), (a IS NOT b), (a IS TRUE), (NOT FALSE) FROM t",
    ),
    (
        "SELECT CASE a WHEN 1 THEN 2 WHEN 3 THEN 4 ELSE 5 END , CASE WHEN a THEN b END FROM t",
        "SELECT CASE a WHEN 1 THEN 2 WHEN 3 THEN 4 ELSE 5 END, CASE WHEN a THEN b END FROM t",
    ),
    (
        "SELECT CAST ( a AS VARCHAR ( 10 , 2 ) ) , a COLLATE nocase || b , ~ a FROM t",
        "SELECT CAST(a AS VARCHAR ( 10 , 2 )), ((a COLLATE nocase) || b), (~a) FROM t",
    ),
    (
        "SELECT a + b - c * 1 / 2 % 3 & 4 | 5 << 6 >> 7 , a < b , a <= b , a <> b , a != b , a == b , a >= b FROM t",
        "SELECT ((((((a + b) - (((c * 1) / 2) % 3)) & 4) | 5) << 6) >> 7), (a < b), (a <= b), (a <> b), (a <> b), (a = b), (a >= b) FROM t",
    ),
    (
        "INSERT INTO t ( a , b ) VALUES ( 1 , 2 ) , ( 3 , x'00ff' )",
        "INSERT INTO t(a, b) VALUES (1, 2), (3, x'00ff')",
    ),
    (
        "INSERT OR IGNORE INTO t SELECT a , b , c FROM u",
        "INSERT OR IGNORE INTO t SELECT a, b, c FROM u",
    ),
    (
        "REPLACE INTO t DEFAULT VALUES",
        "INSERT OR REPLACE INTO t DEFAULT VALUES",
    ),
    (
        "UPDATE OR FAIL t SET a = 1 , b = b + 1 WHERE c = 2.5e3",
        "UPDATE OR FAIL t SET a = 1, b = (b + 1) WHERE (c = 2500.0)",
    ),
    (
        "DELETE FROM t WHERE a = 0x1F",
        "DELETE FROM t WHERE (a = 31)",
    ),
    (
        "CREATE TABLE IF NOT EXISTS n ( a INTEGER PRIMARY KEY DESC AUTOINCREMENT , b VARCHAR ( 20 ) NOT NULL UNIQUE DEFAULT - 5 ) STRICT , WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS n(a INTEGER PRIMARY KEY DESC AUTOINCREMENT, b VARCHAR ( 20 ) NOT NULL UNIQUE DEFAULT ((-5))) WITHOUT ROWID, STRICT",
    ),
    (
        "CREATE TABLE n ( a , b CHECK ( b > 1 ) DEFAULT ( 1 + 2 ) COLLATE nocase , CONSTRAINT k PRIMARY KEY ( a DESC , b COLLATE rtrim ) , UNIQUE ( b ) CHECK ( a ) )",
        "CREATE TABLE n(a, b CHECK ((b > 1)) DEFAULT ((1 + 2)) COLLATE nocase, PRIMARY KEY (a DESC, b COLLATE rtrim), UNIQUE (b), CHECK (a))",
    ),
    (
        "CREATE UNIQUE INDEX IF NOT EXISTS i ON t ( a COLLATE nocase DESC , b ASC )",
        "CREATE UNIQUE INDEX IF NOT EXISTS i ON t(a COLLATE nocase DESC, b)",
    ),
    ("DROP TABLE IF EXISTS t", "DROP TABLE IF EXISTS t"),
    ("DROP INDEX IF EXISTS i", "DROP INDEX IF EXISTS i"),
    ("ANALYZE", "ANALYZE"),
    ("BEGIN IMMEDIATE TRANSACTION", "BEGIN IMMEDIATE"),
    ("COMMIT TRANSACTION", "COMMIT"),
    ("ROLLBACK", "ROLLBACK"),
    (
        "EXPLAIN QUERY PLAN SELECT a FROM t",
        "EXPLAIN QUERY PLAN SELECT a FROM t",
    ),
];

/// Parses statements, and removes the texts that are in the tree.
fn tree(sql: &str) -> Vec<Statement> {
    let mut statements = parse(sql).unwrap();
    for statement in &mut statements {
        let statement = match statement {
            Statement::Explain { statement, .. } => statement,
            statement => statement,
        };
        match statement {
            Statement::CreateTable(table) => table.text.clear(),
            Statement::CreateIndex(index) => index.text.clear(),
            _ => {}
        }
    }
    statements
}

/// Parses one statement and writes it back.
fn printed(sql: &str) -> String {
    let statements = parse(sql).unwrap_or_else(|err| panic!("{sql}\n{err}"));
    assert_eq!(statements.len(), 1, "{sql}");
    statements[0].to_string()
}

/// Parses an expression and writes it back.
fn printed_expr(sql: &str) -> String {
    printed(&format!("SELECT {sql}"))["SELECT ".len()..].to_owned()
}

/// Parses `SELECT value` and returns the value.
fn literal(sql: &str) -> Value {
    let statements = parse(&format!("SELECT {sql}")).unwrap_or_else(|err| panic!("{sql}\n{err}"));
    let [Statement::Select(select)] = &statements[..] else {
        panic!("{sql}: {statements:?}");
    };
    let [
        ResultColumn::Expr {
            expr: Expr::Literal(value),
            alias: None,
        },
    ] = &select.columns[..]
    else {
        panic!("{sql}: {select:?}");
    };
    value.clone()
}

/// Returns the message and the position of a syntax error.
fn syntax_error(sql: &str) -> (String, usize) {
    match parse(sql) {
        Err(Error::Syntax { message, position }) => (message, position),
        other => panic!("{sql}: {other:?}"),
    }
}

/// A database with the tables that the generated statements use.
fn sqlite() -> Connection {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t(a, b, c);
         CREATE TABLE u(a, b, c);
         INSERT INTO t VALUES (3, 'abc', NULL), (-2.5, '7', 1), (0, 'A', x'41');",
    )
    .unwrap();
    db
}

/// Runs a query. The result is the rows, or the message of the error.
fn rows(db: &Connection, sql: &str) -> Result<Vec<Vec<SqliteValue>>, String> {
    let run = || -> rusqlite::Result<_> {
        let mut statement = db.prepare(sql)?;
        let columns = statement.column_count();
        statement
            .query_map([], |row| (0..columns).map(|i| row.get(i)).collect())?
            .collect()
    };
    run().map_err(|err| match err {
        // The second value is the message, without the text of the statement.
        rusqlite::Error::SqlInputError { msg, .. } => msg,
        err => err.to_string(),
    })
}

/// What a parser says about a text.
#[derive(Debug, PartialEq)]
enum Verdict {
    Valid,
    SyntaxError,
    /// The parser gave up for another reason, so we do not know.
    Unknown,
}

fn sqlite_verdict(db: &Connection, sql: &str) -> Verdict {
    let Err(err) = db.prepare(sql) else {
        return Verdict::Valid;
    };
    let message = err.to_string();
    let is_syntax = [
        "syntax error",
        "incomplete input",
        "unrecognized token",
        "same number of terms",
    ]
    .iter()
    .any(|reason| message.contains(reason));
    // SQLite looks up names only after it has read a complete query, but CREATE is different.
    let is_later = ["no such", "ambiguous column name"]
        .iter()
        .any(|reason| message.contains(reason))
        && !sql.starts_with("CREATE");
    match (is_syntax, is_later) {
        (true, _) => Verdict::SyntaxError,
        (_, true) => Verdict::Valid,
        _ => Verdict::Unknown,
    }
}

fn our_verdict(sql: &str) -> Verdict {
    match parse(sql) {
        Ok(_) => Verdict::Valid,
        Err(Error::Syntax { .. }) => Verdict::SyntaxError,
        Err(_) => Verdict::Unknown,
    }
}

/// Asserts that both parsers agree, and returns true if both know the answer.
fn assert_same_verdict(db: &Connection, sql: &str) -> bool {
    let (ours, sqlite) = (our_verdict(sql), sqlite_verdict(db, sql));
    if ours == Verdict::Unknown || sqlite == Verdict::Unknown {
        return false;
    }
    // SQLite looks up the names of the first row before it counts the values of the second one.
    if let Err(Error::Syntax { message, .. }) = parse(sql)
        && message.contains("same number of values")
        && sqlite == Verdict::Valid
    {
        return false;
    }
    assert_eq!(ours, sqlite, "{sql}\n{:?}", parse(sql));
    true
}

/// The forms of an expression. Each `@` stands for another expression, and each `#` for a
/// short one. Most forms have no parentheses, so the strength of the operators matters.
const SHAPES: [&str; 54] = [
    "@ OR @",
    "@ AND @",
    "@ = @",
    "@ == @",
    "@ <> @",
    "@ != @",
    "@ IS @",
    "@ IS NOT @",
    "@ IS DISTINCT FROM @",
    "@ IS NOT DISTINCT FROM @",
    "@ < @",
    "@ <= @",
    "@ > @",
    "@ >= @",
    "@ & @",
    "@ | @",
    "@ << @",
    "@ >> @",
    "@ + @",
    "@ - @",
    "@ * @",
    "@ / @",
    "@ % @",
    "@ || @",
    "NOT @",
    "- @",
    "+@",
    "~@",
    "(@)",
    "(@)",
    "@ ISNULL",
    "@ NOTNULL",
    "@ NOT NULL",
    "@ COLLATE nocase",
    "@ COLLATE binary",
    "@ LIKE @",
    "@ NOT LIKE @ ESCAPE #",
    "@ GLOB @",
    "@ NOT GLOB @",
    "@ BETWEEN @ AND @",
    "@ BETWEEN @ AND @",
    "@ NOT BETWEEN @ AND @",
    "@ IN ()",
    "@ IN (#)",
    "@ NOT IN (#, #)",
    "CASE @ WHEN @ THEN @ END",
    "CASE WHEN @ THEN @ ELSE @ END",
    "CASE # WHEN # THEN # WHEN # THEN # ELSE # END",
    "CAST(@ AS TEXT)",
    "CAST(@ AS INTEGER)",
    "CAST(@ AS numeric(4, 2))",
    "typeof(@)",
    "coalesce(@, @)",
    "max(@, @)",
];
const OPERANDS: [&str; 16] = [
    "a", "b", "c", "t.a", "0", "1", "2", "-3", "2.5", "'a'", "'A'", "'1'", "x'41'", "NULL", "TRUE",
    "FALSE",
];

/// The goal of step 5: our parentheses do not change the meaning of any expression.
#[test]
fn parentheses_do_not_change_what_sqlite_computes() {
    let db = sqlite();
    let mut rng = Rng(5);
    let mut valid = 0;
    let mut with_result = 0;
    for _ in 0..8_000 {
        let depth = 1 + rng.below(4);
        let sql = random_expr(&mut rng, depth, &SHAPES, &OPERANDS);
        assert_same_verdict(&db, &format!("SELECT {sql} FROM t"));
        if parse(&format!("SELECT {sql}")).is_err() {
            continue;
        }
        valid += 1;

        let ours = printed_expr(&sql);
        let expected = rows(&db, &format!("SELECT {sql} FROM t"));
        let actual = rows(&db, &format!("SELECT {ours} FROM t"));
        assert_eq!(actual, expected, "\n{sql}\n{ours}");
        with_result += usize::from(expected.is_ok());

        // Two different trees often have the same result. Their programs differ more often.
        // SQLite replaces `x NOT IN ()` with 1, but it computes `NOT (x IN ())`.
        if sql.contains("NOT IN ()") {
            continue;
        }
        let expected = rows(&db, &format!("EXPLAIN SELECT {sql} FROM t"));
        let actual = rows(&db, &format!("EXPLAIN SELECT {ours} FROM t"));
        assert_eq!(actual, expected, "\n{sql}\n{ours}");

        assert_eq!(printed_expr(&ours), ours, "{sql}");
    }
    assert!(
        valid > 6_000 && with_result > 5_000,
        "{valid}, {with_result}"
    );
}

#[test]
fn stronger_operators_come_first() {
    for (sql, expected) in [
        ("1 + 2 * 3", "(1 + (2 * 3))"),
        ("1 * 2 + 3", "((1 * 2) + 3)"),
        ("1 - 2 - 3", "((1 - 2) - 3)"),
        ("(1 - (2 - 3))", "(1 - (2 - 3))"),
        ("a OR b AND NOT c = 1", "(a OR (b AND (NOT (c = 1))))"),
        ("a = b < c", "(a = (b < c))"),
        ("a < b + c || d", "(a < (b + (c || d)))"),
        ("-a || b", "((-a) || b)"),
        ("-a COLLATE nocase", "((-a) COLLATE nocase)"),
        ("- - 1", "(-(-1))"),
        ("1 + NOT 2 = 3", "(1 + (NOT (2 = 3)))"),
        ("NOT NOT a", "(NOT (NOT a))"),
        // The first AND belongs to BETWEEN.
        ("a BETWEEN 1 AND 2 AND b", "((a BETWEEN 1 AND 2) AND b)"),
        (
            "a BETWEEN b = 1 AND 2 = c",
            "((a BETWEEN (b = 1) AND 2) = c)",
        ),
        ("a LIKE b ESCAPE c || d", "(a LIKE b ESCAPE (c || d))"),
    ] {
        assert_eq!(printed_expr(sql), expected, "{sql}");
    }
}

#[test]
fn several_spellings_give_the_same_tree() {
    for (sql, expected) in [
        ("a == b", "(a = b)"),
        ("a != b", "(a <> b)"),
        ("a ISNULL", "(a IS NULL)"),
        ("a NOTNULL", "(a IS NOT NULL)"),
        ("a NOT NULL", "(a IS NOT NULL)"),
        ("a IS DISTINCT FROM b", "(a IS NOT b)"),
        ("a IS NOT DISTINCT FROM b", "(a IS b)"),
        ("a NOT LIKE b", "(NOT (a LIKE b))"),
        ("a NOT BETWEEN 1 AND 2", "(NOT (a BETWEEN 1 AND 2))"),
        ("a NOT IN (1, 2)", "(NOT (a IN (1, 2)))"),
        ("a IN ()", "(a IN ())"),
        ("[a b] + \"c\"\"d\" + `e`", "((\"a b\" + \"c\"\"d\") + e)"),
        ("true", "TRUE"),
        ("\"true\"", "\"true\""),
        ("count(ALL a)", "count(a)"),
        ("Count(*)", "Count(*)"),
        ("count(*) over", "count(*) AS over"),
        ("count(*) over FROM t", "count(*) AS over FROM t"),
        ("count(*) filter FROM t", "count(*) AS filter FROM t"),
        // Only a minus makes this number an integer.
        ("+9223372036854775808", "(+9.223372036854776e18)"),
    ] {
        assert_eq!(printed_expr(sql), expected, "{sql}");
    }
}

#[test]
fn literals_have_the_value_that_sqlite_gives_them() {
    let db = sqlite();
    for sql in [
        "0",
        "007",
        "1_000",
        "9223372036854775807",
        "9223372036854775808",
        "10000000000000000000",
        "99999999999999999999",
        "\u{feff}1",
        "-9223372036854775808",
        "0x1F",
        "0X7fff_ffff",
        "0xffffffffffffffff",
        "0x8000000000000000",
        "0x00000000000000000001",
        "0x0",
        "1.5",
        ".5",
        "5.",
        "1e3",
        "1E+3",
        "1.5e-3",
        "1_0.0_1e1_0",
        "9e999",
        "''",
        "'it''s'",
        "'a\nb'",
        "'é🦀'",
        "x''",
        "X'00fF'",
        "NULL",
    ] {
        let expected = &rows(&db, &format!("SELECT {sql}")).unwrap()[0][0];
        let value = literal(sql);
        let same = match (&value, expected) {
            (Value::Null, SqliteValue::Null) => true,
            (Value::Integer(ours), SqliteValue::Integer(theirs)) => ours == theirs,
            (Value::Real(ours), SqliteValue::Real(theirs)) => ours.to_bits() == theirs.to_bits(),
            (Value::Text(ours), SqliteValue::Text(theirs)) => ours == theirs,
            (Value::Blob(ours), SqliteValue::Blob(theirs)) => ours == theirs,
            _ => false,
        };
        assert!(same, "{sql}: {value:?}, {expected:?}");
        // The printed text gives the same value again.
        assert_eq!(literal(&printed_expr(sql)), value, "{sql}");
    }
}

#[test]
fn unusual_tokens_are_valid_exactly_when_sqlite_accepts_them() {
    let db = sqlite();
    for expr in [
        "1_",
        "1__0",
        "1._5",
        "1_.5",
        "1e_5",
        "1e5_",
        "0x",
        "0x_1",
        "0x1_",
        "0xg",
        "12abc",
        "1e",
        "1e+",
        "1.5.5",
        "1..2",
        "0x10000000000000000",
        "x'0'",
        "x'0g'",
        "x'00",
        "x '00'",
        "'abc",
        "\"abc",
        "[abc",
        "`abc",
        "1 /* 2",
        "1 /* 2 */ + 3",
        "1 /*/ 2",
        "1 /*/ 2 */",
        "1 /*",
        "1 -- 2",
        "1 -- 2\n + 3",
        "1 ! 2",
        "1 # 2",
        "1 \\ 2",
        "1 = = 2",
        "1 < > 2",
        "1 | | 2",
        "{1}",
        "\u{feff}1",
        "'t'.a",
        "CAST(1 AS x(1, -2))",
        "CAST(1 AS x(1, 2, 3))",
        "a$b",
        "_a",
        "é",
        "a\u{a0}",
        "1\t+\r\n\x0c2",
        "1; ",
        "1;; ;",
        "'a' 'b'",
        "1 \"b\"",
        "1 [b]",
        "1 b",
        "1 AS 'b'",
        "()",
        "(1",
        "1)",
        "(1))",
    ] {
        assert!(
            assert_same_verdict(&db, &format!("SELECT {expr}")) || expr == "0x10000000000000000",
            "{expr}: {:?}",
            parse(&format!("SELECT {expr}")),
        );
    }
}

/// Each keyword of SQLite appears in 26 places where a name can be.
#[test]
fn keywords_are_names_in_the_same_places_as_in_sqlite() {
    let db = sqlite();
    let mut known = 0;
    for word in KEYWORDS.split_whitespace().chain(["TRUE", "FALSE"]) {
        for template in [
            "SELECT ? FROM t",
            "SELECT ? + 1 FROM t",
            "SELECT 1 AS ?",
            "SELECT 1 ?",
            "SELECT ?.a FROM t",
            "SELECT t.? FROM t",
            "SELECT a ?",
            "SELECT ?(1)",
            "SELECT * FROM ?",
            "SELECT * FROM t ?",
            "SELECT * FROM t AS ?",
            "SELECT 1 COLLATE ?",
            "CREATE TABLE ?(a)",
            "CREATE TABLE n(?)",
            "CREATE TABLE n(a ?)",
            "CREATE TABLE n(a DEFAULT ?)",
            "CREATE TABLE n(a, ?)",
            "CREATE INDEX ? ON t(a)",
            "CREATE INDEX n ON t(?)",
            "INSERT INTO ? VALUES (1)",
            "INSERT INTO t(?) VALUES (1)",
            "UPDATE t SET ? = 1",
            "DELETE FROM ?",
            "DROP TABLE ?",
            "COMMIT TRANSACTION ?",
            "CREATE TABLE n(a, CONSTRAINT ? CHECK (1))",
        ] {
            let sql = template.replace('?', word);
            known += usize::from(assert_same_verdict(&db, &sql));

            // A quoted keyword is always a name, and the printed name keeps its meaning.
            let sql = template.replace('?', &format!("\"{word}\""));
            let ours = printed(&sql);
            assert_eq!(tree(&ours), tree(&sql), "{ours}");
            assert_ne!(sqlite_verdict(&db, &ours), Verdict::SyntaxError, "{ours}");
        }
    }
    assert!(known > 3_000, "{known}");
}

#[test]
fn printed_statements_mean_the_same() {
    let db = sqlite();
    for (sql, expected) in STATEMENTS {
        let ours = printed(sql);
        assert_eq!(ours, expected);
        assert_eq!(tree(&ours), tree(sql), "{ours}");
        assert!(
            assert_same_verdict(&db, sql) || sql.contains("AUTOINCREMENT"),
            "{sql}"
        );
        if !sql.starts_with("EXPLAIN") {
            let explain = |sql: &str| rows(&db, &format!("EXPLAIN {sql}"));
            // The program of CREATE contains the text of the statement.
            if !sql.starts_with("CREATE") {
                assert_eq!(explain(&ours), explain(sql), "{ours}");
            }
        }
    }
}

/// Removes, repeats, and replaces words of valid statements.
#[test]
fn damaged_statements_are_valid_exactly_when_sqlite_accepts_them() {
    let db = sqlite();
    let mut rng = Rng(55);
    let words: Vec<&str> = STATEMENTS
        .iter()
        .flat_map(|(sql, _)| sql.split(' '))
        .collect();
    let (mut valid, mut wrong) = (0, 0);
    for _ in 0..20_000 {
        let mut sql: Vec<&str> = STATEMENTS[rng.below(STATEMENTS.len())]
            .0
            .split(' ')
            .collect();
        for _ in 0..=rng.below(2) {
            let i = rng.below(sql.len());
            match rng.below(4) {
                0 if sql.len() > 1 => {
                    sql.remove(i);
                }
                1 => sql.insert(i, words[rng.below(words.len())]),
                2 => sql.truncate(i + 1),
                _ => sql[i] = words[rng.below(words.len())],
            }
        }
        let sql = sql.join(" ");
        if assert_same_verdict(&db, &sql) {
            if let Ok(statements) = parse(&sql) {
                valid += 1;
                let ours = statements[0].to_string();
                assert_eq!(tree(&ours), tree(&sql), "{sql}\n{ours}");
            } else {
                wrong += 1;
            }
        }
    }
    assert!(valid > 2_500 && wrong > 5_000, "{valid}, {wrong}");
}

#[test]
fn the_end_of_a_table_definition_follows_the_rules_of_sqlite() {
    let db = sqlite();
    for sql in [
        "(a) STRICT",
        "(a INT) STRICT",
        "(a INT) STRICT,",
        "(a INT), STRICT",
        "(a INT), , STRICT",
        "(a INT) STRICT STRICT",
        "(a PRIMARY KEY) WITHOUT ROWID",
        "(a PRIMARY KEY), WITHOUT ROWID",
        "(a INT PRIMARY KEY) WITHOUT ROWID, STRICT",
        "(a INT PRIMARY KEY) STRICT, WITHOUT ROWID",
        "(a),",
        "(a,)",
        "()",
        "(a DEFAULT 'x')",
        "(a DEFAULT 'x'.y)",
        "(a DEFAULT true)",
        "(a DEFAULT true(1))",
        "(a DEFAULT -true)",
        "(a DEFAULT -5)",
        "(a DEFAULT - -5)",
        "(a DEFAULT -(5))",
        "(a DEFAULT +1.5 NOT NULL)",
        "(a DEFAULT NULL)",
        "(a DEFAULT -9223372036854775808)",
        "(a DEFAULT NOT 1)",
        "(a DEFAULT 1 + 1)",
        "(a DEFAULT)",
        "(a DEFAULT b.c)",
    ] {
        let sql = format!("CREATE TABLE n{sql}");
        let is_known = assert_same_verdict(&db, &sql);
        // A strict table needs a type for each column, which the parser does not check.
        assert!(is_known || sql.contains("(a) STRICT"), "{sql}");
    }
}

/// Any text gives a result or an error, and never a panic.
#[test]
fn random_text_does_not_panic() {
    let mut rng = Rng(555);
    let pieces = [
        "SELECT",
        " ",
        "'",
        "\"",
        "[",
        "]",
        "`",
        "(",
        ")",
        ",",
        ";",
        ".",
        "x'",
        "0x",
        "1",
        "_",
        "e",
        "é",
        "🦀",
        "\u{feff}",
        "\0",
        "\n",
        "--",
        "/*",
        "*/",
        "->",
        "NOT",
        "BETWEEN",
        "AND",
        "CASE",
        "WHEN",
        "IN",
        "CREATE TABLE",
        "a",
        "$",
        "?",
        "-",
        "+",
        "9223372036854775808",
    ];
    for _ in 0..20_000 {
        let mut sql =
            String::from(["", "SELECT ", "SELECT a FROM ", "CREATE TABLE t(a "][rng.below(4)]);
        for _ in 0..rng.below(12) {
            sql.push_str(pieces[rng.below(pieces.len())]);
        }
        if let Err(Error::Syntax { position, .. }) = parse(&sql) {
            assert!(sql.is_char_boundary(position), "{sql:?}: {position}");
        }
    }
}

#[test]
fn deep_expressions_are_an_error_and_not_a_stack_overflow() {
    let deep = |levels: usize| {
        [
            format!("SELECT {}1{}", "(".repeat(levels), ")".repeat(levels)),
            format!("SELECT {}1", "- ".repeat(levels)),
            format!("SELECT {}1", "NOT ".repeat(levels)),
            format!("SELECT 1{}", " + 1".repeat(levels)),
            format!("SELECT 1{}", " ISNULL".repeat(levels)),
            format!("SELECT 1{}", " COLLATE nocase".repeat(levels)),
            format!("SELECT {}1{}", "abs(".repeat(levels), ")".repeat(levels)),
            format!("SELECT 1{}{}", " IN (1".repeat(levels), ")".repeat(levels)),
            format!(
                "SELECT {}1{}",
                "CASE WHEN ".repeat(levels),
                " THEN 1 END".repeat(levels)
            ),
        ]
    };
    for sql in deep(99) {
        assert!(parse(&sql).is_ok(), "{sql}");
    }
    // Our parentheses can double the number of levels.
    for sql in deep(49) {
        let ours = printed(&sql);
        assert_eq!(tree(&ours), tree(&sql));
    }
    // Each side alone is small enough, but not both together.
    let chain = " + 1".repeat(60);
    let two_chains = format!("SELECT (1{chain}){chain}");
    for sql in deep(100)
        .into_iter()
        .chain(deep(100_000))
        .chain([two_chains])
    {
        let result = parse(&sql);
        assert!(
            matches!(result, Err(Error::Unsupported(what)) if what.contains("levels")),
            "{}",
            &sql[..50]
        );
    }
    // A long list is not deep.
    let list = "1 + 1, ".repeat(5_000);
    assert!(parse(&format!("SELECT a IN ({list} 1), {list} 1")).is_ok());
}

#[test]
fn errors_say_what_is_wrong_and_where() {
    for (sql, message, position) in [
        ("SELECT 1 +", "expected a value, but the text ends", 10),
        ("SELECT 1 + FROM t", "expected a value, but found FROM", 11),
        (
            "SELECT a FROM t WHERE",
            "expected a value, but the text ends",
            21,
        ),
        (
            "SELECT 'é' 1",
            "expected the end of the statement, but found 1",
            12,
        ),
        (
            "SELECT * FROM t ON 1",
            "expected the end of the statement, but found ON",
            16,
        ),
        ("SELEC 1", "expected a statement, but found SELEC", 0),
        ("SELECT 'abc", "this quote has no end", 7),
        ("SELECT 1 ! 2", "this character has no meaning", 9),
        ("SELECT 12ab", "this is not a number", 7),
        ("CREATE TABLE t(a", "expected ), but the text ends", 16),
        (
            "INSERT INTO t VALUES (1), (1, 2)",
            "all rows of VALUES need the same number of values",
            32,
        ),
    ] {
        assert_eq!(syntax_error(sql), (message.to_owned(), position), "{sql}");
    }
}

#[test]
fn known_features_that_are_missing_have_their_own_error() {
    for (sql, feature) in [
        ("SELECT (SELECT 1)", "subqueries"),
        ("SELECT a IN (SELECT 1)", "subqueries"),
        ("SELECT EXISTS (SELECT 1)", "subqueries"),
        ("SELECT * FROM (SELECT 1)", "subqueries"),
        ("SELECT a IN t", "IN with"),
        ("SELECT (1, 2) = (1, 2)", "row values"),
        ("SELECT a -> 'b'", "JSON"),
        ("SELECT a REGEXP 'b'", "REGEXP"),
        ("SELECT ?1", "parameters"),
        ("SELECT :name", "parameters"),
        ("SELECT $name", "parameters"),
        ("SELECT main.t.a FROM t", "names with a database"),
        ("SELECT * FROM main.t", "names with a database"),
        ("SELECT count(*) OVER (ORDER BY a)", "window"),
        ("SELECT count(*) FILTER (WHERE a)", "FILTER"),
        ("SELECT a FROM t WINDOW w AS (ORDER BY a)", "window"),
        (
            "SELECT a FROM t x WHERE 1 WINDOW w AS (ORDER BY a)",
            "window",
        ),
        ("SELECT * FROM t INNER NATURAL JOIN u", "kind of join"),
        ("SELECT a IN left", "IN with"),
        ("INSERT INTO t(a) VALUES (1) UNION ALL SELECT 2", "compound"),
        (
            "CREATE TABLE n(a DEFAULT -CURRENT_TIMESTAMP)",
            "date and time",
        ),
        ("SELECT count(a ORDER BY a)", "ORDER BY inside"),
        ("SELECT current_timestamp", "date and time"),
        ("SELECT 1 UNION SELECT 2", "compound"),
        ("SELECT * FROM t LEFT JOIN u ON 1", "outer joins"),
        ("SELECT * FROM t JOIN u USING (a)", "USING"),
        ("SELECT * FROM t NOT INDEXED", "INDEXED BY"),
        ("SELECT * FROM f(1)", "functions that return a table"),
        ("WITH x AS (SELECT 1) SELECT 1", "common table"),
        ("VALUES (1)", "VALUES outside"),
        ("PRAGMA page_size", "this statement"),
        (
            "INSERT INTO t VALUES (1) ON CONFLICT DO NOTHING",
            "ON CONFLICT",
        ),
        ("INSERT INTO t AS x VALUES (1)", "aliases"),
        ("DELETE FROM t RETURNING a", "RETURNING"),
        ("UPDATE t SET (a, b) = (1, 2)", "row values"),
        ("UPDATE t SET a = 1 FROM u", "UPDATE with FROM"),
        ("CREATE TEMP TABLE n(a)", "temporary"),
        ("CREATE TABLE n AS SELECT 1", "CREATE TABLE with AS"),
        ("CREATE VIEW v AS SELECT 1", "this kind of object"),
        ("CREATE TABLE n(a REFERENCES t)", "foreign keys"),
        (
            "CREATE TABLE n(a, FOREIGN KEY (a) REFERENCES t)",
            "foreign keys",
        ),
        (
            "CREATE TABLE n(a, b GENERATED ALWAYS AS (a + 1))",
            "generated",
        ),
        ("CREATE TABLE n(a UNIQUE ON CONFLICT IGNORE)", "ON CONFLICT"),
        ("CREATE INDEX i ON t(a + 1)", "indexes on expressions"),
        ("CREATE INDEX i ON t(a) WHERE a", "indexes with WHERE"),
        ("ROLLBACK TO x", "savepoints"),
    ] {
        match parse(sql) {
            Err(Error::Unsupported(found)) => assert!(found.contains(feature), "{sql}: {found}"),
            other => panic!("{sql}: {other:?}"),
        }
        // Each of these is valid SQL.
        assert_ne!(
            sqlite_verdict(&sqlite(), sql),
            Verdict::SyntaxError,
            "{sql}"
        );
    }
}

/// Column names, types, and defaults are the ones that SQLite finds in the same text.
#[test]
fn column_definitions_match_table_info() {
    let db = Connection::open_in_memory().unwrap();
    let sql = "CREATE TABLE 'my table' (\n  id INTEGER PRIMARY KEY, -- the key\n  \"a b\" VARCHAR( 20 ) NOT NULL,\n  \
        c, [d] unsigned big int DEFAULT 5, e decimal(10,-2) DEFAULT 'x' UNIQUE, f DEFAULT abc)";
    db.execute_batch(sql).unwrap();
    // `sqlite_schema` holds the text that step 7 will parse.
    let stored: String = db
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let [Statement::CreateTable(table)] = &parse(&stored).unwrap()[..] else {
        panic!("not a table");
    };
    assert_eq!(table.name, "my table");
    // SQLite builds the same text from the statement.
    assert_eq!(table.text, stored);
    let text = |sql| match &parse(sql).unwrap()[..] {
        [Statement::CreateTable(table)] => table.text.clone(),
        other => panic!("{other:?}"),
    };
    let sql = "create  table if not exists T ( a ) ; ";
    assert_eq!(text(sql), "CREATE TABLE T ( a )");
    let ours: Vec<_> = table
        .columns
        .iter()
        .map(|column| {
            (
                column.name.clone(),
                column.type_name.clone().unwrap_or_default(),
            )
        })
        .collect();
    let theirs: Vec<(String, String)> = db
        .prepare("SELECT name, type FROM pragma_table_info('my table')")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(ours, theirs);
}

#[test]
fn a_text_can_hold_several_statements() {
    let statements = parse(";; BEGIN; SELECT 1;\n-- nothing\n; COMMIT").unwrap();
    let texts: Vec<_> = statements.iter().map(ToString::to_string).collect();
    assert_eq!(texts, ["BEGIN", "SELECT 1", "COMMIT"]);
    assert_eq!(parse(" -- nothing").unwrap(), []);
    assert_eq!(printed_expr("1; "), "1");
    // Real SQLite does not have this mode, but Turso does.
    assert_eq!(printed("begin concurrent"), "BEGIN CONCURRENT");
}
