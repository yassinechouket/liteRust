use literust::Value;
use literust::format::page::{PageHeader, PageKind, PageNo};
use literust::format::{record, varint};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params_from_iter};

use crate::support::{Rng, TempDb};

fn to_sqlite(value: &Value) -> ValueRef<'_> {
    match value {
        Value::Null => ValueRef::Null,
        Value::Integer(n) => ValueRef::Integer(*n),
        Value::Real(x) => ValueRef::Real(*x),
        Value::Text(text) => ValueRef::Text(text.as_bytes()),
        Value::Blob(bytes) => ValueRef::Blob(bytes),
    }
}

/// A cell of a table leaf: the record length, the rowid, and the record.
struct Cell<'a> {
    bytes: &'a [u8],
    rowid: i64,
    record: &'a [u8],
}

/// Reads the cells of page 2, which must be a table leaf without overflow pages.
fn cells_on_page_2(file: &[u8], page_size: usize) -> Vec<Cell<'_>> {
    let page = &file[page_size..2 * page_size];
    let header = PageHeader::parse(PageNo::new(2).unwrap(), page).unwrap();
    assert_eq!(header.kind, PageKind::TableLeaf);

    let pointers = &page[header.cell_pointers_start..][..2 * usize::from(header.cell_count)];
    let (pointers, _) = pointers.as_chunks::<2>();
    pointers
        .iter()
        .map(|&pointer| {
            let cell = &page[usize::from(u16::from_be_bytes(pointer))..];
            let (record_len, len_size) = varint::read(cell).unwrap();
            let (rowid, rowid_size) = varint::read(&cell[len_size..]).unwrap();
            let start = len_size + rowid_size;
            let end = start + usize::try_from(record_len).unwrap();
            Cell {
                bytes: &cell[..end],
                rowid: rowid.cast_signed(),
                record: &cell[start..end],
            }
        })
        .collect()
}

fn interesting_values() -> Vec<Value> {
    let mut values = vec![Value::Null];
    for bits in [7, 15, 23, 31, 47] {
        let edge = 1i64 << bits;
        values.extend([edge - 1, edge, -edge, -edge - 1].map(Value::Integer));
    }
    values.extend([0, 1, 2, -1, i64::MIN, i64::MAX].map(Value::Integer));
    values.extend(
        [
            0.0,
            -0.0,
            1.5,
            -1e300,
            f64::MIN_POSITIVE,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ]
        .map(Value::Real),
    );
    // At 58 bytes, the serial type no longer fits in a 1-byte varint.
    for len in [0, 1, 57, 58, 200] {
        values.push(Value::Text("x".repeat(len)));
        values.push(Value::Blob(vec![0xab; len]));
    }
    values.push(Value::Text("it's 日本 🦀".into()));
    values
}

fn random_value(rng: &mut Rng) -> Value {
    let len = rng.below(70);
    match rng.below(5) {
        0 => Value::Null,
        // The shift gives small and large integers the same chance.
        1 => Value::Integer(rng.next().cast_signed() >> rng.below(64)),
        2 => match f64::from_bits(rng.next()) {
            x if x.is_nan() => Value::Real(0.5),
            x => Value::Real(x),
        },
        3 => Value::Text(
            (0..len)
                .map(|_| ['a', 'é', '日', '🦀'][rng.below(4)])
                .collect(),
        ),
        _ => Value::Blob((0..len).map(|_| rng.next().to_le_bytes()[0]).collect()),
    }
}

#[test]
fn records_have_the_same_bytes_as_sqlite() {
    const PAGE_SIZE: usize = 65_536;
    let mut rng = Rng(42);
    let rowids = [
        i64::MIN,
        -1,
        0,
        1,
        127,
        128,
        16_383,
        16_384,
        1 << 55,
        1 << 56,
        i64::MAX,
    ];

    let mut rows: Vec<(i64, Vec<Value>)> = Vec::new();
    for (i, value) in (1000..).zip(interesting_values()) {
        rows.push((i, vec![value, Value::Null, Value::Integer(7)]));
    }
    for rowid in rowids {
        rows.push((rowid, vec![Value::Null, Value::Null, Value::Null]));
    }
    for rowid in 2000..2250 {
        rows.push((rowid, (0..3).map(|_| random_value(&mut rng)).collect()));
    }
    rows.sort_by_key(|(rowid, _)| *rowid);

    // Columns without a type keep each value exactly as it was bound.
    let db = TempDb::create(
        "records",
        "PRAGMA page_size = 65536; CREATE TABLE t(a, b, c)",
    );
    let mut conn = db.connect();
    let tx = conn.transaction().unwrap();
    for (rowid, values) in &rows {
        let rowid = Value::Integer(*rowid);
        let params = std::iter::once(&rowid).chain(values).map(to_sqlite);
        tx.execute(
            "INSERT INTO t(rowid, a, b, c) VALUES (?, ?, ?, ?)",
            params_from_iter(params),
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(conn);

    let file = db.read();
    let cells = cells_on_page_2(&file, PAGE_SIZE);
    assert_eq!(cells.len(), rows.len());
    for (cell, (rowid, values)) in cells.iter().zip(&rows) {
        assert_eq!(cell.rowid, *rowid);
        assert_eq!(
            &record::decode(cell.record).unwrap(),
            values,
            "rowid {rowid}"
        );

        let record = record::encode(values);
        let mut bytes = Vec::new();
        varint::write(record.len() as u64, &mut bytes);
        varint::write(rowid.cast_unsigned(), &mut bytes);
        bytes.extend(record);
        assert_eq!(bytes, cell.bytes, "rowid {rowid}: {values:?}");
    }
}

/// The header length counts itself, which is hard to get right near 128 bytes.
#[test]
fn header_length_matches_sqlite_for_wide_tables() {
    for columns in [1, 125, 126, 127, 128, 129, 300] {
        let names: Vec<String> = (0..columns).map(|i| format!("c{i}")).collect();
        let db = TempDb::create(
            &format!("wide_{columns}"),
            &format!(
                "CREATE TABLE t({}); INSERT INTO t DEFAULT VALUES",
                names.join(", ")
            ),
        );
        let file = db.read();
        let record = cells_on_page_2(&file, 4096)[0].record;
        let values = vec![Value::Null; columns];
        assert_eq!(record::decode(record).unwrap(), values, "{columns} columns");
        assert_eq!(record::encode(&values), record, "{columns} columns");
    }
}

/// SQLite saves space by storing 3.0 as the integer 3 when the column type is REAL.
#[test]
fn a_real_column_can_store_an_integer() {
    let db = TempDb::create(
        "real_column",
        "CREATE TABLE t(typed REAL, untyped); INSERT INTO t VALUES (3.0, 3.0)",
    );
    let file = db.read();
    let row = record::decode(cells_on_page_2(&file, 4096)[0].record).unwrap();
    assert_eq!(row, [Value::Integer(3), Value::Real(3.0)]);
}

#[test]
fn value_literals_mean_the_same_in_sqlite() {
    let conn = Connection::open_in_memory().unwrap();
    for value in interesting_values() {
        let sql = format!("SELECT {value}");
        conn.query_row(&sql, [], |row| {
            assert_eq!(row.get_ref(0)?, to_sqlite(&value), "{sql}");
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn damaged_records_never_panic() {
    let mut rng = Rng(7);
    let mut errors = 0;
    for _ in 0..20_000 {
        let values: Vec<Value> = (0..rng.below(6)).map(|_| random_value(&mut rng)).collect();
        let mut bytes = record::encode(&values);
        let at = rng.below(bytes.len());
        bytes[at] = rng.next().to_le_bytes()[0];
        bytes.truncate(rng.below(bytes.len() + 1));
        errors += usize::from(record::decode(&bytes).is_err());
    }
    assert!(errors > 1000, "only {errors} damaged records were rejected");
}
