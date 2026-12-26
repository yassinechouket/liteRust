use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use crate::support::{TempDb, assert_healthy};

fn literust(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_literust"))
        .args(args)
        .output()
        .unwrap()
}

/// Starts the shell and gives it this input through a pipe.
fn shell(path: &Path, input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_literust"))
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // If the program ends early, the assertions about its output say more than this error.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    child.wait_with_output().unwrap()
}

fn info(path: &Path) -> Output {
    literust(&["info", path.to_str().unwrap()])
}

fn stdout(output: &Output) -> &str {
    assert!(output.status.success(), "{output:?}");
    str::from_utf8(&output.stdout).unwrap()
}

/// Asserts that the command failed with exit code 1 and mentioned `reason`.
fn assert_error(output: &Output, reason: &str) {
    let stderr = str::from_utf8(&output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.starts_with("error: ") && stderr.contains(reason),
        "{stderr}"
    );
    assert_eq!(str::from_utf8(&output.stdout), Ok(""));
}

fn assert_line(text: &str, name: &str, value: &str) {
    let expected = format!("{name:<16}{value}");
    assert!(
        text.lines().any(|line| line == expected),
        "no line {expected:?} in:\n{text}"
    );
}

#[test]
fn info_describes_a_database() {
    let db = TempDb::create(
        "cli_info",
        "PRAGMA page_size = 1024; PRAGMA user_version = 9; CREATE TABLE t(a); CREATE TABLE u(a)",
    );
    let output = info(db.path());
    let text = stdout(&output);
    assert_line(text, "file size", "3072 bytes");
    assert_line(text, "page size", "1024 bytes");
    assert_line(text, "pages", "3");
    assert_line(text, "journal", "rollback journal");
    assert_line(text, "text encoding", "UTF-8");
    assert_line(text, "user version", "9");
    assert_line(
        text,
        "written by",
        &format!("SQLite {}", rusqlite::version()),
    );
    assert_line(text, "kind", "table leaf");
    assert_line(text, "cells", "2");
    assert!(!text.contains("note:"));
}

#[test]
fn info_and_log_show_the_write_ahead_log() {
    let db = TempDb::new("cli_wal");
    let conn = db.connect();
    conn.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(a)")
        .unwrap();
    // The open connection keeps the table in the log.
    let output = info(db.path());
    assert_line(stdout(&output), "journal", "write-ahead log");
    assert_line(stdout(&output), "log frames", "2");
    assert_line(stdout(&output), "pages", "2");

    // A copy, because SQLite may change its log at any time.
    let copy = TempDb::new("cli_wal_copy");
    copy.write(&db.read());
    let mut log = fs::read(db.wal_path()).unwrap();
    log.extend([0; 5000]);
    fs::write(copy.wal_path(), &log).unwrap();
    let show = || {
        let output = literust(&["log", copy.path().to_str().unwrap()]);
        stdout(&output).to_owned()
    };
    let text = show();
    assert_line(&text, "page size", "4096");
    assert!(text.contains("commit, the database has 2 pages"), "{text}");
    assert!(!text.contains("without a commit"), "{text}");
    assert!(text.contains("damaged, cut, or old: 2"), "{text}");
    fs::write(copy.wal_path(), &log[..32 + 4120]).unwrap();
    assert!(show().contains("without a commit, which do not count: 1"));
    fs::remove_file(copy.wal_path()).unwrap();
    assert_eq!(show(), "the log is empty\n");
}

#[test]
fn info_explains_files_that_it_cannot_read() {
    let db = TempDb::new("cli_bad");
    assert_error(&info(db.path()), ""); // the message comes from the operating system
    let path = db.path().to_str().unwrap();
    assert_error(&literust(&["log", path]), "");
    assert_error(&literust(&["tables", path]), "file does not exist");

    db.write(b"SQLite format 3\0");
    assert_error(&info(db.path()), "shorter than 100 bytes");

    db.write(&[b'x'; 5000]);
    assert_error(&info(db.path()), "file is not a database");

    db.write(b"");
    assert!(stdout(&info(db.path())).contains("empty file"));
    let tables = literust(&["tables", db.path().to_str().unwrap()]);
    assert_error(&tables, "the file is empty");

    // This makes a database with one page.
    db.connect()
        .execute_batch("PRAGMA user_version = 1")
        .unwrap();
    db.write(&db.read()[..2000]);
    assert_error(&info(db.path()), "ends inside a page");
}

#[test]
fn info_notices_missing_pages() {
    let sql =
        "PRAGMA journal_mode = WAL; CREATE TABLE t(a); INSERT INTO t VALUES (zeroblob(100000))";
    let db = TempDb::create("cli_full", sql);
    let conn = db.connect();
    conn.execute_batch("INSERT INTO t VALUES (1)").unwrap();

    let cut = TempDb::new("cli_cut");
    cut.write(&db.read()[..4096]);
    assert_error(&info(cut.path()), "fewer pages than its header says");

    // After a crash, the missing pages can be in the log, so this is not an error.
    fs::copy(db.wal_path(), cut.wal_path()).unwrap();
    assert_line(stdout(&info(cut.path())), "journal", "write-ahead log");
}

fn users() -> &'static str {
    "CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, age INTEGER);
     INSERT INTO users VALUES (1, 'ada', 36), (2, 'linus', 55), (30, 'grace', 85);"
}

#[test]
fn tables_shows_the_size_of_each_tree() {
    let sql = users().to_owned()
        + "CREATE TABLE empty(a);
           CREATE TABLE pairs(a PRIMARY KEY) WITHOUT ROWID;
           CREATE VIEW adults AS SELECT * FROM users;
           CREATE INDEX by_name ON users(name DESC);";
    let db = TempDb::create("cli_tables", &sql);
    let expected = "\
name           root page  levels       rows
sqlite_schema          1       1          5
users                  2       1          3
empty                  3       1          0
pairs          not supported: the table is WITHOUT ROWID
by_name                5       1          3
";
    assert_eq!(
        stdout(&literust(&["tables", db.path().to_str().unwrap()])),
        expected
    );
    // An entry is the name and the rowid.
    let output = literust(&["dump", db.path().to_str().unwrap(), "BY_NAME"]);
    assert_eq!(stdout(&output), "('linus', 2)\n('grace', 30)\n('ada', 1)\n");
}

#[test]
fn dump_prints_stored_values() {
    let db = TempDb::create("cli_dump", users());
    let path = db.path().to_str().unwrap();
    let expected = "1  (NULL, 'ada', 36)\n2  (NULL, 'linus', 55)\n30  (NULL, 'grace', 85)\n";
    assert_eq!(stdout(&literust(&["dump", path, "users"])), expected);
    assert_error(
        &literust(&["dump", path, "nobody"]),
        "no such table: nobody",
    );
}

#[test]
fn dump_shows_only_what_the_record_holds() {
    let sql = "CREATE TABLE t(a, twice AS (a * 2), b);
        INSERT INTO t VALUES (1, 'x');
        ALTER TABLE t ADD COLUMN c DEFAULT 42;
        INSERT INTO t VALUES (2, 'y', 3);";
    let db = TempDb::create("cli_stored", sql);
    let output = literust(&["dump", db.path().to_str().unwrap(), "t"]);
    assert_eq!(stdout(&output), "1  (1, 'x')\n2  (2, 'y', 3)\n");
}

#[test]
fn dump_prints_whole_lines_before_an_error() {
    let sql = "CREATE TABLE t(a); INSERT INTO t VALUES ('good'), (CAST(x'636166e9' AS TEXT))";
    let db = TempDb::create("cli_latin1", sql);
    let output = literust(&["dump", db.path().to_str().unwrap(), "t"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(str::from_utf8(&output.stdout), Ok("1  ('good')\n"));
    let error = "error: not supported: a text is not valid UTF-8\n";
    assert_eq!(str::from_utf8(&output.stderr), Ok(error));
}

#[test]
fn find_shows_the_pages_on_the_way() {
    let db = TempDb::create("cli_find", users());
    let path = db.path().to_str().unwrap();
    let find = |rowid: &str| literust(&["find", path, "users", rowid]);
    assert_eq!(stdout(&find("30")), "pages  2\n30  (NULL, 'grace', 85)\n");
    assert_eq!(stdout(&find("3")), "no row 3, the next one is 30\n");
    assert_eq!(stdout(&find("31")), "no row 31, and no row after it\n");
    assert_error(&find("grace"), "64-bit integer");
}

#[test]
fn create_makes_an_empty_database() {
    let db = TempDb::new("cli_create");
    let path = db.path().to_str().unwrap();
    assert_eq!(
        stdout(&literust(&["create", path])),
        "created a database with 1 page of 4096 bytes\n"
    );
    let expected = "\
name           root page  levels       rows
sqlite_schema          1       1          0
";
    assert_eq!(stdout(&literust(&["tables", path])), expected);

    db.connect().execute_batch("CREATE TABLE t(a)").unwrap();
    let before = db.read();
    let again = literust(&["create", path]);
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(db.read(), before, "an existing file must stay as it is");
}

/// The files are then in the current directory, which has an empty name here.
#[test]
fn a_path_can_be_only_a_file_name() {
    let db = TempDb::new("cli_only_a_name");
    let run = |args: &[&str], input: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_literust"))
            .args(args)
            .current_dir(db.path().parent().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The program can end before it reads its input.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        stdout(&output).to_owned()
    };
    let name = db.path().file_name().unwrap().to_str().unwrap();
    run(&["create", name], "");
    let sql = "CREATE TABLE t(a); INSERT INTO t VALUES (7); SELECT * FROM t;";
    assert_eq!(run(&[name], sql), "7\n");
}

#[test]
fn create_refuses_the_side_files_of_an_older_database() {
    for suffix in ["wal", "journal"] {
        let db = TempDb::new(&format!("cli_create_{suffix}"));
        let side_file = match suffix {
            "wal" => db.wal_path(),
            _ => db.journal_path(),
        };
        fs::write(side_file, "data").unwrap();
        let output = literust(&["create", db.path().to_str().unwrap()]);
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(!db.path().exists(), "no empty file may stay behind");
    }
}

#[test]
fn dump_stops_quietly_when_the_reader_is_gone() {
    let sql = "CREATE TABLE t(a);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50000)
        INSERT INTO t SELECT 'a line of text' FROM n";
    let db = TempDb::create("cli_pipe", sql);
    let mut child = Command::new(env!("CARGO_BIN_EXE_literust"))
        .args(["dump", db.path().to_str().unwrap(), "t"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut start = [0; 21];
    let mut reader = child.stdout.take().unwrap();
    reader.read_exact(&mut start).unwrap();
    assert_eq!(&start, b"1  ('a line of text')");
    drop(reader);

    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(str::from_utf8(&output.stderr), Ok(""));
}

#[test]
fn record_decodes_hex() {
    let row = "column 0  NULL\ncolumn 1  'grace'\ncolumn 2  85\n";
    assert_eq!(
        stdout(&literust(&["record", "04 00 17 01 67 72 61 63 65 55"])),
        row
    );
    assert_eq!(
        stdout(&literust(&["record", "0400", "1701", "677261636555"])),
        row
    );

    assert_error(&literust(&["record", "04 0"]), "pairs of hex digits");
    assert_error(&literust(&["record", "zz"]), "pairs of hex digits");
    assert_error(&literust(&["record", "020a"]), "reserved");
}

#[test]
fn wrong_arguments_show_the_usage() {
    for args in [
        &[][..],
        &["info"],
        &["record"],
        &["fly", "x"],
        &["--help"],
        &["dump", "a"],
        &["find", "a", "b"],
        &["info", "a", "b"],
    ] {
        let output = literust(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stderr.starts_with(b"Usage:"), "{args:?}");
    }
}

#[test]
fn parse_shows_the_statements_with_parentheses() {
    let output = literust(&["parse", "SELECT 1 + 2 * 3; commit"]);
    assert_eq!(stdout(&output), "SELECT (1 + (2 * 3));\nCOMMIT;\n");
}

#[test]
fn parse_marks_the_place_of_a_syntax_error() {
    let output = literust(&["parse", "SELECT a,\n  'é' b c\nFROM t"]);
    assert_error(
        &output,
        "syntax error: expected the end of the statement, but found c\n    'é' b c\n          ^\n",
    );
    let output = literust(&["parse", "SELECT\t1 1"]);
    assert_error(&output, "\n  SELECT\t1 1\n        \t  ^\n");
    let output = literust(&["parse", "SELECT a REGEXP b"]);
    assert_error(&output, "not supported: REGEXP and MATCH");
}

/// The main thread has less stack than the threads of the tests, on Windows only 1 MiB.
#[test]
fn the_deepest_expressions_fit_on_the_stack_of_the_program() {
    for (start, end, most) in [
        ("(", ")", 99),
        ("- ", "", 99),
        ("abs(", ")", 99),
        ("CASE WHEN ", " THEN 1 END", 99),
        ("CAST(", " AS TEXT)", 99),
        // NOT and IN are two levels.
        ("1 NOT IN (", ")", 49),
    ] {
        let sql = |levels| format!("SELECT {}1{}", start.repeat(levels), end.repeat(levels));
        assert!(stdout(&literust(&["parse", &sql(most)])).starts_with("SELECT "));
        assert_error(
            &literust(&["parse", &sql(most + 1)]),
            "more than 100 levels",
        );
        assert_error(&literust(&["parse", &sql(1_000)]), "more than 100 levels");
    }
}

const PEOPLE: &str = "CREATE TABLE people(id INTEGER PRIMARY KEY, name TEXT, height REAL, photo);
    INSERT INTO people VALUES (1, 'Ada', 1.5, NULL), (2, 'Zoë; x', 2, x'00ff'), (3, '', 1e20, 7);
    CREATE INDEX by_name ON people(name);";

#[test]
fn the_shell_runs_every_statement() {
    let db = TempDb::create("cli_shell", PEOPLE);
    let output = shell(
        db.path(),
        "SELECT * FROM people;
SELECT name -- a comment;
    FROM people
    WHERE name = 'Zoë; x'; SELECT 1;;
.headers on
SELECT id AS n, height FROM people LIMIT 1;
.headers off

  SELECT 'last'",
    );
    let expected = "\
1|Ada|1.5|NULL
2|Zoë; x|2.0|x'00ff'
3||1.0e+20|7
Zoë; x
1
n|height
1|1.5
last
";
    assert_eq!(stdout(&output), expected);
    assert_eq!(stdout(&shell(db.path(), "")), "");
    assert_eq!(stdout(&shell(db.path(), " \n;-- nothing\n")), "");

    // A comment does not start a statement, so a command can follow it.
    let input = "\u{feff}.headers off\nSELECT 1; -- one\n/* two\n.quit */\n.tables\nSELECT 2;";
    assert_eq!(stdout(&shell(db.path(), input)), "1\npeople\n2\n");
}

#[test]
fn the_shell_reads_long_input_only_once() {
    let db = TempDb::create("cli_shell_long", PEOPLE);
    // One statement with many semicolons that do not end it, and many statements on one line.
    let list = "'a;b', -- c;\n".repeat(100_000);
    let input = format!("SELECT 1 IN ({list} 1);\n{}", "SELECT 2;".repeat(2_000));
    let output = shell(db.path(), &input);
    assert_eq!(stdout(&output), format!("1\n{}", "2\n".repeat(2_000)));
}

#[test]
fn the_shell_sees_the_changes_of_other_programs() {
    let db = TempDb::create("cli_shell_changes", PEOPLE);
    let mut child = Command::new(env!("CARGO_BIN_EXE_literust"))
        .arg(db.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut ask = |sql: &str| {
        writeln!(input, "{sql}").unwrap();
        lines.next().unwrap().unwrap()
    };
    assert_eq!(ask("SELECT name FROM people WHERE id = 1;"), "Ada");
    let conn = db.connect();
    conn.execute_batch("UPDATE people SET name = 'Eva'; CREATE TABLE new AS SELECT 5 AS a;")
        .unwrap();
    assert_eq!(ask("SELECT name FROM people WHERE id = 1;"), "Eva");
    assert_eq!(ask("SELECT a FROM new;"), "5");
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn the_shell_shows_programs_as_a_table() {
    let db = TempDb::create("cli_explain", PEOPLE);
    let output = shell(db.path(), "EXPLAIN SELECT height FROM people;");
    let expected = "\
addr  opcode         operands
0     OpenRead       cursor 0 = table at page 2
1     Rewind         cursor 0 to the first row, if empty goto 6
2     Column         r0 = cursor 0 column 2
3     RealAffinity   r0 = real(r0)
4     ResultRow      r0
5     Next           cursor 0 to the next row, if found goto 2
6     Halt
";
    assert_eq!(stdout(&output), expected);
}

#[test]
fn the_shell_shows_plans_and_page_reads() {
    let db = TempDb::create("cli_plans", PEOPLE);
    let input = "\
EXPLAIN QUERY PLAN SELECT photo FROM people WHERE name = 'Ada';
.stats on
SELECT id FROM people WHERE name = 'Ada';
CREATE TABLE new(a);
.stats off
SELECT 1;";
    // One page has the schema, and the other one has the index.
    let expected = "\
QUERY PLAN
`--SEARCH people USING INDEX by_name (name=?)
1
pages: 2 used, 2 read from the files
pages: ";
    let output = shell(db.path(), input);
    let text = stdout(&output);
    assert!(text.starts_with(expected), "{text}");
    assert!(text.ends_with(" read from the files\n1\n"), "{text}");
}

#[test]
fn the_shell_changes_the_file() {
    let db = TempDb::new("cli_shell_writes");
    let path = db.path().to_str().unwrap();
    literust(&["create", path]);
    let input = "\
CREATE TABLE pets(name TEXT NOT NULL, age INT);
INSERT INTO pets VALUES ('Rex', 3), ('Tom', '5');
UPDATE pets SET age = age + 1; SELECT * FROM pets;
DELETE FROM pets WHERE name = 'Rex';
INSERT INTO pets VALUES (NULL, 1);
SELECT * FROM pets;";
    let output = shell(db.path(), input);
    let rows = "Rex|4\nTom|6\nTom|6\n";
    assert_eq!(str::from_utf8(&output.stdout), Ok(rows));
    let errors = "error: NOT NULL constraint failed: pets.name\nerror: 1 statement failed\n";
    assert_eq!(str::from_utf8(&output.stderr), Ok(errors));

    assert_healthy(&db);
    let sql = "SELECT name || age FROM pets";
    let text: String = db.connect().query_row(sql, [], |row| row.get(0)).unwrap();
    assert_eq!(text, "Tom6");
}

#[test]
fn the_shell_goes_on_after_an_error() {
    let db = TempDb::create("cli_shell_errors", PEOPLE);
    let input = "SELECT 1;\nSELECT nope FROM people; SELECT\n  2 3;\n.nope\nSELECT 4;";
    let output = shell(db.path(), input);
    assert_eq!(str::from_utf8(&output.stdout), Ok("1\n4\n"));
    let errors = "\
error: no such column: nope
error: syntax error: expected the end of the statement, but found 3
    2 3;
      ^
error: unknown command .nope, write .help for a list
error: 3 statements failed
";
    assert_eq!(str::from_utf8(&output.stderr), Ok(errors));
    assert_eq!(output.status.code(), Some(1));

    // The rows before an error are still there.
    let input = "SELECT abs(-9223372036854775807 + 1 - id) FROM people WHERE id > 0;";
    let output = shell(db.path(), input);
    let rows = "9223372036854775807\n";
    assert_eq!(str::from_utf8(&output.stdout), Ok(rows));
    let errors = "error: integer overflow\nerror: 1 statement failed\n";
    assert_eq!(str::from_utf8(&output.stderr), Ok(errors));
}

#[test]
fn the_shell_has_commands_of_its_own() {
    let db = TempDb::create("cli_shell_commands", PEOPLE);
    let output = shell(db.path(), ".tables\n.schema\n.quit\nSELECT 1;");
    let text = stdout(&output);
    assert!(
        text.starts_with("people\nCREATE TABLE people(id INTEGER"),
        "{text}"
    );
    assert!(
        text.ends_with("CREATE INDEX by_name ON people(name);\n"),
        "{text}"
    );
    let output = shell(db.path(), ".help\n");
    assert!(stdout(&output).contains(".headers on|off"));

    let missing = db.path().with_extension("missing");
    assert!(!shell(&missing, "SELECT 1;").status.success());
    assert!(!missing.exists());
}

/// The compiler and the machine must fit on the stack too, and not only the parser.
#[test]
fn the_deepest_queries_fit_on_the_stack_of_the_program() {
    let db = TempDb::create("cli_shell_stack", PEOPLE);
    let shapes = [
        ("NOT ", "", 98),
        ("abs(", ")", 98),
        ("CASE WHEN 1 THEN ", " ELSE 2 END", 98),
        ("CASE ", " WHEN 1 THEN 1 END", 98),
        ("iif(", ", 1, 2)", 98),
        ("coalesce(NULL, ", ")", 98),
        ("CAST(", " AS TEXT)", 98),
        ("1 IN (2, ", ")", 98),
        ("1 = (", ")", 49),
        ("1 AND (", ")", 49),
        ("1 LIKE (", ")", 49),
        ("1 BETWEEN 1 AND (", ")", 49),
    ];
    let queries = shapes.map(|(start, end, levels)| {
        let expr = format!("{}id{}", start.repeat(levels), end.repeat(levels));
        format!("SELECT {expr} IS NULL FROM people WHERE {expr} OR 1 LIMIT 1;\n")
    });
    let output = shell(db.path(), &queries.concat());
    assert_eq!(stdout(&output).lines().count(), shapes.len());
}
