use std::collections::BTreeMap;

use literust::btree::{self, TableCursor};
use literust::format::cell::{self, InteriorCell};
use literust::format::header::PageSize;
use literust::format::page::{self, PageHeader, PageKind, PageNo};
use literust::format::{record, varint};
use literust::io::FileName;
use literust::pager::Pager;
use literust::{Error, Value};

use crate::support::{
    Operation, Rng, TempDb, TestDisk, assert_healthy, number, our_rows, pragma, random_value,
    sqlite_rows,
};

type Model = BTreeMap<i64, Vec<Value>>;

/// A database from SQLite with the empty tables `t` and `u`, whose roots are pages 2 and 3.
fn two_tables(name: &str, page_size: u16, reserved: u8) -> TempDb {
    let db = TempDb::with_reserved_space(name, page_size, reserved);
    db.connect()
        .execute_batch("CREATE TABLE t(a, b); CREATE TABLE u(a, b)")
        .unwrap();
    db
}

fn open(file: &TestDisk) -> Pager {
    Pager::new(Box::new(file.clone())).unwrap()
}

fn rows(pager: &Pager, root: PageNo) -> Model {
    let mut cursor = TableCursor::new(pager, root);
    let mut rows = Model::new();
    cursor.first().unwrap();
    while let (Some(rowid), Some(record)) = (cursor.rowid(), cursor.record().unwrap()) {
        rows.insert(rowid, record::decode(&record).unwrap());
        cursor.advance().unwrap();
    }
    rows
}

fn insert(pager: &mut Pager, root: PageNo, rowid: i64, values: &[Value]) -> bool {
    btree::insert(pager, root, rowid, &record::encode(values)).unwrap()
}

/// Stores the file and lets SQLite check its structure and its rows.
fn assert_sqlite_agrees(db: &TempDb, file: &TestDisk, models: &[(&str, &Model)], context: &str) {
    db.write(&file.saved_bytes());
    let conn = db.connect();
    let result: String = pragma(&conn, "integrity_check");
    assert_eq!(result, "ok", "{context}");
    for (table, model) in models {
        let sql = format!("SELECT rowid, a, b FROM {table} ORDER BY rowid");
        let rows: Model = sqlite_rows(&conn, &sql, []).into_iter().collect();
        assert!(rows == **model, "table {table} differs, {context}");
    }
}

fn random_row(rng: &mut Rng, page_size: usize) -> Vec<Value> {
    let large = match rng.below(30) {
        0 => rng.below(4 * page_size),     // often needs overflow pages
        1..=4 => rng.below(page_size / 3), // only a few of them fit on a page
        _ => return vec![random_value(rng), random_value(rng)],
    };
    let byte = rng.next().to_le_bytes()[0];
    vec![random_value(rng), Value::Blob(vec![byte; large])]
}

/// Grows and shrinks two tables with random changes, and compares them with `BTreeMap`s.
fn random_changes(seed: u64, page_size: u16, reserved: u8, changes: usize) {
    let name = format!("random_changes_{page_size}_{reserved}_{seed}");
    let context = format!("seed {seed}, page size {page_size}, reserved {reserved}");
    let db = two_tables(&name, page_size, reserved);
    let file = TestDisk::with_database(db.read());
    let mut rng = Rng(seed);
    let mut pager = open(&file);
    pager.set_cache_pages(rng.below(20));
    let mut models = [Model::new(), Model::new()];

    // The chance of an insert in percent. The tables grow, shrink, grow again, and end.
    for insert_percent in [90, 50, 20, 70, 5] {
        for _ in 0..changes / 5 {
            let table = rng.below(2);
            let (root, model) = ([number(2), number(3)][table], &mut models[table]);
            let any_rowid = match rng.below(50) {
                0 => rng.next().cast_signed(),
                _ => i64::try_from(rng.below(changes)).unwrap() - 100,
            };
            let near = model.range(any_rowid..).next().map(|(&rowid, _)| rowid);
            if rng.below(100) < insert_percent {
                let rowid = near.filter(|_| rng.below(4) == 0).unwrap_or(any_rowid);
                let row = random_row(&mut rng, page_size.into());
                let replaced = insert(&mut pager, root, rowid, &row);
                assert_eq!(replaced, model.insert(rowid, row).is_some(), "{context}");
            } else {
                let rowid = near.filter(|_| rng.below(20) > 0).unwrap_or(any_rowid);
                let deleted = btree::delete(&mut pager, root, rowid).unwrap();
                assert_eq!(deleted, model.remove(&rowid).is_some(), "{context}");
            }
        }
        assert!(rows(&pager, number(2)) == models[0], "{context}");
        pager.commit().unwrap();
        let tables = [("t", &models[0]), ("u", &models[1])];
        assert_sqlite_agrees(&db, &file, &tables, &context);
        if rng.below(2) == 0 {
            drop(pager);
            pager = open(&file);
        }
    }

    // An empty table has only its root, and all other pages are free again.
    for (root, model) in [number(2), number(3)].into_iter().zip(&mut models) {
        while let Some((rowid, _)) = model.pop_first() {
            assert!(btree::delete(&mut pager, root, rowid).unwrap(), "{context}");
        }
    }
    pager.commit().unwrap();
    let tables = [("t", &models[0]), ("u", &models[1])];
    assert_sqlite_agrees(&db, &file, &tables, &context);
    let free = u64::from(pager.header().freelist_count);
    assert_eq!(pager.page_count() - free, 3, "{context}");
}

#[test]
fn random_changes_match_a_btree_map_small_pages() {
    for seed in 1..=6 {
        random_changes(seed, 512, 0, 6000);
    }
}

#[test]
fn random_changes_match_a_btree_map_reserved_space() {
    for seed in 11..=14 {
        random_changes(seed, 512, 32, 5000); // the smallest usable size, 480 bytes
        random_changes(seed, 1024, 7, 5000);
    }
}

#[test]
fn random_changes_match_a_btree_map_large_pages() {
    for seed in 21..=22 {
        random_changes(seed, 4096, 0, 8000);
        random_changes(seed, 32_768, 0, 4000);
    }
}

/// Page 1 has 100 bytes less than other pages, and here it is the root of a large tree.
#[test]
fn a_database_can_be_built_from_nothing() {
    for (page_size, tables) in [(512, 150), (4096, 300), (65_536, 1500)] {
        let db = TempDb::new(&format!("from_nothing_{page_size}"));
        let file = TestDisk::default();
        let size = PageSize::new(page_size).unwrap();
        let mut pager = Pager::create(Box::new(file.clone()), size).unwrap();
        let text = |text: &str| Value::Text(text.to_owned());
        let mut roots = Vec::new();
        for i in 1..=tables {
            let root = btree::create(&mut pager).unwrap();
            roots.push(root);
            for rowid in 0..i % 40 {
                insert(&mut pager, root, rowid, &[Value::Integer(i), Value::Null]);
            }
            let name = format!("table_{i}");
            // Some of the statements are too long for page 1, but not for another page.
            let comment = "-".repeat(usize::try_from(i * 7 % 460).unwrap());
            let sql = format!("CREATE TABLE {name}(a, b --{comment}\n)");
            let root = Value::Integer(root.get().into());
            let row = [text("table"), text(&name), text(&name), root, text(&sql)];
            insert(&mut pager, PageNo::FIRST, i, &row);
        }
        pager.commit().unwrap();
        db.write(&file.saved_bytes());
        assert_healthy(&db);
        for (i, root) in (1..=tables).zip(roots) {
            let count = rows(&pager, root).len();
            assert_eq!(i64::try_from(count).unwrap(), i % 40);
        }
        let last = our_rows(&db, &format!("table_{tables}")).unwrap();
        assert_eq!(i64::try_from(last.len()).unwrap(), tables % 40);
        let sql = "SELECT rowid, name FROM sqlite_schema";
        let schema = sqlite_rows(&db.connect(), sql, []);
        assert_eq!(i64::try_from(schema.len()).unwrap(), tables);

        // The tree on page 1 shrinks to one page again.
        for i in 2..=tables {
            assert!(btree::delete(&mut pager, PageNo::FIRST, i).unwrap());
        }
        let mut cursor = TableCursor::new(&pager, PageNo::FIRST);
        assert!(cursor.first().unwrap());
        assert_eq!(cursor.path().count(), 1);
    }
}

/// One row that is too long for page 1 needs a root without keys and with one child.
#[test]
fn page_1_can_have_a_single_child() {
    let db = TempDb::with_page_size("single_child", 512);
    let file = TestDisk::with_database(db.read());
    let mut pager = open(&file);
    let schema_row = |sql_len: usize| {
        let mut sql = "CREATE VIEW v AS SELECT 1 --".to_owned();
        sql.extend(std::iter::repeat_n('-', sql_len - sql.len()));
        let text = |text: &str| Value::Text(text.to_owned());
        [
            text("view"),
            text("v"),
            text("v"),
            Value::Integer(0),
            text(&sql),
        ]
    };
    let levels = |pager: &Pager| {
        let mut cursor = TableCursor::new(pager, PageNo::FIRST);
        assert!(cursor.first().unwrap());
        cursor.path().count()
    };
    for (sql_len, expected_levels) in [(440, 2), (445, 2), (100, 1), (440, 2)] {
        insert(&mut pager, PageNo::FIRST, 1, &schema_row(sql_len));
        assert_eq!(levels(&pager), expected_levels, "{sql_len} bytes");
        pager.commit().unwrap();
        db.write(&file.saved_bytes());
        assert_healthy(&db);
    }
    assert!(btree::delete(&mut pager, PageNo::FIRST, 1).unwrap());
    pager.commit().unwrap();
    assert_eq!(pager.header().freelist_count, 1);
    db.write(&file.saved_bytes());
    assert_healthy(&db);
}

/// Returns the number of pages after inserts in this order, with liteRust and with SQLite.
fn page_counts(name: &str, rowids: &[i64]) -> (u64, u64) {
    let row = [
        Value::Null,
        Value::Text("a line of forty bytes, more or less..".into()),
    ];
    let ours = two_tables(&format!("{name}_ours"), 1024, 0);
    let file = TestDisk::with_database(ours.read());
    let mut pager = open(&file);
    for &rowid in rowids {
        insert(&mut pager, number(2), rowid, &row);
    }
    pager.commit().unwrap();
    ours.write(&file.saved_bytes());
    assert_healthy(&ours);

    let theirs = two_tables(&format!("{name}_theirs"), 1024, 0);
    let mut conn = theirs.connect();
    let tx = conn.transaction().unwrap();
    for &rowid in rowids {
        let sql = "INSERT INTO t(rowid, b) VALUES (?, 'a line of forty bytes, more or less..')";
        tx.prepare_cached(sql).unwrap().execute([rowid]).unwrap();
    }
    tx.commit().unwrap();
    (
        pager.page_count(),
        pragma::<u32>(&conn, "page_count").into(),
    )
}

#[test]
fn trees_are_about_as_compact_as_in_sqlite() {
    let ascending: Vec<i64> = (0..10_000).collect();
    let descending: Vec<i64> = ascending.iter().rev().copied().collect();
    let mut random = ascending.clone();
    let mut rng = Rng(5);
    for i in (1..random.len()).rev() {
        random.swap(i, rng.below(i + 1));
    }
    for (name, rowids) in [("asc", ascending), ("desc", descending), ("random", random)] {
        let (ours, theirs) = page_counts(name, &rowids);
        println!("{name}: {ours} pages, SQLite {theirs}");
        assert!(
            ours * 100 <= theirs * 115,
            "{name}: {ours}, SQLite {theirs}"
        );
    }
}

#[test]
fn one_insert_changes_only_a_few_pages() {
    let db = two_tables("few_pages", 512, 0);
    let file = TestDisk::with_database(db.read());
    let mut pager = open(&file);
    let row = [Value::Integer(5), Value::Text("some text".to_owned())];
    for rowid in 0..5000 {
        insert(&mut pager, number(2), rowid * 2, &row);
    }
    pager.commit().unwrap();
    let mut most = 0;
    for rowid in 2000..2200 {
        let before = file.operations().len();
        insert(&mut pager, number(2), rowid * 2 + 1, &row);
        pager.commit().unwrap();
        let operations = file.operations();
        // A checkpoint also writes into the database.
        let is_frame = |(name, operation): &&(FileName, Operation)| {
            *name == FileName::Log && matches!(operation, Operation::Write { offset: 1.., .. })
        };
        let writes = operations[before..].iter().filter(is_frame).count();
        assert!(writes >= 2, "page 1 and the leaf");
        most = most.max(writes);
    }
    // Page 1, and on each of two levels up to four pages, and the root.
    assert!((4..=10).contains(&most), "{most}");
}

#[test]
fn an_error_undoes_the_whole_transaction() {
    let db = two_tables("undo", 512, 0);
    let file = TestDisk::with_database(db.read());
    let mut pager = open(&file);
    let mut model = Model::new();
    let mut rng = Rng(3);
    for rowid in 0..1500 {
        let row = random_row(&mut rng, 512);
        insert(&mut pager, number(2), rowid * 2, &row);
        model.insert(rowid * 2, row);
    }
    pager.commit().unwrap();
    let before = file.saved_bytes();
    let large = record::encode(&[Value::Null, Value::Blob(vec![1; 420])]);

    let mut failures = 0;
    for rowid in (1..3000).step_by(119) {
        for reads in 0.. {
            let mut pager = open(&file);
            pager.set_cache_pages(0);
            // This change is complete, but it belongs to the same transaction.
            assert!(btree::delete(&mut pager, number(2), 0).unwrap());
            file.fail_after_reads(Some(reads));
            let insert = btree::insert(&mut pager, number(2), rowid, &large);
            let result = insert.and_then(|_| btree::delete(&mut pager, number(2), rowid + 1));
            file.fail_after_reads(None);
            if result.is_ok() {
                break;
            }
            failures += 1;
            assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
            assert!(
                rows(&pager, number(2)) == model,
                "rowid {rowid}, {reads} reads"
            );
            pager.commit().unwrap();
            assert!(file.saved_bytes() == before, "nothing is left to commit");
        }
    }
    assert!(failures > 100, "{failures}");
}

#[test]
fn a_rollback_returns_to_the_last_commit() {
    let file = TestDisk::default();
    let mut pager = Pager::create(Box::new(file.clone()), PageSize::DEFAULT).unwrap();
    // A new database becomes an empty one again.
    let root = btree::create(&mut pager).unwrap();
    insert(&mut pager, root, 1, &[Value::Integer(1)]);
    pager.rollback();
    assert_eq!(pager.page_count(), 1);
    assert_eq!(rows(&pager, PageNo::FIRST), Model::new());

    let root = btree::create(&mut pager).unwrap();
    insert(&mut pager, root, 1, &[Value::Integer(1)]);
    pager.commit().unwrap();
    insert(&mut pager, root, 1, &[Value::Integer(2)]);
    insert(&mut pager, root, 2, &[Value::Blob(vec![1; 10_000])]);
    pager.rollback();
    let expected = Model::from([(1, vec![Value::Integer(1)])]);
    assert_eq!(rows(&pager, root), expected);
    assert_eq!(pager.page_count(), 2);
    pager.commit().unwrap();
    assert_eq!(rows(&open(&file), root), expected);

    // The list of free pages goes back too.
    let large = [Value::Blob(vec![1; 10_000])];
    insert(&mut pager, root, 2, &large);
    btree::delete(&mut pager, root, 2).unwrap();
    pager.commit().unwrap();
    let free = pager.header().freelist_count;
    assert!(free > 0);
    insert(&mut pager, root, 3, &large);
    assert_eq!(pager.header().freelist_count, 0);
    pager.rollback();
    assert_eq!(pager.header().freelist_count, free);
}

/// Each kind of damage must be found by its own check, and not later by accident.
#[test]
fn damaged_trees_are_errors() {
    const LEAF: PageKind = PageKind::TableLeaf;
    let row = |rowid: u8, len: u8| [vec![len, rowid], vec![7; len.into()]].concat();
    let key = |child: u32, rowid| InteriorCell::new(number(child), rowid).to_bytes();
    let interior = |right_child: u32| PageKind::TableInterior {
        right_child: number(right_child),
    };
    // The rest of a record of 1200 bytes needs two overflow pages.
    let with_overflow = |record_len: usize, first: u32| {
        let mut cell = Vec::new();
        varint::write(record_len as u64, &mut cell);
        cell.push(1);
        cell.resize(cell.len() + cell::local_len(record_len, 512), 7);
        cell.extend(first.to_be_bytes());
        cell
    };
    let small = || (3, LEAF, vec![row(1, 5), row(2, 5)]);

    // The root is page 2. Each case deletes row 1.
    let cases = [
        (
            "two pointers lead to the same page",
            vec![(2, interior(3), vec![key(3, 10)]), small()],
        ),
        (
            "two pointers lead to the same page",
            vec![(2, interior(2), vec![key(3, 10)]), small()],
        ),
        (
            "page 1 is below another page",
            vec![(2, interior(1), vec![key(3, 10)]), small()],
        ),
        (
            "the leaves have different depths",
            vec![
                (2, interior(4), vec![key(3, 10)]),
                small(),
                (4, interior(5), vec![key(6, 20)]),
            ],
        ),
        (
            "a page below the root is empty",
            vec![(2, interior(3), vec![]), (3, LEAF, vec![])],
        ),
        (
            "a chain of overflow pages has a loop",
            vec![(2, LEAF, vec![with_overflow(1200, 4)])],
        ),
        (
            "a record is larger than the file",
            vec![(2, LEAF, vec![with_overflow(0x7fff_ffff, 4)])],
        ),
    ];
    let delete_error = |change: &dyn Fn(&mut Pager)| {
        let size = PageSize::new(512).unwrap();
        let mut pager = Pager::create(Box::new(TestDisk::default()), size).unwrap();
        for _ in 2..=8 {
            pager.allocate_page().unwrap();
        }
        // Page 4 is an overflow page that leads to itself.
        pager.change_page(number(4)).unwrap()[..4].copy_from_slice(&4_u32.to_be_bytes());
        change(&mut pager);
        pager.commit().unwrap();
        match btree::delete(&mut pager, number(2), 1) {
            Err(Error::Corrupt(why)) => why,
            result => panic!("{result:?}"),
        }
    };
    for (expected, tree) in cases {
        let result = delete_error(&|pager| {
            for (page, kind, cells) in &tree {
                let page = number(*page);
                page::write(page, pager.change_page(page).unwrap(), *kind, cells);
            }
        });
        assert_eq!(result, expected);
    }

    // Two pointers lead to the same cell, and together the cells are larger than the page.
    let result = delete_error(&|pager| {
        let cells: Vec<_> = (1..=4).map(|rowid| row(rowid, 120)).collect();
        let bytes = pager.change_page(number(2)).unwrap();
        page::write(number(2), bytes, LEAF, &cells);
        bytes[4] = 5;
        bytes.copy_within(14..16, 16);
    });
    assert_eq!(result, "the cells of a page overlap");
    // A cell of 3 bytes counts as 4, but the page ends after the third one.
    let result = delete_error(&|pager| {
        let bytes = pager.change_page(number(2)).unwrap();
        page::write(number(2), bytes, LEAF, &[row(1, 1)]);
    });
    assert_eq!(result, "a cell ends after the end of the page");
}

#[test]
fn a_record_that_sqlite_would_refuse_is_an_error() {
    let mut pager = Pager::create(Box::new(TestDisk::default()), PageSize::DEFAULT).unwrap();
    let root = btree::create(&mut pager).unwrap();
    pager.commit().unwrap();
    insert(&mut pager, root, 1, &[Value::Null]);
    let result = btree::insert(&mut pager, root, 2, &vec![0; 1_000_000_001]);
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    assert_eq!(
        rows(&pager, root),
        Model::new(),
        "the first insert is undone"
    );
}

/// Builds a tree in which every page on the way to the smallest rowid is full.
///
/// Only the first three children of a page are real. That is enough for a balance.
fn full_tree(levels: u32) -> Pager {
    let size = PageSize::new(512).unwrap();
    let mut pager = Pager::create(Box::new(TestDisk::default()), size).unwrap();
    // The root is page 2, and each other level has three pages.
    for _ in 1..=1 + 3 * (levels - 1) {
        pager.allocate_page().unwrap();
    }
    let mut store = |page, kind, cells: &[Vec<u8>]| {
        let page = number(page);
        page::write(page, pager.change_page(page).unwrap(), kind, cells);
    };
    for level in 0..levels {
        let first = if level == 0 { 2 } else { 3 * level };
        let children = first + if level == 0 { 1 } else { 3 };
        for page in first..children {
            if level + 1 == levels {
                let row = |i: u8| {
                    let mut cell = vec![113];
                    varint::write((-900 + i64::from(i)).cast_unsigned(), &mut cell);
                    cell.resize(cell.len() + 113, 7);
                    cell
                };
                let cells: Vec<_> = (0..4).map(row).collect();
                store(page, PageKind::TableLeaf, &cells);
            } else {
                let key = |i: u32| {
                    let child = number(children + i.min(2));
                    InteriorCell::new(child, i64::from(i) - 800).to_bytes()
                };
                let cells: Vec<_> = (0..33).map(key).collect();
                let right_child = number(children + 2);
                store(page, PageKind::TableInterior { right_child }, &cells);
            }
        }
    }
    pager.commit().unwrap();
    pager
}

#[test]
fn a_tree_never_gets_too_deep_to_read() {
    for (levels, can_grow) in [(3, true), (19, true), (20, false)] {
        let mut pager = full_tree(levels);
        let result = btree::insert(&mut pager, number(2), i64::MIN, &[7; 113]);
        if can_grow {
            assert!(!result.unwrap());
        } else {
            assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
        }
        let mut cursor = TableCursor::new(&pager, number(2));
        assert_eq!(cursor.seek(i64::MIN).unwrap(), can_grow, "{levels} levels");
        let expected = levels + u32::from(can_grow);
        assert_eq!(cursor.path().count(), expected as usize);
    }
}

#[test]
fn a_cell_must_fit_into_the_gap() {
    let mut bytes = vec![0; 512];
    page::write(number(2), &mut bytes, PageKind::TableLeaf, &[vec![1; 400]]);
    let before = bytes.clone();
    // The gap has 512 - 8 - 402 = 102 bytes, and 2 of them are for the pointer.
    for (index, len) in [(0, 101), (2, 10)] {
        let result = page::insert_cell(number(2), &mut bytes, index, &vec![1; len]);
        assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
        assert_eq!(bytes, before);
    }
    page::insert_cell(number(2), &mut bytes, 1, &[1; 100]).unwrap();
    let header = PageHeader::parse(number(2), &bytes).unwrap();
    assert_eq!((header.cell_count, header.gap()), (2, 0));
}

/// Changes a damaged file many times. Every result is fine, except a panic or a hang.
#[test]
fn damaged_files_never_cause_a_panic() {
    let db = two_tables("damaged_writes", 512, 0);
    let file = TestDisk::with_database(db.read());
    let mut pager = open(&file);
    let mut rng = Rng(9);
    for rowid in 0..400 {
        let row = random_row(&mut rng, 512);
        insert(&mut pager, number(2), rowid, &row);
    }
    for rowid in (0..400).step_by(3) {
        btree::delete(&mut pager, number(2), rowid).unwrap();
    }
    pager.commit().unwrap();
    let original = file.saved_bytes();

    let mut errors = 0;
    for seed in 0..3000 {
        let mut rng = Rng(seed);
        let mut bytes = original.clone();
        for _ in 0..=rng.below(6) {
            // Most of the interesting bytes are at the start of a page.
            let page = 1 + rng.below(bytes.len() / 512 - 1);
            let area = [16, 512][rng.below(2)];
            let at = page * 512 + rng.below(area);
            bytes[at] = rng.next().to_le_bytes()[0] >> rng.below(8);
        }
        let mut pager = open(&TestDisk::with_database(bytes));
        for _ in 0..40 {
            let rowid = i64::try_from(rng.below(420)).unwrap();
            let record = record::encode(&random_row(&mut rng, 512));
            let result = match rng.below(2) {
                0 => btree::insert(&mut pager, number(2), rowid, &record),
                _ => btree::delete(&mut pager, number(2), rowid),
            };
            errors += usize::from(result.is_err());
        }
    }
    assert!(errors > 1000, "{errors}");
}

#[test]
fn sqlite_and_literust_can_take_turns() {
    let db = two_tables("turns", 1024, 0);
    let mut rng = Rng(17);
    let mut model = Model::new();
    for _ in 0..25 {
        // SQLite leaves free blocks and fragments on the pages that it changes.
        let conn = db.connect();
        conn.execute_batch(
            "DELETE FROM t WHERE rowid % 5 = 1;
             UPDATE t SET a = substr(b, 1, 3) WHERE rowid % 7 = 2;
             INSERT INTO t(b) SELECT zeroblob(rowid % 90) FROM t LIMIT 40",
        )
        .unwrap();
        model.clear();
        model.extend(sqlite_rows(&conn, "SELECT rowid, a, b FROM t", []));
        drop(conn);

        let file = TestDisk::with_database(db.read());
        let mut pager = open(&file);
        for _ in 0..200 {
            let rowid = i64::try_from(rng.below(1200)).unwrap();
            if rng.below(5) < 3 {
                let row = random_row(&mut rng, 1024);
                insert(&mut pager, number(2), rowid, &row);
                model.insert(rowid, row);
            } else {
                let deleted = btree::delete(&mut pager, number(2), rowid).unwrap();
                assert_eq!(deleted, model.remove(&rowid).is_some());
            }
        }
        pager.commit().unwrap();
        assert_sqlite_agrees(&db, &file, &[("t", &model)], "taking turns");
    }
}

/// A scan reads the file from the start to the end if the leaves are in order.
#[test]
fn neighbours_are_sorted_by_page_number() {
    let size = PageSize::new(512).unwrap();
    let mut pager = Pager::create(Box::new(TestDisk::default()), size).unwrap();
    let root = btree::create(&mut pager).unwrap();
    // The free pages come back in the other direction: 8, 7, 6, and so on.
    let free: Vec<PageNo> = (3..=8).map(|_| pager.allocate_page().unwrap()).collect();
    for page in free {
        pager.free_page(page).unwrap();
    }
    for rowid in 0..12 {
        insert(&mut pager, root, rowid, &[Value::Blob(vec![1; 110])]);
    }
    let mut cursor = TableCursor::new(&pager, root);
    let mut leaves = Vec::new();
    cursor.first().unwrap();
    while cursor.rowid().is_some() {
        leaves.push(cursor.path().last().unwrap());
        cursor.advance().unwrap();
    }
    leaves.dedup();
    assert_eq!(leaves.len(), 3);
    assert!(leaves.is_sorted(), "{leaves:?}");
}

/// SQLite never uses less than 4 bytes for a cell, even for a shorter record.
#[test]
fn very_short_records_use_four_bytes() {
    let file = TestDisk::default();
    let mut pager = Pager::create(Box::new(file), PageSize::new(512).unwrap()).unwrap();
    let root = btree::create(&mut pager).unwrap();
    for rowid in 0..100 {
        btree::insert(&mut pager, root, rowid, &[]).unwrap();
        btree::insert(&mut pager, root, rowid, &[1]).unwrap();
    }
    let mut cursor = TableCursor::new(&pager, root);
    cursor.first().unwrap();
    for rowid in 0..100 {
        assert_eq!(cursor.rowid(), Some(rowid));
        assert_eq!(cursor.record().unwrap(), Some(vec![1]));
        cursor.advance().unwrap();
    }
    drop(cursor);

    // The space of a deleted row is free again, and the others still use 4 bytes each.
    let root = btree::create(&mut pager).unwrap();
    for rowid in 0..50 {
        btree::insert(&mut pager, root, rowid, &[1]).unwrap();
    }
    btree::delete(&mut pager, root, 20).unwrap();
    let header = PageHeader::parse(root, &pager.read_page(root).unwrap()).unwrap();
    assert_eq!(header.cell_count, 49);
    assert_eq!(header.content_start, 512 - 49 * 4);
}
