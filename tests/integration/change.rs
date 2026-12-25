use std::fs;
use std::thread;

use literust::pager::Pager;
use literust::{Database, Error, Value};
use rusqlite::Connection;

use crate::query::{OPERANDS, SHAPES, VALUES, run, sqlite_run};
use crate::support::{Rng, TempDb, TestFile, assert_healthy, our_rows, random_expr, sqlite_rows};

/// The same database in both engines. Ours is in memory, and SQLite has a file.
struct Pair {
    ours: Database,
    file: TestFile,
    conn: Connection,
    theirs: TempDb,
}

impl Pair {
    fn new(name: &str) -> Self {
        Self::with_page_size(name, 4096)
    }

    fn with_page_size(name: &str, page_size: usize) -> Self {
        let theirs = TempDb::with_page_size(name, page_size);
        let file = TestFile::with_bytes(theirs.read());
        let conn = theirs.connect();
        // Without this, SQLite waits for the disk after each statement.
        conn.execute_batch("PRAGMA synchronous = OFF").unwrap();
        Self {
            ours: open(&file),
            file,
            conn,
            theirs,
        }
    }

    /// Gives our engine a copy of the file from SQLite.
    fn reload(&mut self) {
        self.file = TestFile::with_bytes(self.theirs.read());
        self.ours = open(&self.file);
    }

    /// Runs one statement in both engines, and asserts that the results are equal.
    ///
    /// Returns the number of changed rows or the message.
    fn run(&mut self, sql: &str) -> Result<u64, String> {
        let ours = match self.ours.execute(sql) {
            Err(Error::Unsupported(what)) => panic!("not supported: {what}\n{sql}"),
            result => result.map_err(|error| error.to_string()),
        };
        let expected = sqlite_execute(&self.conn, sql);
        assert_eq!(ours, expected, "\n{sql}");
        ours
    }

    /// Runs many statements, which must work.
    fn run_all(&mut self, sql: &str) {
        for statement in literust::sql::parse(sql).unwrap() {
            self.run(&statement.to_string()).unwrap();
        }
    }

    fn assert_same_rows(&self, table: &str, context: &str) {
        let sql = format!("SELECT _rowid_, * FROM {table}");
        let expected = sqlite_run(&self.conn, &sql).unwrap();
        assert_eq!(run(&self.ours, &sql).unwrap(), expected, "\n{context}");
    }

    /// Compares the stored values, and lets SQLite check our file.
    fn finish(self, tables: &[&str]) {
        let Self {
            file, conn, theirs, ..
        } = self;
        let ours = TempDb::new(&format!(
            "{}_ours",
            theirs.path().file_stem().unwrap().to_str().unwrap()
        ));
        ours.write(&file.bytes());
        assert_healthy(&ours);
        let schema_format = |db: &TempDb| db.read()[44..48].to_vec();
        assert_eq!(schema_format(&ours), schema_format(&theirs));
        let our_conn = ours.connect();
        for table in tables {
            // This compares the types on the disk, such as 5 for 5.0.
            let stored = our_rows(&ours, table).unwrap();
            assert_eq!(stored, our_rows(&theirs, table).unwrap(), "{table}");
            let sql = format!("SELECT _rowid_, * FROM \"{table}\"");
            let expected = sqlite_rows(&conn, &sql, []);
            assert_eq!(sqlite_rows(&our_conn, &sql, []), expected);
        }
        let definitions = "SELECT rowid, type, name, tbl_name, sql FROM sqlite_schema";
        assert_eq!(
            sqlite_rows(&our_conn, definitions, []),
            sqlite_rows(&conn, definitions, [])
        );
    }
}

fn open(file: &TestFile) -> Database {
    Database::new(Pager::new(Box::new(file.clone())).unwrap()).unwrap()
}

fn sqlite_execute(conn: &Connection, sql: &str) -> Result<u64, String> {
    let count = || -> u32 {
        let sql = "SELECT total_changes()";
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    };
    let before = count();
    match conn.execute_batch(sql) {
        Ok(()) => Ok((count() - before).into()),
        Err(rusqlite::Error::SqlInputError { msg, .. }) => Err(msg),
        Err(error) => Err(error.to_string()),
    }
}

/// The goal of step 7.
#[test]
fn one_script_gives_the_same_data_in_both_engines() {
    let mut pair = Pair::new("change_script");
    pair.run_all(
        "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL, age INT CHECK (age >= 0));
        CREATE TABLE IF NOT EXISTS users(other);
        CREATE TABLE [log entries](at REAL DEFAULT 1, \"what?\" TEXT DEFAULT ('no' || 'ne'), n);
        INSERT INTO users VALUES (NULL, 'Ada', 36), (7, 'Alan', '41'), (NULL, 'Grace', 85.0);
        INSERT INTO users(age, name) VALUES (28, 5);
        INSERT INTO [log entries] DEFAULT VALUES;
        INSERT INTO [log entries](n) SELECT id * 2 FROM users WHERE age > 30 LIMIT 2;
        UPDATE users SET age = age + 1, name = name || ' (' || age || ')' WHERE id >= 7;
        UPDATE [log entries] SET at = rowid, n = at;
        DELETE FROM users WHERE name LIKE 'grace%';
        INSERT OR REPLACE INTO users VALUES (1, 'Ada L.', NULL);
        CREATE TABLE empty(a INT, b);",
    );
    pair.assert_same_rows("users", "");
    pair.finish(&["users", "log entries", "empty"]);
}

#[test]
fn definitions_have_the_same_mistakes_as_in_sqlite() {
    let mut pair = Pair::new("change_definitions");
    pair.conn
        .execute_batch(
            "CREATE TABLE old(a); CREATE INDEX i ON old(a); CREATE VIEW v AS SELECT 1;
            CREATE TRIGGER g AFTER INSERT ON old BEGIN SELECT 1; END;",
        )
        .unwrap();
    pair.reload();
    for (sql, message) in [
        ("CREATE TABLE OLD(a)", "table OLD already exists"),
        ("CREATE TABLE V(a)", "view V already exists"),
        ("CREATE TABLE I(a)", "there is already an index named I"),
        (
            "CREATE TABLE IF NOT EXISTS i(a)",
            "there is already an index named i",
        ),
        (
            "CREATE TABLE Sqlite_x(a)",
            "object name reserved for internal use: Sqlite_x",
        ),
        (
            "CREATE TABLE IF NOT EXISTS sqlite_schema(a)",
            "object name reserved for internal use: sqlite_schema",
        ),
        ("CREATE TABLE t(a, b, A)", "duplicate column name: A"),
        (
            "CREATE TABLE t(a PRIMARY KEY, b PRIMARY KEY)",
            "table \"t\" has more than one primary key",
        ),
        (
            "CREATE TABLE t(a INTEGER PRIMARY KEY, PRIMARY KEY (a))",
            "table \"t\" has more than one primary key",
        ),
        (
            "CREATE TABLE t(a, b DEFAULT (1 + a))",
            "default value of column [b] is not constant",
        ),
        ("CREATE TABLE t(a CHECK (b > 0))", "no such column: b"),
        ("CREATE TABLE t(a, CHECK (u.a > 0))", "no such column: u.a"),
        (
            "CREATE TABLE t(a CHECK (missing(a)))",
            "no such function: missing",
        ),
        (
            "CREATE TABLE t(a COLLATE missing)",
            "no such collation sequence: missing",
        ),
        (
            "CREATE TABLE t(a INT PRIMARY KEY AUTOINCREMENT)",
            "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
        ),
        (
            "CREATE TABLE t(a INT, b) STRICT",
            "missing datatype for t.b",
        ),
        (
            "CREATE TABLE t(a INT, b VARCHAR(5)) STRICT",
            "unknown datatype for t.b: \"VARCHAR(5)\"",
        ),
    ] {
        assert_eq!(pair.run(sql), Err(message.to_owned()));
    }
    let columns = |count: usize| {
        let names: Vec<_> = (0..count).map(|i| format!("c{i}")).collect();
        names.join(", ")
    };
    assert_eq!(
        pair.run(&format!("CREATE TABLE wide({})", columns(2001))),
        Err("too many columns on wide".to_owned())
    );
    for sql in [
        &format!("CREATE TABLE wide({})", columns(2000)),
        "CREATE TABLE IF NOT EXISTS old(b, b)",
        "CREATE TABLE IF NOT EXISTS v(b)",
        // Neither the name of a trigger nor the start of a longer name matters.
        "CREATE TABLE g(a)",
        "CREATE TABLE sqlite(a)",
        "CREATE TABLE \"é日 sqlite_\"(a)",
        // The functions of a default value are only looked up when a row needs it.
        "CREATE TABLE later(a DEFAULT (missing(1)))",
        "CREATE TABLE strict_types(a INT, b \"INTEGER\", c Real, d TEXT, e BLOB, f any) STRICT",
        "CREATE TABLE option1(a INT) STRICT  /* 1 */ ;",
        "CREATE TABLE option2(a INT) STRICT -- 1\n",
        "CREATE TABLE no_option(a INT)  /* 1 */ ;",
        "CREATE /* 1 */ TABLE /* 2 */ comments /* 3 */ (a -- 4\n) /* 5 */ ; -- 6",
        "INSERT INTO wide(c1999) VALUES (5)",
    ] {
        pair.run(sql).unwrap();
    }
    let sql = "INSERT INTO later DEFAULT VALUES";
    let error = pair.ours.execute(sql).unwrap_err();
    assert_eq!(error.to_string(), "no such function: missing");
    let error = sqlite_execute(&pair.conn, sql).unwrap_err();
    assert_eq!(error, "unknown function: missing()");
    // The rowid would be one column too many.
    let sql = "SELECT * FROM wide";
    let expected = sqlite_run(&pair.conn, sql).unwrap();
    assert_eq!(run(&pair.ours, sql).unwrap(), expected);
    pair.finish(&["old", "sqlite", "later", "strict_types"]);
}

#[test]
fn mistakes_have_the_same_messages_as_in_sqlite() {
    let mut pair = Pair::new("change_mistakes");
    pair.run_all(
        "CREATE TABLE t(a, b NOT NULL DEFAULT (NULL)); CREATE TABLE k(id INTEGER PRIMARY KEY, a);
        CREATE TABLE q(a INT, b INT CHECK (b < 5), CHECK (q.a < b)); INSERT INTO k VALUES (1, 2);",
    );
    for (sql, message) in [
        ("INSERT INTO no VALUES (1)", "no such table: no"),
        ("UPDATE no SET a = 1", "no such table: no"),
        ("DELETE FROM no", "no such table: no"),
        (
            "INSERT INTO t(c) VALUES (1)",
            "table t has no column named c",
        ),
        (
            "INSERT INTO T(a, a, c) VALUES (1, 2, 3)",
            "table T has no column named c",
        ),
        (
            "INSERT INTO T VALUES (1)",
            "table T has 2 columns but 1 values were supplied",
        ),
        (
            "INSERT INTO t SELECT 1, 2, 3",
            "table t has 2 columns but 3 values were supplied",
        ),
        ("INSERT INTO t(a, b) VALUES (1)", "1 values for 2 columns"),
        (
            "INSERT INTO t(a) SELECT *, 1 FROM k",
            "3 values for 1 columns",
        ),
        ("INSERT INTO t VALUES (1, a)", "no such column: a"),
        ("INSERT INTO t(a, a) VALUES (1, c)", "no such column: c"),
        ("INSERT INTO t SELECT a, c FROM t", "no such column: c"),
        ("INSERT INTO t SELECT a, 1 FROM no", "no such table: no"),
        ("UPDATE t SET c = 1", "no such column: c"),
        ("UPDATE t SET a = c", "no such column: c"),
        ("UPDATE t SET a = k.a", "no such column: k.a"),
        ("UPDATE t SET a = 1 WHERE c", "no such column: c"),
        ("DELETE FROM t WHERE c", "no such column: c"),
        (
            "DELETE FROM sqlite_schema",
            "table sqlite_master may not be modified",
        ),
        (
            "UPDATE sqlite_master SET sql = ''",
            "table sqlite_master may not be modified",
        ),
        (
            "INSERT INTO t(a) VALUES (1)",
            "NOT NULL constraint failed: t.b",
        ),
        (
            "INSERT OR REPLACE INTO t VALUES (1, NULL)",
            "NOT NULL constraint failed: t.b",
        ),
        (
            "INSERT INTO k VALUES (1, 1)",
            "UNIQUE constraint failed: k.id",
        ),
        ("INSERT INTO k VALUES ('x', 1)", "datatype mismatch"),
        (
            "INSERT OR IGNORE INTO k VALUES (0.5, 1)",
            "datatype mismatch",
        ),
        ("UPDATE k SET id = NULL", "datatype mismatch"),
        // The conditions see the values after the conversion, and in this order.
        (
            "INSERT INTO q VALUES (9, 6)",
            "CHECK constraint failed: (b < 5)",
        ),
        (
            "INSERT OR REPLACE INTO q VALUES ('3', '2')",
            "CHECK constraint failed: (q.a < b)",
        ),
    ] {
        assert_eq!(pair.run(sql), Err(message.to_owned()));
    }
    for table in ["t", "k", "q"] {
        pair.assert_same_rows(table, "after the mistakes");
    }
}

#[test]
fn special_values_and_columns_work_like_in_sqlite() {
    let mut pair = Pair::new("change_special");
    pair.run_all(
        "CREATE TABLE t(id INTEGER PRIMARY KEY DEFAULT 7, a DEFAULT 'x', r REAL, i INT);
        INSERT INTO t DEFAULT VALUES;
        INSERT INTO t(a, a) VALUES (1, 2);
        INSERT INTO t(rowid, a, id) VALUES (50, 3, 60);
        INSERT INTO t(oid, a) VALUES (NULL, 4), ('8', 5);
        INSERT INTO t(r, i) VALUES (5, 5.0), ('5', '5.0'), (-0.0, -0.0), (0.0, '-0.0'), ('x', x'35');
        INSERT INTO t(r) VALUES (140737488355327), (140737488355328), (-140737488355328),
            (-140737488355329), (9007199254740993), (1e300), (9e999);
        INSERT INTO t(i) VALUES (-9223372036854775808.0), ('-9223372036854775808.0'),
            (9223372036854775807.0), (' 12 '), ('0x10'), ('1e3');
        UPDATE t SET a = r, r = i, i = a WHERE id < 65;
        UPDATE t SET a = 1, a = a || '!' WHERE id > 65;
        UPDATE t SET r = r;
        CREATE TABLE names(rowid, oid INT, x);
        INSERT INTO names(x) VALUES (CAST(-0.0 AS TEXT) || -(0.0) || -0 || (- -5) || (0 - 0.0)),
            (CAST('-0.0' AS NUMERIC)), (CAST(CAST(-0.0 AS NUMERIC) AS TEXT)),
            (CAST(CAST('-0' AS NUMERIC) AS TEXT)), (CAST(-9223372036854775808 AS TEXT)),
            (CAST(CAST(CAST(-9223372036854775808 AS REAL) AS NUMERIC) AS TEXT));
        INSERT INTO names(_rowid_, oid, rowid) VALUES (9, 10, 2);
        UPDATE names SET rowid = _rowid_, _rowid_ = oid WHERE oid = 10;",
    );
    assert_eq!(pair.run("UPDATE t SET a = 1 WHERE id = 8"), Ok(1));
    assert_eq!(pair.run("INSERT OR REPLACE INTO t(id) VALUES (8)"), Ok(1));
    assert_eq!(
        pair.run("INSERT OR IGNORE INTO t(id) VALUES (8), (9)"),
        Ok(1)
    );
    pair.assert_same_rows("t", "");
    pair.finish(&["t", "names"]);
}

#[test]
fn a_new_rowid_follows_the_largest_one() {
    let mut pair = Pair::new("change_rowid");
    pair.run_all(
        "CREATE TABLE t(a);
        INSERT INTO t(rowid) VALUES (-5); INSERT INTO t VALUES (1);
        DELETE FROM t; INSERT INTO t VALUES (2);
        INSERT INTO t(rowid, a) VALUES (100, 3); DELETE FROM t WHERE rowid = 100;
        INSERT INTO t VALUES (4); INSERT INTO t(rowid) VALUES (9223372036854775806);
        INSERT INTO t VALUES (5);",
    );
    pair.assert_same_rows("t", "");
    // After the largest rowid, both engines choose random ones.
    let sql = "INSERT INTO t VALUES (6), (6), (6)";
    assert_eq!(pair.ours.execute(sql).unwrap(), 3);
    let rows = run(&pair.ours, "SELECT rowid FROM t WHERE a = 6 AND rowid > 0").unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows[0] != rows[1] && rows[1] != rows[2]);
}

#[test]
fn negative_zero_can_be_a_rowid() {
    let mut pair = Pair::new("change_negative_zero");
    pair.run_all("CREATE TABLE t(id INTEGER PRIMARY KEY, a)");
    for (sql, result) in [
        ("INSERT INTO t VALUES (-0.0, -0.0)", Ok(1)),
        ("UPDATE t SET id = 5", Ok(1)),
        ("UPDATE t SET id = a", Ok(1)),
        ("INSERT INTO t SELECT 1, 2 LIMIT -0.0", Ok(0)),
        ("INSERT INTO t SELECT 1, 2 LIMIT 1 OFFSET 0.0 * -1", Ok(1)),
        (
            "INSERT INTO t VALUES ('-0.0', 1)",
            Err("datatype mismatch".to_owned()),
        ),
        ("INSERT INTO t VALUES (-9223372036854775808.0, 1)", Ok(1)),
    ] {
        assert_eq!(pair.run(sql), result);
    }
    pair.finish(&["t"]);
}

/// SQLite does not look at rules whose columns stay the same, and never calculates a value that
/// nobody needs.
#[test]
fn unused_rules_and_values_do_not_matter() {
    let mut pair = Pair::new("change_unused");
    // The old row breaks every rule, which is possible after an `ignore_check_constraints`.
    pair.conn
        .execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a CHECK ((a > 0)), b NOT NULL, c, d,
                CHECK ((rowid < 9)), CHECK ((1 - (t.c > 0))), CHECK (((id < 9) OR d)));
            PRAGMA ignore_check_constraints = ON;
            INSERT INTO t VALUES (10, -1, 1, NULL, 0);
            PRAGMA ignore_check_constraints = OFF;
            PRAGMA writable_schema = ON;
            UPDATE sqlite_schema SET sql = replace(sql, 'c, d,', 'c NOT NULL, d,');
            PRAGMA writable_schema = RESET;
            CREATE TABLE u(a, b);",
        )
        .unwrap();
    pair.reload();
    for sql in [
        "UPDATE t SET b = 2",
        "UPDATE t SET b = NULL",
        "UPDATE t SET a = a",
        "UPDATE t SET c = 5",
        "UPDATE t SET c = NULL",
        "UPDATE t SET d = 0",
        "UPDATE t SET d = 1",
        "UPDATE t SET rowid = 11",
        "UPDATE t SET id = 5",
        "UPDATE u SET a = abs(-9223372036854775807 - 1), a = 5",
        "INSERT INTO u(a, a) VALUES (1, abs(-9223372036854775807 - 1))",
        "INSERT INTO t(id, rowid, a, b, c) VALUES (abs(-9223372036854775807 - 1), 7, 1, 1, 1)",
        "INSERT INTO t(id, rowid, a, b, c) SELECT 'x', 8, 1, 1, 1",
        "UPDATE u SET a = missing, a = 5",
        "INSERT INTO u(a, a) VALUES (1, missing)",
    ] {
        let _ = pair.run(sql); // this compares the results
        pair.assert_same_rows("t", sql);
        pair.assert_same_rows("u", sql);
    }
}

#[test]
fn unusual_types_mean_the_same_as_in_sqlite() {
    let mut pair = Pair::new("change_types");
    let types = [
        "INTEGER GENERATED ALWAYS",
        "GENERATED ALWAYS",
        "INT generated /* 1 */ always",
        "TEXT GENERATED",
        "GENERATED REAL",
        "ALWAYS",
        "\"TEXT\" INT",
        "'BLOB' TEXT",
        "[INTEGER] TEXT",
        "[TEXT] INT",
        "\"BL\"\"OBTEXT\"",
        "\"INTEGER\"",
        "[INTEGER]",
        "`T\"EXT`",
        "\"IN\"\"T\"",
        "TEXT \"INT\"",
        "\"\"",
    ];
    let mut tables = Vec::new();
    for (i, type_name) in types.iter().enumerate() {
        for key in ["", " PRIMARY KEY"] {
            // Only the exact type INTEGER needs no index.
            if !key.is_empty()
                && !["INTEGER GENERATED ALWAYS", "[INTEGER]", "\"INTEGER\""].contains(type_name)
            {
                continue;
            }
            let table = format!("t{i}{}", key.len());
            pair.run(&format!("CREATE TABLE {table}(x {type_name}{key}, y)"))
                .unwrap();
            for value in ["'5'", "6", "7.0"] {
                pair.run(&format!("INSERT INTO {table} VALUES ({value}, {value})"))
                    .unwrap();
            }
            tables.push(table);
        }
        if !type_name.contains("GENERATED") {
            let sql = format!("INSERT INTO t00 SELECT NULL, typeof(CAST('5' AS {type_name}))");
            pair.run(&sql).unwrap();
        }
    }
    let sql = "CREATE TABLE key(x [INTEGER] TEXT PRIMARY KEY)";
    let error = pair.ours.execute(sql).unwrap_err().to_string();
    assert!(error.contains("PRIMARY KEY"), "{error}");
    pair.run("CREATE TABLE s(x INT GENERATED ALWAYS, y \"TEXT\") STRICT")
        .unwrap();
    pair.run("INSERT INTO s VALUES ('5', 6)").unwrap();
    for unknown in ["\"INTEGR\"", "\"INT\" \"TEXT\""] {
        pair.run(&format!("CREATE TABLE bad(x {unknown}) STRICT"))
            .unwrap_err();
    }
    tables.push("s".to_owned());
    let tables: Vec<_> = tables.iter().map(String::as_str).collect();
    pair.finish(&tables);
}

/// Without a list of the right rows, each of these would meet its own changes.
#[test]
fn a_statement_does_not_see_its_own_changes() {
    let mut pair = Pair::with_page_size("change_halloween", 512);
    pair.run_all("CREATE TABLE t(id INTEGER PRIMARY KEY, a); INSERT INTO t VALUES (1, 'start');");
    for _ in 0..8 {
        pair.run("INSERT INTO t(a) SELECT a || id FROM t").unwrap();
    }
    assert_eq!(pair.run("UPDATE t SET id = id + 1000"), Ok(256));
    assert_eq!(pair.run("UPDATE t SET id = id + 3 WHERE id > 1253"), Ok(3));
    assert_eq!(pair.run("UPDATE t SET id = 5000 - id"), Ok(256));
    assert_eq!(
        pair.run("UPDATE t SET a = hex(a) || hex(a) || hex(a)"),
        Ok(256)
    );
    // Each row replaces the next one before its own turn.
    pair.run("UPDATE OR REPLACE t SET id = id + 1 WHERE id % 5 < 3")
        .unwrap();
    pair.assert_same_rows("t", "");
    pair.run("DELETE FROM t WHERE id % 7 <> 0").unwrap();
    pair.finish(&["t"]);
}

#[test]
fn an_error_undoes_only_its_own_statement() {
    let mut pair = Pair::new("change_undo");
    pair.run_all("CREATE TABLE t(a NOT NULL)");
    // `execute` stops at the error. The statements before it stay.
    let sql =
        "INSERT INTO t VALUES (1); INSERT INTO t VALUES (2), (NULL); INSERT INTO t VALUES (3)";
    pair.run(sql).unwrap_err();
    pair.assert_same_rows("t", sql);
    // `OR FAIL` keeps the rows before the error, but only for a rule of the table.
    pair.run("INSERT OR FAIL INTO t VALUES (4), (NULL), (5)")
        .unwrap_err();
    pair.run("INSERT OR FAIL INTO t VALUES (6), (abs(-9223372036854775807 - 1))")
        .unwrap_err();
    pair.run("INSERT OR FAIL INTO t(rowid, a) VALUES (70, 7), ('x', 8)")
        .unwrap_err();
    pair.assert_same_rows("t", "");
    let rows = run(&pair.ours, "SELECT a FROM t").unwrap();
    assert_eq!(rows, [[Value::Integer(1)], [Value::Integer(4)]]);
    // A syntax error stops everything.
    let error = pair.ours.execute("DELETE FROM t; DELETE t").unwrap_err();
    assert!(matches!(error, Error::Syntax { .. }));
    assert_eq!(our_count(&pair.ours), 2);
    pair.finish(&["t"]);
}

#[test]
fn unsupported_changes_say_what_is_missing() {
    let db = TempDb::create(
        "change_unsupported",
        "CREATE TABLE t(a); CREATE TABLE i(a); CREATE INDEX x ON i(a); CREATE TABLE u(a UNIQUE);
        CREATE TABLE g(a); CREATE TRIGGER h AFTER INSERT ON g BEGIN SELECT 1; END;
        CREATE TABLE w(a PRIMARY KEY) WITHOUT ROWID; CREATE VIEW v AS SELECT 1 AS a;
        CREATE TABLE n(a INTEGER PRIMARY KEY AUTOINCREMENT);",
    );
    let before = db.read();
    let mut ours = Database::open(db.path()).unwrap();
    for (sql, what) in [
        ("INSERT INTO I VALUES (1)", "index"),
        ("UPDATE u SET a = 1", "index"),
        ("DELETE FROM g", "trigger"),
        ("DELETE FROM w", "WITHOUT ROWID"),
        ("INSERT INTO n VALUES (1)", "AUTOINCREMENT"),
        (
            "CREATE TABLE c(a INTEGER PRIMARY KEY AUTOINCREMENT)",
            "AUTOINCREMENT",
        ),
        (
            "CREATE TABLE c(a INTEGER, PRIMARY KEY (a AUTOINCREMENT))",
            "AUTOINCREMENT",
        ),
        ("CREATE TABLE c(a UNIQUE)", "UNIQUE"),
        ("CREATE TABLE c(a, UNIQUE (a))", "UNIQUE"),
        ("CREATE TABLE c(a INT PRIMARY KEY)", "PRIMARY KEY"),
        ("CREATE TABLE c(a INTEGER PRIMARY KEY DESC)", "PRIMARY KEY"),
        ("CREATE TABLE c(a, b, PRIMARY KEY (a, b))", "PRIMARY KEY"),
        (
            "CREATE TABLE c(a PRIMARY KEY) WITHOUT ROWID",
            "WITHOUT ROWID",
        ),
        ("CREATE INDEX c ON t(a)", "indexes"),
        ("DROP INDEX x", "indexes"),
        ("DROP TABLE t", "DROP TABLE"),
        ("BEGIN", "transactions"),
        ("COMMIT", "transactions"),
        ("ROLLBACK", "transactions"),
    ] {
        let error = ours.execute(sql).expect_err(sql);
        assert!(matches!(error, Error::Unsupported(_)), "{sql}: {error}");
        assert!(error.to_string().contains(what), "{sql}: {error}");
    }
    let error = ours.execute("DELETE FROM v").unwrap_err();
    assert_eq!(error.to_string(), "cannot modify v because it is a view");
    // `query` cannot change anything, but it can show the program.
    let error = ours.query("DELETE FROM t").unwrap_err();
    assert!(error.to_string().contains("execute"), "{error}");
    assert_eq!(run(&ours, "EXPLAIN DELETE FROM t").unwrap().len(), 11);
    assert_eq!(ours.execute("EXPLAIN DELETE FROM t; SELECT 1").unwrap(), 0);
    assert!(db.read() == before);
}

#[test]
fn a_file_without_the_permission_to_write_can_be_read() {
    let db = TempDb::create(
        "change_read_only",
        "CREATE TABLE t(a); INSERT INTO t VALUES (1)",
    );
    let set_read_only = |read_only| {
        let mut permissions = fs::metadata(db.path()).unwrap().permissions();
        permissions.set_readonly(read_only);
        fs::set_permissions(db.path(), permissions).unwrap();
    };
    set_read_only(true);
    let mut ours = Database::open(db.path()).unwrap();
    assert_eq!(our_count(&ours), 1);
    // The error comes before the work, even if there is missing to change.
    let error = ours.execute("DELETE FROM t WHERE 0").unwrap_err();
    set_read_only(false);
    assert!(error.to_string().contains("permission"), "{error}");
}

/// SQLite keeps the list of tables in memory. The schema cookie tells it to read the list again.
#[test]
fn an_open_connection_sees_our_changes() {
    let db = TempDb::create("change_turns", "CREATE TABLE a(x)");
    let conn = db.connect();
    let mut ours = Database::open(db.path()).unwrap();
    assert_eq!(sqlite_run(&conn, "SELECT * FROM a").unwrap().len(), 0);
    ours.execute("CREATE TABLE b(y); INSERT INTO b VALUES (5); INSERT INTO a VALUES (6)")
        .unwrap();
    assert_eq!(sqlite_run(&conn, "SELECT y, x FROM b, a").unwrap().len(), 1);
    conn.execute_batch("INSERT INTO b VALUES (7)").unwrap();
    let ours = Database::open(db.path()).unwrap();
    assert_eq!(our_count_of(&ours, "b"), 2);
}

/// Step 8 fixes this. Until then, the test shows that the danger is real.
#[test]
fn a_crash_during_a_commit_can_damage_the_file() {
    let theirs = TempDb::with_page_size("change_crash", 512);
    let start = TestFile::with_bytes(theirs.read());
    open(&start)
        .execute("CREATE TABLE t(a); INSERT INTO t VALUES (hex('some text for the first row'))")
        .unwrap();
    for _ in 0..5 {
        let sql = "INSERT INTO t SELECT a || rowid FROM t";
        open(&start).execute(sql).unwrap();
    }
    let sql = "INSERT INTO t SELECT a FROM t";
    let mut damaged = 0;
    let mut writes = 0;
    loop {
        let file = TestFile::with_bytes(start.bytes());
        file.fail_after(Some(writes));
        // Dropping the database without another write is what a crash does.
        if open(&file).execute(sql).is_ok() {
            break;
        }
        theirs.write(&file.bytes());
        let conn = theirs.connect();
        let check = sqlite_run(&conn, "PRAGMA integrity_check");
        damaged += usize::from(check.ok() != Some(vec![vec![Value::Text("ok".to_owned())]]));
        writes += 1;
    }
    assert!(damaged > 3, "{damaged} of {writes}");
}

/// After a failed commit, nobody knows what the file has. A change with the old page count could
/// use a page twice, and damage a file that is still good.
#[test]
fn a_database_stops_working_after_a_failed_commit() {
    let theirs = TempDb::with_page_size("change_failed_commit", 512);
    let file = TestFile::with_bytes(theirs.read());
    let mut ours = open(&file);
    ours.execute("CREATE TABLE t(a); INSERT INTO t VALUES (hex('some text for the first row'))")
        .unwrap();
    for _ in 0..5 {
        ours.execute("INSERT INTO t SELECT a FROM t").unwrap();
    }
    let start = file.bytes();
    let writes_before = file.log().len();
    ours.execute("INSERT INTO t SELECT a FROM t").unwrap();
    let writes = file.log().len() - writes_before;

    for changes_that_work in 0..writes {
        let file = TestFile::with_bytes(start.clone());
        let mut ours = open(&file);
        file.fail_after(Some(changes_that_work));
        let error = ours.execute("INSERT INTO t SELECT a FROM t").unwrap_err();
        assert!(matches!(error, Error::Io(_)), "{error}");
        file.fail_after(None);

        let after_error = file.bytes();
        for sql in ["CREATE TABLE u(x)", "DELETE FROM t", "SELECT 1 FROM t"] {
            let error = ours.execute(sql).unwrap_err().to_string();
            assert!(error.contains("must be opened again"), "{sql}: {error}");
        }
        assert!(file.bytes() == after_error);
        if changes_that_work + 1 == writes {
            // Only the last step failed, which waits for the disk. All pages are there.
            theirs.write(&file.bytes());
            assert_healthy(&theirs);
            assert_eq!(our_count(&open(&file)), 64);
        }
    }
}

/// All tables have the same columns, so that every random expression fits to every table.
const DEFINITIONS: [&str; 5] = [
    "(id INTEGER PRIMARY KEY, n INT, r REAL, s TEXT, c TEXT COLLATE NOCASE, e TEXT COLLATE RTRIM,
        x, d NUMERIC, b BLOB, f INT DEFAULT '7', g REAL DEFAULT 2, h TEXT DEFAULT -1.5)",
    "(id INTEGER NOT NULL PRIMARY KEY, n INT NOT NULL, r REAL NOT NULL DEFAULT '2', s TEXT, c TEXT,
        e TEXT NOT NULL DEFAULT (upper('e')), x, d NUMERIC NOT NULL DEFAULT 3, b, f, g, h)",
    "(id, n INT CHECK ((n < 100)), r REAL CHECK ((typeof(r) <> 'integer')), s TEXT, c TEXT,
        e TEXT, x CHECK ((t.x IS NOT 7)), d NUMERIC, b BLOB, f NOT NULL DEFAULT 1, g, h,
        CHECK ((rowid <> 13)))",
    "(id INTEGER, n INTEGER, r REAL, s TEXT, c TEXT, e ANY, x ANY, d ANY, b BLOB, f INT DEFAULT 3,
        g REAL DEFAULT 4, h TEXT NOT NULL DEFAULT 'h', PRIMARY KEY (id)) STRICT",
    "(rowid TEXT, id INTEGER PRIMARY KEY CHECK ((id < 90)), n REAL, r INT, s REAL, c, e REAL,
        x REAL, d REAL NOT NULL, b REAL, f REAL, g REAL, h REAL CHECK ((h > (-1000))))",
];

const COLUMNS: [&str; 12] = ["id", "n", "r", "s", "c", "e", "x", "d", "b", "f", "g", "h"];

/// Most of these are rowids, and some are errors. None is close to the largest rowid, because
/// both engines then choose random numbers.
const ROWIDS: [&str; 16] = [
    "NULL", "NULL", "NULL", "1", "2", "5", "13", "30", "'8'", "9.0", "-4", "-1", "95", "2.5",
    "'a'", "x'31'",
];

const NEW_ROWIDS: [&str; 10] = [
    "id + 1",
    "rowid + 1",
    "rowid - 1",
    "rowid + 7",
    "-rowid",
    "3",
    "rowid",
    "rowid * 1.0",
    "length(s)",
    "rowid % 9",
];

const ACTIONS: [&str; 8] = [
    "",
    "",
    "",
    "OR ABORT ",
    "OR FAIL ",
    "OR IGNORE ",
    "OR REPLACE ",
    "OR ROLLBACK ",
];

struct Script {
    rng: Rng,
    shapes: Vec<&'static str>,
}

impl Script {
    fn pick(&mut self, list: &[&'static str]) -> &'static str {
        list[self.rng.below(list.len())]
    }

    fn expr(&mut self, max_depth: usize) -> String {
        let depth = self.rng.below(max_depth + 1);
        random_expr(&mut self.rng, depth, &self.shapes, &OPERANDS)
    }

    /// A value without columns.
    fn value(&mut self) -> String {
        match self.rng.below(12) {
            0 => format!("'{}'", "long ".repeat(self.rng.below(400))),
            1 => format!("{} || {}", self.pick(&VALUES), self.pick(&VALUES)),
            _ => self.pick(&VALUES).to_owned(),
        }
    }

    /// Some columns in random order. A column can appear twice.
    fn columns(&mut self) -> Vec<&'static str> {
        let count = 1 + self.rng.below(12);
        let mut columns = COLUMNS;
        for i in 0..count {
            let other = i + self.rng.below(12 - i);
            columns.swap(i, other);
        }
        let mut columns = columns[..count].to_vec();
        if self.rng.below(10) == 0 {
            columns.push(self.pick(&COLUMNS));
        }
        columns
    }

    /// Sometimes uses another name for the rowid.
    fn name_of(&mut self, column: &'static str) -> &'static str {
        match column {
            "id" => self.pick(&["id", "id", "_rowid_", "OID"]),
            _ => column,
        }
    }

    fn insert(&mut self) -> String {
        let columns = self.columns();
        let names: Vec<_> = columns.iter().map(|column| self.name_of(column)).collect();
        let names = names.join(", ");
        let action = self.pick(&ACTIONS);
        let start = format!("INSERT {action}INTO t({names})");
        if self.rng.below(4) == 0 {
            let values: Vec<_> = columns
                .iter()
                .map(|column| match *column {
                    "id" => self.pick(&NEW_ROWIDS).to_owned(),
                    _ => self.expr(1),
                })
                .collect();
            return format!(
                "{start} SELECT {} FROM t WHERE {} LIMIT {}",
                values.join(", "),
                self.expr(2),
                self.rng.below(8)
            );
        }
        let rows: Vec<_> = (0..=self.rng.below(4))
            .map(|_| {
                let values: Vec<_> = columns
                    .iter()
                    .map(|column| match *column {
                        "id" => self.pick(&ROWIDS).to_owned(),
                        _ => self.value(),
                    })
                    .collect();
                format!("({})", values.join(", "))
            })
            .collect();
        format!("{start} VALUES {}", rows.join(", "))
    }

    fn update(&mut self) -> String {
        let count = 1 + self.rng.below(3);
        let changes: Vec<_> = (0..count)
            .map(|_| match self.pick(&COLUMNS) {
                "id" => format!("{} = {}", self.name_of("id"), self.pick(&NEW_ROWIDS)),
                column => format!("{column} = {}", self.expr(2)),
            })
            .collect();
        let action = self.pick(&ACTIONS);
        let changes = changes.join(", ");
        format!("UPDATE {action}t SET {changes} WHERE {}", self.expr(2))
    }

    fn statement(&mut self) -> String {
        match self.rng.below(20) {
            0 => "INSERT INTO t DEFAULT VALUES".to_owned(),
            1..=11 => self.insert(),
            12..=17 => self.update(),
            _ => format!("DELETE FROM t WHERE {}", self.expr(2)),
        }
    }
}

#[test]
fn random_scripts_give_the_same_rows_as_sqlite() {
    let errors = thread::scope(|scope| {
        let threads: Vec<_> = (0..DEFINITIONS.len())
            .map(|i| scope.spawn(move || random_script(i)))
            .collect();
        let results = threads.into_iter().map(|thread| thread.join().unwrap());
        results.collect::<Vec<_>>().concat()
    });
    for message in [
        "CHECK constraint failed",
        "NOT NULL constraint failed",
        "UNIQUE constraint failed: t.id",
        "UNIQUE constraint failed: t.rowid",
        "cannot store",
        "datatype mismatch",
    ] {
        let count = errors.iter().filter(|error| error.contains(message));
        assert!(count.count() > 5, "{message}");
    }
}

/// Returns the messages of the statements that failed.
fn random_script(seed: usize) -> Vec<String> {
    const STATEMENTS: usize = 1_200;
    let mut pair = Pair::with_page_size(&format!("change_random_{seed}"), 512);
    pair.run(&format!("CREATE TABLE t{}", DEFINITIONS[seed]))
        .unwrap();
    let mut script = Script {
        rng: Rng(seed as u64),
        // `abs()` can fail, and the engines do not calculate the same parts of an `AND`.
        shapes: SHAPES
            .into_iter()
            .filter(|shape| !shape.contains("abs"))
            .collect(),
    };
    let mut errors = Vec::new();
    let mut changed_rows = 0;
    for _ in 0..STATEMENTS {
        let sql = script.statement();
        match pair.run(&sql) {
            Ok(count) => changed_rows += count,
            Err(message) => errors.push(message),
        }
        pair.assert_same_rows("t", &sql);
        let count = our_count(&pair.ours);
        if count > 60 {
            pair.run("DELETE FROM t WHERE rowid % 3 <> 0").unwrap();
        }
    }
    assert!(
        errors.len() < STATEMENTS * 3 / 4,
        "{seed}: {}",
        errors.len()
    );
    assert!(changed_rows > STATEMENTS as u64 / 2, "{changed_rows}");
    pair.finish(&["t"]);
    errors
}

fn our_count(db: &Database) -> usize {
    our_count_of(db, "t")
}

fn our_count_of(db: &Database, table: &str) -> usize {
    let sql = format!("SELECT 1 FROM {table}");
    run(db, &sql).unwrap().len()
}
