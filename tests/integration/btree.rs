use std::collections::BTreeMap;

use literust::{Database, Value};
use rusqlite::params_from_iter;

use crate::support::{Rng, Row, TempDb, our_rows, pragma, random_value, sqlite_rows, to_sqlite};

/// Fills `t(a, b)` through SQLite. The columns have no type, so values stay as they are.
fn fill(db: &TempDb, rows: &[Row]) {
    let mut conn = db.connect();
    let tx = conn.transaction().unwrap();
    tx.execute_batch("CREATE TABLE t(a, b)").unwrap();
    {
        let mut insert = tx
            .prepare("INSERT OR REPLACE INTO t(rowid, a, b) VALUES (?, ?, ?)")
            .unwrap();
        for (rowid, values) in rows {
            let rowid = Value::Integer(*rowid);
            let params = std::iter::once(&rowid).chain(values).map(to_sqlite);
            insert.execute(params_from_iter(params)).unwrap();
        }
    }
    tx.commit().unwrap();
}

fn levels(db: &TempDb) -> usize {
    let db = Database::open(db.path()).unwrap();
    let mut table = db.table("t").unwrap();
    table.first().unwrap();
    table.path().count()
}

/// Bytes that differ from their neighbours, so that a part in the wrong place is noticed.
fn pattern(len: usize) -> Vec<u8> {
    (0..=250).cycle().take(len).collect()
}

#[test]
fn scans_match_sqlite() {
    for (page_size, min_levels) in [(512, 3), (1024, 3), (4096, 2), (65_536, 2)] {
        let mut rng = Rng(11);
        let db = TempDb::with_page_size(&format!("scan_{page_size}"), page_size);
        // Random rowids split pages everywhere, and not only at the end of the table.
        let rows: Vec<Row> = (0..6000)
            .map(|_| {
                let rowid = rng.next().cast_signed() >> 45;
                let large = Value::Blob(pattern(rng.below(3000)));
                let b = if rng.below(50) == 0 {
                    large
                } else {
                    random_value(&mut rng)
                };
                (rowid, vec![random_value(&mut rng), b])
            })
            .collect();
        fill(&db, &rows);
        let conn = db.connect();
        conn.execute_batch("DELETE FROM t WHERE rowid % 3 = 0")
            .unwrap();

        let expected = sqlite_rows(&conn, "SELECT rowid, a, b FROM t ORDER BY rowid", []);
        assert!(expected.len() > 3000);
        assert!(
            our_rows(&db, "t").unwrap() == expected,
            "page size {page_size}"
        );
        assert!(
            levels(&db) >= min_levels,
            "page size {page_size}: {}",
            levels(&db)
        );
    }
}

/// The rule for how many bytes stay on the leaf has three cases. These sizes reach
/// each of them, with zero to several overflow pages.
#[test]
fn records_of_every_size_match_sqlite() {
    let every_size: Vec<usize> = (0..2100).collect();
    // Around the limits for a page of 4096 bytes: 4061 is the most that a leaf keeps,
    // 489 is the least, and an overflow page holds 4092.
    let near_limits: Vec<usize> = (0..4)
        .flat_map(|pages| [489, 4061].map(|limit| limit + pages * 4092))
        .flat_map(|limit| limit - 12..limit + 12)
        .collect();

    for (page_size, reserved, sizes) in [
        (512, 0, &every_size),
        (512, 32, &every_size),
        (4096, 0, &near_limits),
    ] {
        let name = format!("sizes_{page_size}_{reserved}");
        let db = TempDb::with_reserved_space(&name, page_size, reserved);
        let rows: Vec<Row> = (1..)
            .zip(sizes)
            .map(|(rowid, &size)| (rowid, vec![Value::Blob(pattern(size)), Value::Integer(7)]))
            .collect();
        fill(&db, &rows);
        assert_eq!(pragma::<String>(&db.connect(), "integrity_check"), "ok");
        assert!(our_rows(&db, "t").unwrap() == rows, "{name}");
    }
}

#[test]
fn seek_finds_every_row_or_the_next_one() {
    let db = TempDb::with_page_size("seek", 512);
    let rows: Vec<Row> = (0..2000)
        .map(|i| (i * 3, vec![Value::Integer(i), Value::Blob(pattern(30))]))
        .chain([i64::MIN, i64::MAX].map(|rowid| (rowid, vec![Value::Null, Value::Null])))
        .collect();
    fill(&db, &rows);
    // Some leaves now end before the rowid that their parent has for them.
    let conn = db.connect();
    conn.execute_batch("DELETE FROM t WHERE rowid % 7 < 3 OR rowid BETWEEN 3000 AND 3300")
        .unwrap();
    let model: BTreeMap<i64, Vec<Value>> = sqlite_rows(&conn, "SELECT rowid, a, b FROM t", [])
        .into_iter()
        .collect();
    assert!(levels(&db) >= 3);

    let database = Database::open(db.path()).unwrap();
    let mut cursor = database.table("t").unwrap();
    for target in (-5..6005).chain([i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX]) {
        let mut expected = model.range(target..).map(|(rowid, _)| *rowid);
        assert_eq!(
            cursor.seek(target).unwrap(),
            model.contains_key(&target),
            "{target}"
        );
        assert_eq!(cursor.rowid(), expected.next(), "seek {target}");
        cursor.advance().unwrap();
        assert_eq!(
            cursor.rowid(),
            expected.next(),
            "the row after seek {target}"
        );
    }

    // A cursor in the middle of the table can start again.
    cursor.seek(3301).unwrap();
    cursor.first().unwrap();
    assert_eq!(cursor.rowid(), model.keys().next().copied());
    assert_eq!(cursor.path().count(), levels(&db));
}

#[test]
fn a_cursor_can_be_off_the_rows() {
    let db = TempDb::create(
        "off_rows",
        "CREATE TABLE t(a); CREATE TABLE empty(a); INSERT INTO t VALUES (5)",
    );
    let database = Database::open(db.path()).unwrap();

    let mut empty = database.table("empty").unwrap();
    assert!(!empty.first().unwrap());
    assert!(!empty.seek(1).unwrap());
    assert_eq!((empty.rowid(), empty.record().unwrap()), (None, None));

    let mut table = database.table("t").unwrap();
    assert_eq!((table.rowid(), table.record().unwrap()), (None, None));
    assert!(!table.advance().unwrap(), "a new cursor is not on a row");

    assert!(table.first().unwrap());
    assert_eq!(table.rowid(), Some(1));
    for _ in 0..3 {
        assert!(!table.advance().unwrap(), "there is only one row");
        assert_eq!((table.rowid(), table.record().unwrap()), (None, None));
    }
    assert!(table.first().unwrap(), "the cursor can start again");
}
