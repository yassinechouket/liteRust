use std::fmt::Write as _;

use literust::format::page::{PageHeader, PageKind, PageNo};
use rusqlite::Connection;

use crate::support::TempDb;

const PAGE_SIZE: usize = 1024;

/// What `dbstat`, a table inside SQLite, says about one B-tree page.
struct PageStats {
    number: PageNo,
    is_table: bool,
    is_leaf: bool,
    cells: u16,
    unused_bytes: u16,
    last_child: Option<u32>,
}

fn dbstat(conn: &Connection) -> Vec<PageStats> {
    // A child has the path of its parent plus its position, and the right child is the last one.
    let sql = "
        SELECT pageno, pagetype = 'leaf', ncell, unused,
               coalesce((SELECT type FROM sqlite_schema WHERE name = page.name), 'table') = 'table',
               (SELECT pageno FROM dbstat AS child
                WHERE child.name = page.name
                  AND child.path = page.path || printf('%03x/', page.ncell))
        FROM dbstat AS page WHERE pagetype IN ('leaf', 'internal')";
    conn.prepare(sql)
        .unwrap()
        .query_map([], |row| {
            Ok(PageStats {
                number: PageNo::new(row.get(0)?).unwrap(),
                is_leaf: row.get(1)?,
                cells: row.get(2)?,
                unused_bytes: row.get(3)?,
                is_table: row.get(4)?,
                last_child: row.get(5)?,
            })
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Adds the sizes of the free blocks, which form a linked list inside the page.
fn free_block_bytes(page: &[u8], first: Option<u16>) -> usize {
    let u16_at = |at: usize| usize::from(u16::from_be_bytes([page[at], page[at + 1]]));
    let mut total = 0;
    let mut next = first.map_or(0, usize::from);
    while next != 0 {
        total += u16_at(next + 2);
        next = u16_at(next);
    }
    total
}

#[test]
fn page_headers_match_dbstat() {
    let mut sql = format!(
        "PRAGMA page_size = {PAGE_SIZE};
         CREATE TABLE t(id INTEGER PRIMARY KEY, a);
         CREATE INDEX i ON t(a);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
         INSERT INTO t SELECT i, printf('%.*c', i * 7 % 40, 'x') FROM n;
         DELETE FROM t WHERE id % 3 = 0;
         UPDATE t SET a = substr(a, 3) WHERE id % 5 = 0;"
    );
    // Enough tables to give sqlite_schema an interior page, which is page 1.
    for i in 0..40 {
        write!(sql, "CREATE TABLE extra_{i}(a);").unwrap();
    }
    let db = TempDb::create("dbstat", &sql);
    let file = db.read();

    let (mut kinds, mut with_free_blocks, mut with_fragments) = ([0; 4], 0, 0);
    for stats in dbstat(&db.connect()) {
        let number = stats.number.get();
        let start = (number as usize - 1) * PAGE_SIZE;
        let page = &file[start..start + PAGE_SIZE];
        let header = PageHeader::parse(stats.number, page).unwrap();

        let (kind, is_leaf, right_child) = match header.kind {
            PageKind::TableLeaf => (0, true, None),
            PageKind::IndexLeaf => (1, true, None),
            PageKind::TableInterior { right_child } => (2, false, Some(right_child.get())),
            PageKind::IndexInterior { right_child } => (3, false, Some(right_child.get())),
        };
        kinds[kind] += 1;
        assert_eq!(header.kind.is_table(), stats.is_table, "page {number}");
        assert_eq!(is_leaf, stats.is_leaf, "page {number}");
        assert_eq!(right_child, stats.last_child, "page {number}");
        assert_eq!(header.cell_count, stats.cells, "page {number}");

        let free_blocks = free_block_bytes(page, header.first_freeblock);
        let fragments = usize::from(header.fragmented_bytes);
        assert_eq!(
            header.gap() + free_blocks + fragments,
            usize::from(stats.unused_bytes),
            "page {number}"
        );
        with_free_blocks += usize::from(free_blocks > 0);
        with_fragments += usize::from(fragments > 0);
    }

    // The comparison means something only if the file contains every kind of page.
    assert!(kinds.iter().all(|&count| count > 0), "{kinds:?}");
    assert!(
        with_free_blocks > 0 && with_fragments > 0,
        "{with_free_blocks}, {with_fragments}"
    );
    let page_1 = PageHeader::parse(PageNo::FIRST, &file[..PAGE_SIZE]).unwrap();
    assert!(matches!(page_1.kind, PageKind::TableInterior { .. }));
}

#[test]
fn page_1_must_belong_to_a_table() {
    let db = TempDb::create("index_page_1", "CREATE TABLE t(a)");
    let mut file = db.read();
    file[100] = 0x0a; // an index leaf
    db.write(&file);

    assert!(PageHeader::parse(PageNo::FIRST, &file[..4096]).is_err());
    let sqlite = db.connect().query_row("SELECT * FROM t", [], |_| Ok(()));
    assert!(sqlite.unwrap_err().to_string().contains("malformed"));
}
