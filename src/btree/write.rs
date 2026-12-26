//! Adds, replaces, and deletes the rows of a table.

use crate::btree::balance::{self, Ancestor, Draft};
use crate::btree::{Level, Position, check_record_len};
use crate::format::cell::{self, Payload};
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
    create_root(pager, PageKind::TableLeaf)
}

pub(super) fn create_root(pager: &mut Pager, kind: PageKind) -> Result<PageNo> {
    all_or_nothing(pager, |pager| {
        let root = pager.allocate_page()?;
        page::write(root, pager.change_page(root)?, kind, &[]);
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
        let (ancestors, leaf) = find_leaf(pager, root, rowid)?;
        let replaces = leaf.has_row(rowid)?;
        if replaces {
            free_overflow_pages(pager, &leaf.node.leaf_cell(leaf.position)?.payload)?;
        }
        let mut cell = Vec::new();
        varint::write(record.len() as u64, &mut cell);
        varint::write(rowid.cast_unsigned(), &mut cell);
        let local_len = cell::local_len(record.len(), pager.page_len());
        write_record(pager, &mut cell, record, local_len)?;
        store_cell(pager, ancestors, leaf, usize::from(replaces), cell)?;
        Ok(replaces)
    })
}

/// Stores a cell at the position on a leaf, instead of the next `replaced` cells.
pub(super) fn store_cell(
    pager: &mut Pager,
    ancestors: Vec<Ancestor>,
    leaf: Level,
    replaced: usize,
    cell: Vec<u8>,
) -> Result<()> {
    let Level { node, position } = leaf;
    if replaced == 0 && page::space_for(&cell) <= node.header.gap() {
        // The usual case is also the fast one: the other cells do not move.
        let number = node.number;
        drop(node); // otherwise the change needs a copy of the page
        return page::insert_cell(number, pager.change_page(number)?, position, &cell);
    }
    let mut draft = Draft::new(&node)?;
    draft.cells.splice(position..position + replaced, [cell]);
    balance::store(pager, ancestors, draft)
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
        free_overflow_pages(pager, &leaf.node.leaf_cell(leaf.position)?.payload)?;
        let mut draft = Draft::new(&leaf.node)?;
        draft.cells.remove(leaf.position);
        balance::store(pager, ancestors, draft)?;
        Ok(true)
    })
}

pub(super) fn all_or_nothing<T>(
    pager: &mut Pager,
    change: impl FnOnce(&mut Pager) -> Result<T>,
) -> Result<T> {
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
    Ok((ancestors(position.path), leaf))
}

/// Keeps only the numbers of the pages on a path, so that the pages themselves can change.
pub(super) fn ancestors(path: Vec<Level>) -> Vec<Ancestor> {
    path.into_iter()
        .map(|level| Ancestor {
            page: level.node.number,
            position: level.position,
        })
        .collect()
}

/// Adds a record to the end of a new cell, and writes the overflow pages that it needs.
///
/// `local_len` is the length of the part that stays in the cell.
pub(super) fn write_record(
    pager: &mut Pager,
    cell: &mut Vec<u8>,
    record: &[u8],
    local_len: usize,
) -> Result<()> {
    if record.len() > MAX_RECORD_LEN {
        return Err(Error::Unsupported("a record of more than 1 GB"));
    }
    let (local, rest) = record.split_at(local_len);
    cell.extend_from_slice(local);
    if let Some(first) = write_overflow_pages(pager, rest)? {
        cell.extend_from_slice(&first.get().to_be_bytes());
    }
    cell.resize(cell.len().max(cell::MIN_LEN), 0);
    Ok(())
}

/// Writes the part of a record that is not in the cell. Returns the first page.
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

pub(super) fn free_overflow_pages(pager: &mut Pager, payload: &Payload<'_>) -> Result<()> {
    let unused = overflow_pages(pager, payload)?;
    free_pages(pager, unused)
}

/// Returns the numbers of the overflow pages of a record.
pub(super) fn overflow_pages(pager: &Pager, payload: &Payload<'_>) -> Result<Vec<PageNo>> {
    check_record_len(pager, payload)?;
    let mut numbers = Vec::new();
    let mut next = payload.first_overflow_page;
    let content = payload.record_len - payload.local.len();
    for _ in 0..content.div_ceil(pager.page_len() - 4) {
        let number = next.ok_or(Error::Corrupt("a chain of overflow pages ends too early"))?;
        next = PageNo::new(page::read_u32(&pager.read_page(number)?, 0));
        numbers.push(number);
    }
    Ok(numbers)
}

pub(super) fn free_pages(pager: &mut Pager, numbers: Vec<PageNo>) -> Result<()> {
    // A page that is freed twice would later be used for two things.
    let mut sorted = numbers.clone();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() < numbers.len() {
        return Err(Error::Corrupt("two pointers lead to the same page"));
    }
    numbers
        .into_iter()
        .try_for_each(|page| pager.free_page(page))
}
