//! Builds an index tree from entries that are already sorted.
//!
//! An insert searches the place of its entry, from the root to a leaf. With sorted entries, the
//! place is always the end of the last page. So the tree grows from the bottom, and only one page
//! of each level is open:
//!
//! ```text
//!                      [ 4 | 8 ··             the root, still open
//!                     /    |
//!        [ 1 2 3 ] [ 5 6 7 ] [ 9 10 ··        the last leaf, still open
//! ```
//!
//! An entry of an index is there only once. So the first entry that does not fit on a page goes
//! up, and the next one starts a new page. A finished page is full, and nobody reads or changes
//! it again.

use std::mem;

use crate::Result;
use crate::btree::write::{all_or_nothing, write_record};
use crate::format::cell;
use crate::format::page::{self, PageKind, PageNo};
use crate::format::varint;
use crate::pager::Pager;

/// Fills an empty index with entries that come in its order.
///
/// After an error, all changes of the current statement are gone, or those since the last commit.
#[derive(Debug)]
pub(crate) struct IndexLoader {
    root: PageNo,
    /// The open page of each level, from the leaf to the root.
    levels: Vec<OpenPage>,
}

/// The cells of a page that is not in the file yet.
#[derive(Debug, Default)]
struct OpenPage {
    cells: Vec<Vec<u8>>,
    size: usize,
    /// The first cell that did not fit. It goes up as soon as there is a cell for the next page.
    divider: Option<Vec<u8>>,
}

impl OpenPage {
    fn new(cell: Vec<u8>) -> Self {
        Self {
            size: page::space_for(&cell),
            cells: vec![cell],
            divider: None,
        }
    }
}

impl IndexLoader {
    pub(crate) fn new(root: PageNo) -> Self {
        Self {
            root,
            levels: Vec::new(),
        }
    }

    /// Adds the record of the next entry.
    pub(crate) fn push(&mut self, pager: &mut Pager, record: &[u8]) -> Result<()> {
        all_or_nothing(pager, |pager| {
            let mut cell = Vec::new();
            varint::write(record.len() as u64, &mut cell);
            let local_len = cell::index_local_len(record.len(), pager.page_len());
            write_record(pager, &mut cell, record, local_len)?;
            self.add(pager, 0, cell)
        })
    }

    /// Adds a cell to the open page of a level.
    fn add(&mut self, pager: &mut Pager, level: usize, cell: Vec<u8>) -> Result<()> {
        let Some(open) = self.levels.get_mut(level) else {
            self.levels.push(OpenPage::new(cell));
            return Ok(());
        };
        if open.divider.is_none() {
            // All interior pages have the same capacity, for every right child.
            let kind = page_kind((level > 0).then_some(self.root));
            let size = open.size + page::space_for(&cell);
            if size <= page::capacity(self.root, kind, pager.page_len()) {
                open.size = size;
                open.cells.push(cell);
            } else {
                open.divider = Some(cell);
            }
            return Ok(());
        }
        let full = mem::replace(open, OpenPage::new(cell));
        let divider = full.divider.expect("a full page has a divider");
        self.end_page(pager, level, &full.cells, divider)
    }

    /// Writes a page, and adds the divider after it to the level above.
    fn end_page(
        &mut self,
        pager: &mut Pager,
        level: usize,
        cells: &[Vec<u8>],
        mut divider: Vec<u8>,
    ) -> Result<()> {
        let cell = if level == 0 {
            cell::with_left_child(write_page(pager, None, cells)?, &divider)
        } else {
            // The page takes the left child of the divider, and becomes its new left child.
            let right_child = cell::left_child(&divider)?;
            let number = write_page(pager, Some(right_child), cells)?;
            cell::set_left_child(&mut divider, number);
            divider
        };
        self.add(pager, level + 1, cell)
    }

    /// Writes the pages that are still open.
    pub(crate) fn finish(mut self, pager: &mut Pager) -> Result<()> {
        all_or_nothing(pager, |pager| {
            let mut right_child = None;
            let mut level = 0;
            while let Some(open) = self.levels.get_mut(level) {
                let mut open = mem::take(open);
                if let Some(cell) = open.divider.take() {
                    // There is no cell for the next page, so this one becomes the first, and the
                    // one before it the divider. A page has space for at least four cells.
                    let divider = open.cells.pop().expect("a full page has cells");
                    self.end_page(pager, level, &open.cells, divider)?;
                    open = OpenPage::new(cell);
                }
                level += 1;
                if level == self.levels.len() {
                    // The root stays on its page, because `sqlite_schema` has its number.
                    let root = pager.change_page(self.root)?;
                    page::write(self.root, root, page_kind(right_child), &open.cells);
                } else {
                    right_child = Some(write_page(pager, right_child, &open.cells)?);
                }
            }
            Ok(())
        })
    }
}

fn page_kind(right_child: Option<PageNo>) -> PageKind {
    match right_child {
        None => PageKind::IndexLeaf,
        Some(right_child) => PageKind::IndexInterior { right_child },
    }
}

fn write_page(pager: &mut Pager, right_child: Option<PageNo>, cells: &[Vec<u8>]) -> Result<PageNo> {
    let number = pager.allocate_page()?;
    let page = pager.change_page(number)?;
    page::write(number, page, page_kind(right_child), cells);
    Ok(number)
}
