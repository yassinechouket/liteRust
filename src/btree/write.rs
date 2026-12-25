//! Adds, replaces, and deletes the rows of a table.

use crate::btree::balance::{self, Ancestor, Draft};
use crate::btree::{Level, Position, check_record_len};
use crate::format::cell::{self, LeafCell};
use crate::format::page::{self, PageKind, PageNo};
use crate::format::varint;
use crate::pager::Pager;
use crate::{Error, Result};

/// The longest record that we write, in bytes.
///
/// The format allows twice as much, but SQLite refuses to read more than this by default
/// (`SQLITE_MAX_LENGTH`).
const MAX_RECORD_LEN: usize = 1_000_000_000;

/// Creates an empty table tree and returns its root page.
///
/// Nothing points to the tree yet. A row in `sqlite_schema` must do that.
///
/// # Errors
///
/// After an error, all changes since the last commit are gone, or those of the current statement.
pub fn create(pager: &mut Pager) -> Result<PageNo> {
    all_or_nothing(pager, |pager| {
        let root = pager.allocate_page()?;
        page::write(root, pager.change_page(root)?, PageKind::TableLeaf, &[]);
        Ok(root)
    })
}

/// Adds a row, or replaces the record of the row with this rowid.
///
/// Returns true if there was such a row.
///
/// # Errors
///
/// A split changes several pages, and the first ones are useless without the others. So
/// after an error, all changes since the last commit are gone, or those of the current statement.
pub fn insert(pager: &mut Pager, root: PageNo, rowid: i64, record: &[u8]) -> Result<bool> {
    all_or_nothing(pager, |pager| {
        if record.len() > MAX_RECORD_LEN {
            return Err(Error::Unsupported("a record of more than 1 GB"));
        }
        let (ancestors, leaf) = find_leaf(pager, root, rowid)?;
        let replaces = leaf.has_row(rowid)?;
        if replaces {
            free_overflow_pages(pager, &leaf.node.leaf_cell(leaf.position)?)?;
        }
        let cell = new_cell(pager, rowid, record)?;

        let Level { node, position } = leaf;
        if !replaces && page::space_for(&cell) <= node.header.gap() {
            // The usual case is also the fast one: the other cells do not move.
            let number = node.number;
            drop(node); // otherwise the change needs a copy of the page
            page::insert_cell(number, pager.change_page(number)?, position, &cell)?;
            return Ok(false);
        }
        let mut draft = Draft::new(&node)?;
        let old = position..position + usize::from(replaces);
        draft.cells.splice(old, [cell]);
        balance::store(pager, ancestors, draft)?;
        Ok(replaces)
    })
}

/// Deletes the row with this rowid. Returns false if there is no such row.
///
/// # Errors
///
/// After an error, all changes since the last commit are gone, or those of the current statement.
pub fn delete(pager: &mut Pager, root: PageNo, rowid: i64) -> Result<bool> {
    all_or_nothing(pager, |pager| {
        let (ancestors, leaf) = find_leaf(pager, root, rowid)?;
        if !leaf.has_row(rowid)? {
            return Ok(false);
        }
        free_overflow_pages(pager, &leaf.node.leaf_cell(leaf.position)?)?;
        let mut draft = Draft::new(&leaf.node)?;
        draft.cells.remove(leaf.position);
        balance::store(pager, ancestors, draft)?;
        Ok(true)
    })
}

fn all_or_nothing<T>(pager: &mut Pager, change: impl FnOnce(&mut Pager) -> Result<T>) -> Result<T> {
    let result = change(pager);
    if result.is_err() {
        pager.undo();
    }
    result
}

/// Finds the leaf for a rowid, and the pages above it.
fn find_leaf(pager: &Pager, root: PageNo, rowid: i64) -> Result<(Vec<Ancestor>, Level)> {
    let mut position = Position::new(root);
    position.descend_to_leaf(pager, rowid)?;
    let leaf = position.path.pop().expect("a path has at least the root");
    let ancestors = position.path.iter().map(|level| Ancestor {
        page: level.node.number,
        position: level.position,
    });
    Ok((ancestors.collect(), leaf))
}

/// Builds the cell for a row, and writes the overflow pages that it needs.
fn new_cell(pager: &mut Pager, rowid: i64, record: &[u8]) -> Result<Vec<u8>> {
    let (local, rest) = record.split_at(cell::local_len(record.len(), pager.page_len()));
    let mut cell = Vec::with_capacity(2 * varint::MAX_LEN + local.len() + 4);
    varint::write(record.len() as u64, &mut cell);
    varint::write(rowid.cast_unsigned(), &mut cell);
    cell.extend_from_slice(local);
    if let Some(first) = write_overflow_pages(pager, rest)? {
        cell.extend_from_slice(&first.get().to_be_bytes());
    }
    cell.resize(cell.len().max(cell::MIN_LEN), 0);
    Ok(cell)
}

/// Writes the part of a record that is not on the leaf. Returns the first page.
fn write_overflow_pages(pager: &mut Pager, content: &[u8]) -> Result<Option<PageNo>> {
    let parts = content.chunks(pager.page_len() - 4);
    let numbers: Vec<PageNo> = parts
        .clone()
        .map(|_| pager.allocate_page())
        .collect::<Result<_>>()?;
    for (i, part) in parts.enumerate() {
        let next = numbers.get(i + 1).map_or(0, |next| next.get());
        let page = pager.change_page(numbers[i])?;
        page[..4].copy_from_slice(&next.to_be_bytes());
        page[4..4 + part.len()].copy_from_slice(part);
    }
    Ok(numbers.first().copied())
}

fn free_overflow_pages(pager: &mut Pager, cell: &LeafCell<'_>) -> Result<()> {
    check_record_len(pager, cell)?;
    let mut numbers = Vec::new();
    let mut next = cell.first_overflow_page;
    let content = cell.record_len - cell.local.len();
    for _ in 0..content.div_ceil(pager.page_len() - 4) {
        let number = next.ok_or(Error::Corrupt("a chain of overflow pages ends too early"))?;
        next = PageNo::new(page::read_u32(&pager.read_page(number)?, 0));
        numbers.push(number);
    }
    // A page that is freed twice would later be used for two things.
    let mut sorted = numbers.clone();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() < numbers.len() {
        return Err(Error::Corrupt("a chain of overflow pages has a loop"));
    }
    numbers
        .into_iter()
        .try_for_each(|page| pager.free_page(page))
}
