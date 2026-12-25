use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::rc::Rc;

use literust::Error;
use literust::btree::TableCursor;
use literust::format::header::{self, DatabaseHeader, PageSize};
use literust::format::page::PageNo;
use literust::io::{File, MemoryFile};
use literust::pager::{CacheStats, Pager};

use crate::support::{Rng, TempDb, our_rows, pragma, sqlite_rows};

fn number(number: u32) -> PageNo {
    PageNo::new(number).unwrap()
}

fn assert_healthy(db: &TempDb) {
    assert_eq!(pragma::<String>(&db.connect(), "integrity_check"), "ok");
}

/// A file in memory that the test can look into while the pager uses it.
#[derive(Debug, Clone, Default)]
struct TestFile(Rc<RefCell<TestFileState>>);

#[derive(Debug, Default)]
struct TestFileState {
    file: MemoryFile,
    log: Vec<Operation>,
    /// The number of changes that still work before the file fails.
    changes_left: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operation {
    Write { offset: u64 },
    SetSize,
    Sync,
}

impl TestFile {
    fn with_bytes(bytes: Vec<u8>) -> Self {
        let file = Self::default();
        file.0.borrow_mut().file.bytes = bytes;
        file
    }

    fn bytes(&self) -> Vec<u8> {
        self.0.borrow().file.bytes.clone()
    }

    fn log(&self) -> Vec<Operation> {
        self.0.borrow().log.clone()
    }

    fn fail_after(&self, changes: Option<usize>) {
        self.0.borrow_mut().changes_left = changes;
    }

    fn record(&self, operation: Operation) -> io::Result<()> {
        let mut state = self.0.borrow_mut();
        if let Some(left) = &mut state.changes_left {
            *left = left.checked_sub(1).ok_or(io::ErrorKind::StorageFull)?;
        }
        state.log.push(operation);
        Ok(())
    }
}

impl File for TestFile {
    fn size(&mut self) -> io::Result<u64> {
        self.0.borrow_mut().file.size()
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.0.borrow_mut().file.read_at(offset, bytes)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.record(Operation::Write { offset })?;
        self.0.borrow_mut().file.write_at(offset, bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.record(Operation::SetSize)?;
        self.0.borrow_mut().file.set_size(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.record(Operation::Sync)
    }
}

#[test]
fn sqlite_accepts_a_new_database() {
    assert_eq!(
        i64::from(header::SQLITE_VERSION),
        i64::from(rusqlite::version_number())
    );
    for page_size in [512, 1024, 2048, 4096, 8192, 16_384, 32_768, 65_536] {
        let db = TempDb::new(&format!("create_{page_size}"));
        let file = fs::File::create_new(db.path()).unwrap();
        let page_size = PageSize::new(page_size).unwrap();
        let mut pager = Pager::create(Box::new(file), page_size).unwrap();
        assert_eq!(db.read().len(), 0, "nothing is written before the commit");
        pager.commit().unwrap();
        drop(pager);

        let conn = db.connect();
        assert_eq!(pragma::<String>(&conn, "integrity_check"), "ok");
        assert_eq!(pragma::<u32>(&conn, "page_size"), page_size.get());
        assert_eq!(pragma::<u32>(&conn, "page_count"), 1);
        assert_eq!(pragma::<u32>(&conn, "freelist_count"), 0);
        assert_eq!(pragma::<String>(&conn, "encoding"), "UTF-8");

        conn.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1), ('two')")
            .unwrap();
        let expected = sqlite_rows(&conn, "SELECT rowid, a FROM t", []);
        assert_eq!(our_rows(&db, "t").unwrap(), expected);
    }
    for wrong in [0, 1, 256, 1000, 131_072] {
        assert_eq!(PageSize::new(wrong), None);
    }
}

#[test]
fn a_new_database_needs_an_empty_file() {
    let file = MemoryFile {
        bytes: b"important notes".to_vec(),
    };
    let result = Pager::create(Box::new(file), PageSize::DEFAULT);
    assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
}

/// A database with a table, and with free pages from a table that is gone.
fn with_free_pages(name: &str) -> TempDb {
    let sql = "PRAGMA page_size = 512;
        CREATE TABLE t(a); CREATE TABLE gone(a);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
        INSERT INTO gone SELECT zeroblob(400) FROM n;
        INSERT INTO t SELECT rowid FROM gone;
        DROP TABLE gone;";
    TempDb::create(name, sql)
}

/// Allocates, changes, and frees random pages, with a cache that is much too small.
#[test]
fn random_page_changes_survive_and_sqlite_agrees() {
    for seed in 1..=4 {
        let db = with_free_pages(&format!("random_pages_{seed}"));
        let conn = db.connect();
        let rows = sqlite_rows(&conn, "SELECT rowid, a FROM t", []);
        let mut used = BTreeSet::new();
        let mut statement = conn.prepare("SELECT pageno FROM dbstat").unwrap();
        let mut found = statement.query([]).unwrap();
        while let Some(row) = found.next().unwrap() {
            used.insert(row.get::<_, u32>(0).unwrap());
        }

        let file = TestFile::with_bytes(db.read());
        let open = || {
            let mut pager = Pager::new(Box::new(file.clone())).unwrap();
            pager.set_cache_pages(3);
            pager
        };
        let mut rng = Rng(seed);
        let mut pager = open();
        let mut model: BTreeMap<PageNo, Vec<u8>> = BTreeMap::new();
        for _ in 0..5000 {
            let any_page = model.keys().nth(rng.below(model.len().max(1))).copied();
            match (rng.below(20), any_page) {
                (0, _) => {
                    pager.commit().unwrap();
                    pager = open();
                }
                (1..=4, Some(page)) => {
                    pager.free_page(page).unwrap();
                    model.remove(&page);
                }
                (5..=9, Some(page)) => {
                    let at = rng.below(512);
                    let byte = rng.next().to_le_bytes()[0];
                    pager.change_page(page).unwrap()[at] = byte;
                    model.get_mut(&page).unwrap()[at] = byte;
                }
                (10..=13, Some(page)) => {
                    assert_eq!(*pager.read_page(page).unwrap(), model[&page]);
                }
                _ => {
                    let page = pager.allocate_page().unwrap();
                    assert!(!used.contains(&page.get()), "page {page:?} is in use");
                    let old = model.insert(page, vec![0; 512]);
                    assert_eq!(old, None, "page {page:?} was allocated twice");
                }
            }
        }
        pager.commit().unwrap();
        let mut pager = open();
        assert!(pager.header().page_count > Some(u32::try_from(used.len()).unwrap() + 200));
        for (page, bytes) in model {
            assert_eq!(*pager.read_page(page).unwrap(), bytes, "{page:?}");
            pager.free_page(page).unwrap();
        }
        pager.commit().unwrap();

        // Every page now belongs to a table or to the list of free pages.
        let after = TempDb::new(&format!("random_pages_{seed}_after"));
        after.write(&file.bytes());
        assert_healthy(&after);
        let conn = after.connect();
        let free = pragma::<u32>(&conn, "freelist_count");
        assert_eq!(free, pager.header().freelist_count);
        assert_eq!(our_rows(&after, "t").unwrap(), rows);
        // SQLite can use the pages that we freed.
        let sql = "INSERT INTO t SELECT zeroblob(300) FROM t";
        conn.execute_batch(sql).unwrap();
        assert!(pragma::<u32>(&conn, "freelist_count") < free);
        assert_healthy(&after);
    }
}

/// Returns the number of leaves on each trunk page.
fn trunk_sizes(file: &[u8]) -> Vec<u32> {
    let header = DatabaseHeader::parse(file.first_chunk().unwrap()).unwrap();
    let mut sizes = Vec::new();
    let mut next = header.first_freelist_page;
    while let Some(trunk) = next {
        let start = usize::try_from(header.page_size.offset_of(trunk)).unwrap();
        let u32_at = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        sizes.push(u32_at(start + 4));
        next = PageNo::new(u32_at(start));
    }
    assert_eq!(
        sizes.iter().map(|leaves| 1 + leaves).sum::<u32>(),
        header.freelist_count
    );
    sizes
}

#[test]
fn trunk_pages_are_as_full_as_in_sqlite() {
    let db = TempDb::create(
        "trunks_sqlite",
        "PRAGMA page_size = 512; CREATE TABLE t(a); INSERT INTO t VALUES (zeroblob(200000));
         DROP TABLE t",
    );
    let sqlite = trunk_sizes(&db.read());

    let file = TestFile::default();
    let page_size = PageSize::new(512).unwrap();
    let mut pager = Pager::create(Box::new(file.clone()), page_size).unwrap();
    let new: Vec<PageNo> = (0..400).map(|_| pager.allocate_page().unwrap()).collect();
    for page in new {
        pager.free_page(page).unwrap();
    }
    pager.commit().unwrap();
    let ours = trunk_sizes(&file.bytes());

    assert!(ours.len() >= 3 && sqlite.len() >= 3);
    assert_eq!(ours.iter().max(), sqlite.iter().max());
    assert_eq!(ours.iter().max(), Some(&120));
}

#[test]
fn the_newest_free_page_is_used_first() {
    let file = TestFile::default();
    let mut pager = Pager::create(Box::new(file), PageSize::DEFAULT).unwrap();
    let new: Vec<PageNo> = (0..3).map(|_| pager.allocate_page().unwrap()).collect();
    assert_eq!(new, [2, 3, 4].map(number));
    pager.change_page(new[1]).unwrap().fill(7);
    for &page in &new {
        pager.free_page(page).unwrap();
    }
    assert_eq!(pager.header().freelist_count, 3);

    let again: Vec<PageNo> = (0..4).map(|_| pager.allocate_page().unwrap()).collect();
    assert_eq!(again, [4, 3, 2, 5].map(number));
    assert_eq!(pager.header().freelist_count, 0);
    assert_eq!(pager.header().first_freelist_page, None);
    let page = pager.read_page(new[1]).unwrap();
    assert!(page.iter().all(|&byte| byte == 0), "old bytes must be gone");
}

#[test]
fn damaged_free_lists_are_errors() {
    let original = with_free_pages("damaged_free_list").read();
    let header = DatabaseHeader::parse(original.first_chunk().unwrap()).unwrap();
    let trunk = usize::try_from(
        header
            .page_size
            .offset_of(header.first_freelist_page.unwrap()),
    );
    let trunk = trunk.unwrap();
    let leaves = u32::from_be_bytes(original[trunk + 4..trunk + 8].try_into().unwrap());
    let last_leaf = trunk + 8 + 4 * (leaves as usize - 1);
    let past_the_end = header.page_count.unwrap() + 1;
    let first_trunk = header.first_freelist_page.unwrap().get();

    let cases = [
        ("the first trunk page is page 1", 32, 1),
        ("the first trunk page is past the end", 32, past_the_end),
        ("there is a trunk page, but no free pages", 36, 0),
        ("there are free pages, but no trunk page", 32, 0),
        ("all pages are free", 36, past_the_end - 1),
        ("a trunk page has too many leaves", trunk + 4, 127),
        ("a leaf is page 0", last_leaf, 0),
        ("a leaf is page 1", last_leaf, 1),
        ("a leaf is past the end", last_leaf, past_the_end),
        ("a leaf is the trunk page itself", last_leaf, first_trunk),
    ];
    for (name, at, value) in cases {
        let mut bytes = original.clone();
        bytes[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
        let mut pager = Pager::new(Box::new(MemoryFile { bytes })).unwrap();
        let result = pager.allocate_page();
        assert!(
            matches!(result, Err(Error::Corrupt(_))),
            "{name}: {result:?}"
        );
    }

    // Freeing a page must notice a bad list too, instead of making it worse.
    for (at, value) in [(trunk + 4, 127), (36, 0), (36, u32::MAX)] {
        let mut bytes = original.clone();
        bytes[at..at + 4].copy_from_slice(&u32::to_be_bytes(value));
        let mut pager = Pager::new(Box::new(MemoryFile { bytes })).unwrap();
        let result = pager.free_page(number(2));
        assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    }

    let mut pager = Pager::new(Box::new(MemoryFile { bytes: original })).unwrap();
    for wrong in [1, past_the_end] {
        let result = pager.free_page(number(wrong));
        assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    }
}

#[test]
fn refuses_changes_that_it_could_do_wrong() {
    let table = "CREATE TABLE t(a)";
    let cases = [
        (
            "vacuum",
            format!("PRAGMA auto_vacuum = INCREMENTAL; {table}"),
        ),
        ("wal", format!("PRAGMA journal_mode = WAL; {table}")),
        ("newer", table.to_owned()),
        ("journal", table.to_owned()),
    ];
    for (name, sql) in cases {
        let db = TempDb::create(&format!("refuse_changes_{name}"), &sql);
        if name == "newer" {
            let mut file = db.read();
            file[18] = 3; // a write version that does not exist yet
            db.write(&file);
        }
        if name == "journal" {
            fs::write(db.journal_path(), "data").unwrap();
        }
        let mut pager = Pager::open(db.path()).unwrap();
        pager.read_page(number(2)).unwrap();
        let results = [
            pager.allocate_page().map(|_| ()),
            pager.change_page(number(2)).map(|_| ()),
            pager.free_page(number(2)),
        ];
        for result in results {
            assert!(
                matches!(result, Err(Error::Unsupported(_))),
                "{name}: {result:?}"
            );
        }
    }
}

#[test]
fn a_commit_writes_only_the_changed_pages() {
    let original = with_free_pages("commit_writes").read();
    let file = TestFile::with_bytes(original.clone());
    let mut pager = Pager::new(Box::new(file.clone())).unwrap();
    pager.set_cache_pages(1);

    let old = pager.read_page(number(9)).unwrap();
    pager.change_page(number(9)).unwrap()[3] ^= 0xff;
    pager.change_page(number(5)).unwrap()[3] ^= 0xff;
    for page in 1..=20 {
        pager.read_page(number(page)).unwrap(); // pushes every unchanged page out
    }
    assert_ne!(pager.read_page(number(9)).unwrap(), old);
    assert_eq!(file.log(), []);

    pager.commit().unwrap();
    let write = |page: u64| Operation::Write {
        offset: (page - 1) * 512,
    };
    let expected = [write(1), write(5), write(9), Operation::Sync];
    assert_eq!(file.log(), expected);
    pager.commit().unwrap();
    assert_eq!(file.log(), expected, "there was nothing left to write");

    // Nobody reads a free page, so its changes are not worth a write.
    let trunk = pager.header().first_freelist_page.unwrap();
    let new = pager.allocate_page().unwrap();
    pager.commit().unwrap();
    let before = file.log().len();
    pager.change_page(new).unwrap().fill(7);
    pager.free_page(new).unwrap();
    pager.commit().unwrap();
    let page = |page: PageNo| write(page.get().into());
    let expected = [write(1), page(trunk), Operation::Sync];
    assert_eq!(file.log()[before..], expected);
}

#[test]
fn a_commit_changes_only_the_changed_bytes() {
    let original = with_free_pages("commit_bytes").read();
    let file = TestFile::with_bytes(original.clone());
    let mut pager = Pager::new(Box::new(file.clone())).unwrap();
    pager.change_page(number(9)).unwrap()[3] ^= 0xff;
    pager.change_page(number(5)).unwrap()[3] ^= 0xff;
    pager.commit().unwrap();

    // The pages stay in the cache after the commit.
    let misses = pager.cache_stats().misses;
    pager.read_page(number(5)).unwrap();
    pager.read_page(number(9)).unwrap();
    assert_eq!(pager.cache_stats().misses, misses);

    let bytes = file.bytes();
    let counter = |file: &[u8]| u32::from_be_bytes(file[24..28].try_into().unwrap());
    assert_eq!(counter(&bytes), counter(&original) + 1);
    let changed: Vec<usize> = (100..bytes.len())
        .filter(|&i| bytes[i] != original[i])
        .collect();
    assert_eq!(changed, [4 * 512 + 3, 8 * 512 + 3]);

    pager.change_page(number(5)).unwrap().fill(1);
    drop(pager);
    assert_eq!(file.bytes(), bytes, "changes without a commit are lost");
}

#[test]
fn a_commit_repairs_old_header_fields() {
    let db = TempDb::with_reserved_space("commit_header", 512, 32);
    db.connect()
        .execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1), ('two')")
        .unwrap();
    let rows = our_rows(&db, "t").unwrap();
    let mut bytes = db.read();
    let old_count = u32::try_from(bytes.len() / 512).unwrap();
    // Very old versions do not update the page count, or the counter that vouches for it.
    bytes[28..32].copy_from_slice(&1_u32.to_be_bytes());
    bytes[92..96].fill(0xff);
    bytes[96..100].copy_from_slice(&3_006_000_u32.to_be_bytes());

    let file = TestFile::with_bytes(bytes);
    let mut pager = Pager::new(Box::new(file.clone())).unwrap();
    assert_eq!(pager.header().page_count, None);
    let page = pager.allocate_page().unwrap();
    pager.free_page(page).unwrap();
    pager.commit().unwrap();

    db.write(&file.bytes());
    let header = DatabaseHeader::parse(file.bytes().first_chunk().unwrap()).unwrap();
    assert_eq!(header.reserved_space, 32);
    assert_eq!(header.page_count, Some(old_count + 1));
    assert_eq!(header.sqlite_version, header::SQLITE_VERSION);
    assert_healthy(&db);
    assert_eq!(our_rows(&db, "t").unwrap(), rows);
}

#[test]
fn a_failed_commit_can_be_repeated() {
    let original = with_free_pages("failed_commit").read();
    let run = |changes_that_work: Option<usize>| {
        let file = TestFile::with_bytes(original.clone());
        let mut pager = Pager::new(Box::new(file.clone())).unwrap();
        while pager.header().freelist_count > 0 {
            pager.allocate_page().unwrap();
        }
        let new_page = pager.allocate_page().unwrap();
        pager.change_page(new_page).unwrap().fill(5);

        file.fail_after(changes_that_work);
        let result = pager.commit();
        assert_eq!(result.is_err(), changes_that_work.is_some(), "{result:?}");
        file.fail_after(None);
        pager.commit().unwrap();
        (file.bytes(), file.log())
    };
    let (expected, log) = run(None);
    assert_eq!(log.first(), Some(&Operation::SetSize));
    assert_eq!(log.last(), Some(&Operation::Sync));
    for changes_that_work in 0..log.len() {
        let (bytes, log) = run(Some(changes_that_work));
        assert_eq!(log.last(), Some(&Operation::Sync));
        assert!(bytes == expected, "after {changes_that_work} changes");
    }
}

/// A file with a size of 1 GB, which only keeps the parts that were written.
#[derive(Debug)]
struct SparseFile {
    size: u64,
    parts: BTreeMap<u64, Vec<u8>>,
}

impl File for SparseFile {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.size)
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        bytes.copy_from_slice(&self.parts[&offset][..bytes.len()]);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.parts.insert(offset, bytes.to_vec());
        Ok(())
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.size = size;
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn the_page_with_the_lock_byte_stays_empty() {
    let new_file = TestFile::default();
    let page_size = PageSize::new(65_536).unwrap();
    let mut pager = Pager::create(Box::new(new_file.clone()), page_size).unwrap();
    pager.commit().unwrap();

    // The byte at 1 GB is the first one of page 16,385.
    let page_count: u32 = 16_383;
    let mut page_1 = new_file.bytes();
    page_1[28..32].copy_from_slice(&page_count.to_be_bytes());
    let file = SparseFile {
        size: u64::from(page_count) * 65_536,
        parts: BTreeMap::from([(0, page_1)]),
    };
    let mut pager = Pager::new(Box::new(file)).unwrap();
    let new: Vec<u32> = (0..3)
        .map(|_| pager.allocate_page().unwrap().get())
        .collect();
    assert_eq!(new, [16_384, 16_386, 16_387]);
    let result = pager.free_page(number(16_385));
    assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
    pager.commit().unwrap();
    assert_eq!(pager.header().page_count, Some(16_387));
}

#[test]
fn a_scan_works_with_any_cache_size() {
    let db = TempDb::create(
        "cache_sizes",
        "PRAGMA page_size = 512; CREATE TABLE t(a);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 3000)
         INSERT INTO t SELECT zeroblob(i % 1000) FROM n",
    );
    let table_pages = u64::from(pragma::<u32>(&db.connect(), "page_count")) - 1; // the scan skips page 1
    let expected = our_rows(&db, "t").unwrap().len();

    for (cache_pages, second_scan) in [(0, table_pages), (1, table_pages), (100_000, 0)] {
        let mut pager = Pager::open(db.path()).unwrap();
        pager.set_cache_pages(cache_pages);
        let mut cursor = TableCursor::new(&pager, number(2));
        let mut misses = Vec::new();
        for _ in 0..2 {
            let mut rows = 0;
            cursor.first().unwrap();
            while cursor.record().unwrap().is_some() {
                rows += 1;
                cursor.advance().unwrap();
            }
            assert_eq!(rows, expected);
            misses.push(pager.cache_stats().misses);
        }
        assert_eq!(
            misses,
            [table_pages, table_pages + second_scan],
            "{cache_pages} pages"
        );
    }
    let new = Pager::open(db.path()).unwrap();
    assert_eq!(new.cache_stats(), CacheStats::default());
}
