use std::fmt::Write as _;
use std::fs;
use std::thread;

use literust::format::cell::local_len;
use literust::format::page::{PageHeader, PageKind, PageNo};
use literust::format::varint;
use literust::schema::ObjectKind;
use literust::{Database, Error, Value};

use crate::support::{Rng, TempDb, our_rows, sqlite_rows};

#[test]
fn schema_matches_sqlite() {
    let mut sql = "PRAGMA page_size = 512;
        CREATE TABLE people(id INTEGER PRIMARY KEY, email TEXT UNIQUE, age INT);
        CREATE INDEX by_age ON people(age);
        CREATE VIEW adults AS SELECT * FROM people WHERE age >= 18;
        CREATE TRIGGER no_delete BEFORE DELETE ON people BEGIN SELECT RAISE(ABORT, 'no'); END;
        CREATE TABLE pairs(a, b, PRIMARY KEY(a, b)) WITHOUT ROWID;
        CREATE VIRTUAL TABLE pages USING dbstat(main);"
        .to_owned();
    for i in 0..60 {
        write!(sql, "CREATE TABLE \"table number {i}\"(a, b, c);").unwrap();
    }
    let db = TempDb::create("schema", &sql);

    let ours: Vec<Vec<Value>> = Database::open(db.path())
        .unwrap()
        .schema()
        .unwrap()
        .into_iter()
        .map(|object| {
            let kind = match object.kind {
                ObjectKind::Table => "table",
                ObjectKind::Index => "index",
                ObjectKind::View => "view",
                ObjectKind::Trigger => "trigger",
            };
            vec![
                Value::Text(kind.to_owned()),
                Value::Text(object.name),
                Value::Text(object.table_name),
                Value::Integer(object.root.map_or(0, |root| root.get().into())),
                object.sql.map_or(Value::Null, Value::Text),
            ]
        })
        .collect();
    let sqlite = sqlite_rows(
        &db.connect(),
        "SELECT rowid, type, name, tbl_name, coalesce(rootpage, 0), sql FROM sqlite_schema",
        [],
    );
    let sqlite: Vec<Vec<Value>> = sqlite.into_iter().map(|(_, values)| values).collect();
    assert_eq!(sqlite.len(), 67);
    assert_eq!(ours, sqlite);
}

#[test]
fn table_names_ignore_case() {
    let db = TempDb::create(
        "case",
        "CREATE TABLE People(a); CREATE INDEX by_a ON People(a); INSERT INTO People VALUES (1)",
    );
    for name in ["People", "people", "PEOPLE"] {
        assert_eq!(our_rows(&db, name).unwrap().len(), 1, "{name}");
    }
    assert_eq!(our_rows(&db, "sqlite_schema").unwrap().len(), 2);
    assert_eq!(our_rows(&db, "SQLite_Master").unwrap().len(), 2);

    for name in ["person", "by_a"] {
        match our_rows(&db, name) {
            Err(Error::NoSuchTable(unknown)) => assert_eq!(unknown, name),
            other => panic!("{name}: {other:?}"),
        }
    }
}

#[test]
fn refuses_what_it_cannot_read_correctly() {
    let cases = [
        ("utf16", "PRAGMA encoding = 'UTF-16le'; CREATE TABLE t(a)"),
        ("view", "CREATE VIEW t AS SELECT 1"),
        ("virtual", "CREATE VIRTUAL TABLE t USING dbstat(main)"),
        (
            "without_rowid",
            "CREATE TABLE t(a PRIMARY KEY) WITHOUT ROWID",
        ),
    ];
    for (name, sql) in cases {
        let db = TempDb::create(&format!("refuse_{name}"), sql);
        let result = our_rows(&db, "t");
        assert!(
            matches!(result, Err(Error::Unsupported(_))),
            "{name}: {result:?}"
        );
    }
}

#[test]
fn reads_the_changes_in_the_log() {
    let db = TempDb::create("refuse_wal", "PRAGMA journal_mode = WAL; CREATE TABLE t(a)");
    assert_eq!(our_rows(&db, "t").unwrap().len(), 0);

    let conn = db.connect();
    conn.execute_batch("INSERT INTO t VALUES (1)").unwrap();
    assert_eq!(our_rows(&db, "t").unwrap().len(), 1);

    drop(conn); // SQLite moves the changes into the database and deletes the log.
    assert_eq!(our_rows(&db, "t").unwrap().len(), 1);
}

#[test]
fn refuses_a_database_with_an_unfinished_transaction() {
    let sql = "CREATE TABLE t(a);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 500)
        INSERT INTO t SELECT zeroblob(500) FROM n";
    let db = TempDb::create("hot_source", sql);
    let before = our_rows(&db, "t").unwrap();

    // With a tiny cache, SQLite writes changed pages into the file before the commit.
    let conn = db.connect();
    conn.execute_batch("PRAGMA cache_size = 5; BEGIN; UPDATE t SET a = randomblob(500)")
        .unwrap();
    let crashed = TempDb::new("hot_copy");
    fs::copy(db.path(), crashed.path()).unwrap();
    fs::copy(db.journal_path(), crashed.journal_path()).unwrap();

    let result = our_rows(&crashed, "t");
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");

    // A crash can also happen before all new pages are in the file.
    let short = TempDb::new("hot_short");
    short.write(&crashed.read()[..2 * 4096]);
    fs::copy(db.journal_path(), short.journal_path()).unwrap();
    let result = our_rows(&short, "t");
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");

    // SQLite uses the journal to undo the transaction. Then the database is readable.
    crashed
        .connect()
        .query_row("SELECT count(*) FROM t", [], |_| Ok(()))
        .unwrap();
    assert!(
        our_rows(&crashed, "t").unwrap() == before,
        "the undo is complete"
    );
}

#[test]
fn side_files_without_changes_are_harmless() {
    let sql = "PRAGMA journal_mode = PERSIST; CREATE TABLE t(a); INSERT INTO t VALUES (1)";
    let db = TempDb::create("cleared_journal", sql);
    assert!(fs::metadata(db.journal_path()).unwrap().len() > 0);
    fs::write(db.wal_path(), "").unwrap();
    assert_eq!(our_rows(&db, "t").unwrap().len(), 1);
}

#[test]
fn a_link_does_not_hide_the_log() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    #[cfg(windows)]
    use std::os::windows::fs::symlink_file as symlink;

    let db = TempDb::create(
        "link_target",
        "PRAGMA journal_mode = WAL; CREATE TABLE t(a)",
    );
    let link = TempDb::new("link");
    if let Err(err) = symlink(db.path(), link.path()) {
        // Windows allows this only for administrators and in developer mode.
        eprintln!("skipped, because this system does not allow links: {err}");
        return;
    }
    assert_eq!(our_rows(&link, "t").unwrap().len(), 0);

    let conn = db.connect();
    conn.execute_batch("INSERT INTO t VALUES (1)").unwrap();
    assert_eq!(our_rows(&link, "t").unwrap().len(), 1);

    fs::write(link.wal_path(), "changes").unwrap();
    let result = our_rows(&link, "t");
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
}

#[test]
fn an_unreadable_journal_is_an_error() {
    let db = TempDb::create("unreadable_journal", "CREATE TABLE t(a)");
    // Nobody can read a directory as a file.
    fs::create_dir_all(db.journal_path()).unwrap();
    let result = our_rows(&db, "t");
    fs::remove_dir(db.journal_path()).unwrap();
    assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
}

const PAGE_SIZE: usize = 512;

/// Creates a table with several levels, large records, and an index.
fn table_to_damage(name: &str) -> TempDb {
    let sql = format!(
        "PRAGMA page_size = {PAGE_SIZE};
         CREATE TABLE t(a, b);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
         INSERT INTO t SELECT i, zeroblob(CASE WHEN i % 40 = 0 THEN 2000 ELSE 20 END) FROM n;
         CREATE INDEX i ON t(a);"
    );
    TempDb::create(name, &sql)
}

fn page_start(number: u32) -> usize {
    (number as usize - 1) * PAGE_SIZE
}

fn page_header(file: &[u8], number: u32) -> PageHeader {
    let page = &file[page_start(number)..][..PAGE_SIZE];
    PageHeader::parse(PageNo::new(number).unwrap(), page).unwrap()
}

/// Returns the offset in the file where a cell of a page starts.
fn cell_start(file: &[u8], page: u32, cell: usize) -> usize {
    let at = page_start(page) + page_header(file, page).cell_pointers_start + 2 * cell;
    page_start(page) + usize::from(u16::from_be_bytes([file[at], file[at + 1]]))
}

fn first_overflow_page(db: &TempDb) -> u32 {
    // In a chain of pages from a new file, the first page has the lowest number.
    let sql = "SELECT min(pageno) FROM dbstat WHERE name = 't' AND pagetype = 'overflow'";
    db.connect().query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn damaged_trees_are_errors() {
    let db = table_to_damage("damaged_trees");
    let original = db.read();
    let database = Database::open(db.path()).unwrap();
    let root_of = |name: &str| {
        let schema = database.schema().unwrap();
        schema
            .iter()
            .find(|object| object.name == name)
            .unwrap()
            .root
            .unwrap()
            .get()
    };
    let (table, index) = (root_of("t"), root_of("i"));
    drop(database);

    let PageKind::TableInterior { right_child } = page_header(&original, table).kind else {
        panic!("the table must have an interior page");
    };
    let first_child = cell_start(&original, table, 0);
    let second_child = cell_start(&original, table, 1);
    let leaf = u32::from_be_bytes(original[first_child..][..4].try_into().unwrap());
    let last_page = u32::try_from(original.len() / PAGE_SIZE).unwrap();

    let overflow_page = first_overflow_page(&db);

    let put = |at: usize, bytes: &[u8]| {
        let mut file = original.clone();
        file[at..at + bytes.len()].copy_from_slice(bytes);
        file
    };
    // A good leaf after the end, so that only the page count can tell that it is wrong.
    let mut extra_page = put(first_child, &(last_page + 1).to_be_bytes());
    extra_page.extend_from_slice(&original[page_start(leaf)..][..PAGE_SIZE]);
    let first_cell_pointer = page_start(leaf) + 8;
    let first_two_cells = &original[first_cell_pointer..][..2].repeat(2);
    let content_start = u16::try_from(page_header(&original, leaf).content_start).unwrap();

    // Each check needs a case that breaks only its own rule. Otherwise, nobody notices
    // when the check is missing, because another one also rejects the file.
    let cases = [
        (
            "a child is the root",
            put(first_child, &table.to_be_bytes()),
        ),
        ("a child is page 0", put(first_child, &[0; 4])),
        ("a child is past the end", extra_page),
        (
            "a child is an overflow page",
            put(first_child, &overflow_page.to_be_bytes()),
        ),
        (
            "two children are the same page",
            put(second_child, &leaf.to_be_bytes()),
        ),
        (
            "the last child is the first",
            put(page_start(table) + 8, &leaf.to_be_bytes()),
        ),
        ("a leaf is for an index", put(page_start(leaf), &[0x0a])),
        (
            "a leaf is empty",
            put(page_start(right_child.get()) + 3, &[0; 2]),
        ),
        (
            "two cells are the same",
            put(first_cell_pointer, first_two_cells),
        ),
        (
            "a cell is before the cell area",
            put(page_start(leaf) + 5, &(content_start + 1).to_be_bytes()),
        ),
        (
            "a cell is past the page",
            put(first_cell_pointer, &[0xff, 0xff]),
        ),
        (
            "an overflow chain ends early",
            put(page_start(overflow_page), &[0; 4]),
        ),
        (
            "an overflow page is past the end",
            put(page_start(overflow_page), &[0xff; 4]),
        ),
        (
            "a child is an index page",
            put(first_child, &index.to_be_bytes()),
        ),
    ];
    for (name, file) in cases {
        db.write(&file);
        let result = our_rows(&db, "t").map(|rows| rows.len());
        assert!(
            matches!(result, Err(Error::Corrupt(_))),
            "{name}: {result:?}"
        );
    }
}

/// A search ends after the last row of a leaf, and the next leaf has only smaller rows.
#[test]
fn a_search_never_returns_a_smaller_rowid() {
    let db = table_to_damage("search_order");
    let file = db.read();
    let table = 2;
    let last_rowid = {
        let cell = &file[cell_start(&file, table, 0)..];
        varint::read(&cell[4..]).unwrap().0.cast_signed()
    };
    let sql = format!("DELETE FROM t WHERE a = {last_rowid}");
    db.connect().execute_batch(&sql).unwrap();

    let mut file = db.read();
    let first_child = cell_start(&file, table, 0);
    let second_child = cell_start(&file, table, 1);
    file.copy_within(first_child..first_child + 4, second_child);
    db.write(&file);

    let database = Database::open(db.path()).unwrap();
    let mut cursor = database.table("t").unwrap();
    let result = cursor.seek(last_rowid);
    assert!(
        matches!(result, Err(Error::Corrupt(_))),
        "{result:?}, now at {:?}",
        cursor.rowid()
    );
}

#[test]
fn a_damaged_schema_is_an_error() {
    let mut sql = format!("PRAGMA page_size = {PAGE_SIZE};");
    for i in 0..60 {
        write!(sql, "CREATE TABLE t{i}(a, b, c);").unwrap();
    }
    let db = TempDb::create("damaged_schema", &sql);
    let mut file = db.read();
    // The first leaf stays good, so only a later step of the scan can fail.
    let second_child = cell_start(&file, 1, 1);
    file[second_child..second_child + 4].fill(0);
    db.write(&file);

    let result = Database::open(db.path()).unwrap().schema();
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
}

/// A chain of interior pages, each with one key, above a leaf with one row.
#[test]
fn trees_have_the_same_depth_limit_as_in_sqlite() {
    let sql =
        format!("PRAGMA page_size = {PAGE_SIZE}; CREATE TABLE t(a); INSERT INTO t VALUES (7)");
    let source = TempDb::create("depth_source", &sql);
    let (first_page, leaf) = (&source.read()[..PAGE_SIZE], &source.read()[PAGE_SIZE..]);

    for (levels, fits) in [(1, true), (19, true), (20, true), (21, false)] {
        let mut file = first_page.to_vec();
        file[28..32].copy_from_slice(&(levels + 1_u32).to_be_bytes()); // the page count
        for child in 3..levels + 2 {
            let mut page = vec![0; PAGE_SIZE];
            page[0] = 5; // a table interior page
            page[4] = 1; // with one cell
            let cell = PAGE_SIZE - 5;
            let cell_offset = u16::try_from(cell).unwrap().to_be_bytes();
            page[5..7].copy_from_slice(&cell_offset);
            page[8..12].copy_from_slice(&u32::to_be_bytes(child)); // not used for rowid 1
            page[12..14].copy_from_slice(&cell_offset);
            page[cell..cell + 4].copy_from_slice(&u32::to_be_bytes(child));
            page[cell + 4] = 1; // the key
            file.extend(page);
        }
        file.extend_from_slice(leaf);
        let db = TempDb::new(&format!("depth_{levels}"));
        db.write(&file);

        let query = "SELECT a FROM t WHERE rowid = 1";
        let sqlite = db
            .connect()
            .query_row(query, [], |row| row.get::<_, i64>(0));
        assert_eq!(sqlite.is_ok(), fits, "{levels} levels: {sqlite:?}");

        let database = Database::open(db.path()).unwrap();
        let mut cursor = database.table("t").unwrap();
        let ours = cursor.seek(1);
        assert_eq!(ours.is_ok(), fits, "{levels} levels: {ours:?}");
        if fits {
            assert!(ours.unwrap());
            assert_eq!(cursor.path().count(), levels as usize);
        }
    }
}

/// A record claims to have 266 MB, and its overflow page points to itself.
#[test]
fn a_loop_of_overflow_pages_does_not_fill_the_memory() {
    // This size keeps as much as possible on the leaf, so any other length has room there.
    let sql = format!(
        "PRAGMA page_size = {PAGE_SIZE};
         CREATE TABLE t(a); INSERT INTO t VALUES (zeroblob(2100036))"
    );
    let db = TempDb::create("overflow_loop", &sql);
    let mut file = db.read();
    let overflow_page = first_overflow_page(&db).to_be_bytes();

    let cell = cell_start(&file, 2, 0);
    assert_eq!(file[cell], 0x81, "the length is a varint of 4 bytes");
    file[cell] = 0xff;
    let (length, _) = varint::read(&file[cell..]).unwrap();
    // The place of the page number depends on the length. The rowid uses 1 byte.
    let link = cell + 4 + 1 + local_len(usize::try_from(length).unwrap(), PAGE_SIZE);
    file[link..link + 4].copy_from_slice(&overflow_page);
    let overflow_start = page_start(u32::from_be_bytes(overflow_page));
    file[overflow_start..overflow_start + 4].copy_from_slice(&overflow_page);
    db.write(&file);

    let result = our_rows(&db, "t").map(|rows| rows.len());
    assert!(
        matches!(
            result,
            Err(Error::Corrupt("a record is larger than the file"))
        ),
        "{result:?}"
    );
}

#[test]
fn random_damage_never_panics_or_hangs() {
    // Writing the files takes most of the time, so four threads share the work.
    let counts = thread::scope(|scope| {
        let workers = [1, 2, 3, 4].map(|seed| scope.spawn(move || damage_randomly(seed)));
        workers.map(|worker| worker.join().unwrap())
    });
    for (read, rejected) in counts {
        assert!(
            read > 25 && rejected > 25,
            "{read} read, {rejected} rejected"
        );
    }
}

/// Returns how many damaged files we could read, and how many we rejected.
fn damage_randomly(seed: u64) -> (u32, u32) {
    let db = table_to_damage(&format!("random_damage_{seed}"));
    let original = db.read();
    let mut rng = Rng(seed);
    let (mut read, mut rejected) = (0, 0);
    for _ in 0..375 {
        let mut file = original.clone();
        for _ in 0..3 {
            // Most of the structure of a page is near its start.
            let page = rng.below(file.len() / PAGE_SIZE);
            let limit = if rng.below(2) == 0 { 40 } else { PAGE_SIZE };
            file[page * PAGE_SIZE + rng.below(limit)] = rng.next().to_le_bytes()[0];
        }
        db.write(&file);
        // The result can be anything, because the damage may even change the CREATE TABLE text.
        if let Ok(db) = Database::open(db.path())
            && let Ok(rows) = db.query("SELECT rowid, * FROM t WHERE rowid % 2")
        {
            rows.for_each(drop);
        }
        match our_rows(&db, "t") {
            Ok(_) => read += 1,
            Err(_) => rejected += 1,
        }
    }
    (read, rejected)
}
