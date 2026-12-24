use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use crate::support::TempDb;

fn literust(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_literust"))
        .args(args)
        .output()
        .unwrap()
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
fn info_warns_when_the_log_has_newer_changes() {
    let db = TempDb::new("cli_wal");
    let conn = db.connect();
    conn.execute_batch("PRAGMA journal_mode = WAL; CREATE TABLE t(a)")
        .unwrap();
    // The open connection keeps the table in the log.
    let output = info(db.path());
    assert_line(stdout(&output), "journal", "write-ahead log");
    assert!(stdout(&output).contains("note: the -wal file"));
}

#[test]
fn info_explains_files_that_it_cannot_read() {
    let db = TempDb::new("cli_bad");
    assert_error(&info(db.path()), ""); // the message comes from the operating system

    db.write(b"SQLite format 3\0");
    assert_error(&info(db.path()), "shorter than 100 bytes");

    db.write(&[b'x'; 5000]);
    assert_error(&info(db.path()), "file is not a database");

    db.write(b"");
    assert!(stdout(&info(db.path())).contains("empty file"));

    // This makes a database with one page.
    db.connect()
        .execute_batch("PRAGMA user_version = 1")
        .unwrap();
    db.write(&db.read()[..2000]);
    assert_error(&info(db.path()), "ends inside page 1");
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
    assert!(stdout(&info(cut.path())).contains("note: the -wal file"));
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
        &["info", "a", "b"],
    ] {
        let output = literust(args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stderr.starts_with(b"Usage:"), "{args:?}");
    }
}
