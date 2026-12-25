//! Shows how a tree grows and shrinks, and how full its pages are.
//!
//! ```console
//! cargo run --release --example tree
//! cargo run --release --example tree -- labs/built.db
//! ```
//!
//! The second form also stores a table with 100,000 rows in a new file.

use std::env;
use std::path::Path;
use std::time::Instant;

use literust::format::cell::{InteriorCell, LeafCell};
use literust::format::header::PageSize;
use literust::format::page::{PageHeader, PageKind, PageNo};
use literust::format::record;
use literust::io::MemoryFile;
use literust::pager::Pager;
use literust::{Result, Value, btree};

const ROWS: i64 = 100_000;

fn main() -> Result<()> {
    watch_a_tree()?;
    compare_orders()?;
    if let Some(path) = env::args_os().nth(1) {
        build_file(Path::new(&path))?;
    }
    Ok(())
}

fn new_pager(page_size: u32) -> Result<Pager> {
    let page_size = PageSize::new(page_size).expect("a power of two");
    Pager::create(Box::new(MemoryFile::default()), page_size)
}

/// Adds and deletes rows, and prints the tree when its pages change.
fn watch_a_tree() -> Result<()> {
    let mut pager = new_pager(512)?;
    let root = btree::create(&mut pager)?;
    let mut shape = Vec::new();
    // A page has space for four of these rows.
    let record = record::encode(&[Value::Blob(vec![0; 110])]);
    let deletes = (1..=16).rev().filter(|rowid| rowid % 4 != 0);
    let changes = (1..=16)
        .map(|rowid| (rowid, true))
        .chain(deletes.map(|rowid| (rowid, false)));
    for (rowid, is_insert) in changes {
        if is_insert {
            btree::insert(&mut pager, root, rowid, &record)?;
        } else {
            btree::delete(&mut pager, root, rowid)?;
        }
        let mut tree = Vec::new();
        walk(&pager, root, 0, &mut tree)?;
        let new_shape: Vec<PageNo> = tree.iter().map(|page| page.number).collect();
        if new_shape != shape {
            let verb = if is_insert { "insert" } else { "delete" };
            println!("{verb} {rowid}");
            for page in tree {
                let indent = "    ".repeat(page.depth);
                println!("  {indent}page {} {:?}", page.number.get(), page.rowids);
            }
            shape = new_shape;
        }
    }
    println!();
    Ok(())
}

struct PageInfo {
    number: PageNo,
    depth: usize,
    rowids: Vec<i64>,
    gap: usize,
}

/// Lists the pages of a tree, each one before its children.
fn walk(pager: &Pager, number: PageNo, depth: usize, tree: &mut Vec<PageInfo>) -> Result<()> {
    let page = pager.read_page(number)?;
    let header = PageHeader::parse(number, &page)?;
    let cells = (0..usize::from(header.cell_count)).map(|i| {
        let at = header.cell_pointers_start + 2 * i;
        &page[usize::from(u16::from_be_bytes([page[at], page[at + 1]]))..]
    });
    let mut rowids = Vec::new();
    let mut children = Vec::new();
    for cell in cells {
        if let PageKind::TableInterior { .. } = header.kind {
            let cell = InteriorCell::parse(cell)?;
            rowids.push(cell.rowid);
            children.push(cell.left_child);
        } else {
            rowids.push(LeafCell::parse(cell, page.len())?.rowid);
        }
    }
    if let PageKind::TableInterior { right_child } = header.kind {
        children.push(right_child);
    }
    tree.push(PageInfo {
        number,
        depth,
        rowids,
        gap: header.gap(),
    });
    for child in children {
        walk(pager, child, depth + 1, tree)?;
    }
    Ok(())
}

fn compare_orders() -> Result<()> {
    println!("{ROWS} rows     leaves   levels   leaves are full   time");
    let ascending: Vec<i64> = (1..=ROWS).collect();
    let descending = ascending.iter().rev().copied().collect();
    let random = shuffled(ascending.clone());
    for (name, rowids) in [
        ("ascending", ascending),
        ("descending", descending),
        ("random", random),
    ] {
        let mut pager = new_pager(4096)?;
        let root = btree::create(&mut pager)?;
        let start = Instant::now();
        for rowid in rowids {
            btree::insert(&mut pager, root, rowid, &user(rowid))?;
        }
        let time = start.elapsed();

        let mut tree = Vec::new();
        walk(&pager, root, 0, &mut tree)?;
        let levels = tree.iter().map(|page| page.depth + 1).max().unwrap_or(0);
        let leaves = tree.iter().filter(|page| page.depth + 1 == levels);
        let (count, gaps) = leaves.fold((0, 0), |(count, gaps), leaf| (count + 1, gaps + leaf.gap));
        let full = 100 - 100 * gaps / (count * 4096);
        println!("{name:<15} {count:>6}   {levels:>6}   {full:>14}%   {time:.0?}");
    }
    Ok(())
}

/// Returns the same random order each time.
fn shuffled(mut rowids: Vec<i64>) -> Vec<i64> {
    let mut random = 1_u64;
    for i in (1..rowids.len()).rev() {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let other = random % (i as u64 + 1);
        rowids.swap(i, usize::try_from(other).expect("it is at most i"));
    }
    rowids
}

fn user(rowid: i64) -> Vec<u8> {
    let name = Value::Text(format!("user number {rowid}"));
    record::encode(&[Value::Null, name, Value::Integer(rowid % 90)])
}

/// Writes a table that SQLite can use. A row in `sqlite_schema` tells it where the tree is.
fn build_file(path: &Path) -> Result<()> {
    let mut pager = Pager::create_file(path, PageSize::DEFAULT)?;
    let root = btree::create(&mut pager)?;
    let text = |text: &str| Value::Text(text.to_owned());
    let schema_row = record::encode(&[
        text("table"),
        text("users"),
        text("users"),
        Value::Integer(root.get().into()),
        text("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT, age INTEGER)"),
    ]);
    btree::insert(&mut pager, PageNo::FIRST, 1, &schema_row)?;
    for rowid in 1..=ROWS {
        btree::insert(&mut pager, root, rowid, &user(rowid))?;
    }
    pager.commit()?;
    println!(
        "\nwrote {} with {} pages",
        path.display(),
        pager.page_count()
    );
    Ok(())
}
