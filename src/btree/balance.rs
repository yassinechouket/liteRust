//! Keeps the pages of a tree neither too full nor too empty.
//!
//! A change can leave a page with more cells than it has space for, or with very few.
//! Then the cells of the page and its neighbours are shared out again:
//!
//! ```text
//!              [ 40 | 90 ]                     [ 35 | 60 ]
//!             /     |     \                   /     |     \
//!  [ 7 21 35 40 ] [ 60 90 ] [ 91 ]     [ 7 21 35 ] [ 40 60 ] [ 90 91 ]
//!        ^ too full
//! ```
//!
//! The parent gets new keys, so it can now be too full or too empty itself. The same work
//! continues there, and ends at the root at the latest.
//!
//! In a table tree, only the leaves hold rows, and the keys above them are copies. In an index
//! tree, every cell is an entry of its own. So a key between two leaves must come down into the
//! list of cells that are shared out, and another entry goes up in its place.

use std::ops::Range;

use crate::btree::{MAX_DEPTH, Node, TreeKind};
use crate::format::cell::{self, InteriorCell, LeafCell};
use crate::format::page::{self, PageKind, PageNo};
use crate::pager::Pager;
use crate::{Error, Result};

/// How many neighbours share their cells, as in SQLite and Turso.
const SIBLINGS: usize = 3;

/// A page above the changed one.
#[derive(Debug)]
pub(super) struct Ancestor {
    pub(super) page: PageNo,
    /// Which child of the page the path goes to.
    pub(super) position: usize,
}

/// The new content of a page, which may be too large for it.
#[derive(Debug)]
pub(super) struct Draft {
    number: PageNo,
    tree: TreeKind,
    /// The child for keys above the last cell, or `None` for a leaf.
    right_child: Option<PageNo>,
    pub(super) cells: Vec<Vec<u8>>,
}

impl Draft {
    pub(super) fn new(node: &Node) -> Result<Self> {
        let draft = Self {
            number: node.number,
            tree: if node.header.kind.is_table() {
                TreeKind::Table
            } else {
                TreeKind::Index
            },
            right_child: node.right_child(),
            cells: (0..node.cells())
                .map(|cell| Ok(node.whole_cell(cell)?.to_vec()))
                .collect::<Result<_>>()?,
        };
        if draft.size() > draft.capacity(draft.number, node.bytes.len()) {
            return Err(Error::Corrupt("the cells of a page overlap"));
        }
        Ok(draft)
    }

    fn read(pager: &Pager, number: PageNo, tree: TreeKind) -> Result<Self> {
        Self::new(&Node::read(pager, number, tree)?)
    }

    fn kind(&self) -> PageKind {
        page_kind(self.tree, self.right_child)
    }

    fn size(&self) -> usize {
        self.cells.iter().map(|cell| page::space_for(cell)).sum()
    }

    /// Returns the largest size that fits if the cells are stored on page `number`.
    fn capacity(&self, number: PageNo, page_len: usize) -> usize {
        page::capacity(number, self.kind(), page_len)
    }

    fn child(&self, position: usize) -> Result<PageNo> {
        match self.cells.get(position) {
            Some(cell) => cell::left_child(cell),
            None => self
                .right_child
                .ok_or(Error::Corrupt("a leaf is above another page")),
        }
    }

    fn set_child(&mut self, position: usize, child: PageNo) {
        match self.cells.get_mut(position) {
            Some(cell) => cell::set_left_child(cell, child),
            None => self.right_child = Some(child),
        }
    }

    fn write(&self, pager: &mut Pager) -> Result<()> {
        let page = pager.change_page(self.number)?;
        page::write(self.number, page, self.kind(), &self.cells);
        Ok(())
    }
}

fn page_kind(tree: TreeKind, right_child: Option<PageNo>) -> PageKind {
    match (tree, right_child) {
        (TreeKind::Table, None) => PageKind::TableLeaf,
        (TreeKind::Table, Some(right_child)) => PageKind::TableInterior { right_child },
        (TreeKind::Index, None) => PageKind::IndexLeaf,
        (TreeKind::Index, Some(right_child)) => PageKind::IndexInterior { right_child },
    }
}

/// Stores the new content of a page, and balances the tree if necessary.
///
/// `ancestors` are the pages above it, from the root to its parent.
pub(super) fn store(
    pager: &mut Pager,
    mut ancestors: Vec<Ancestor>,
    mut draft: Draft,
) -> Result<()> {
    let levels = ancestors.len() + 1;
    while let Some(Ancestor { page, position }) = ancestors.pop() {
        let (size, capacity) = (draft.size(), draft.capacity(draft.number, pager.page_len()));
        // SQLite also accepts pages that are only one third full. A higher limit saves
        // space, but then a delete after an insert would often move the same cells back.
        if size <= capacity && size * 3 >= capacity {
            return draft.write(pager);
        }
        let parent = Draft::read(pager, page, draft.tree)?;
        draft = share_cells(pager, parent, position, draft)?;
    }
    store_root(pager, draft, levels)
}

/// Stores the root, which must stay on its page, because `sqlite_schema` has its number.
fn store_root(pager: &mut Pager, mut root: Draft, levels: usize) -> Result<()> {
    let page_len = pager.page_len();
    if root.size() > root.capacity(root.number, page_len) {
        if levels == MAX_DEPTH {
            // The change would work, but nobody could read the table after it.
            return Err(Error::Unsupported("a tree with more than 20 levels"));
        }
        // The tree grows at the top: all cells move to a new page, which is then split.
        let child = pager.allocate_page()?;
        let new_root = Draft {
            number: root.number,
            tree: root.tree,
            right_child: Some(child),
            cells: Vec::new(),
        };
        root.number = child;
        root = share_cells(pager, new_root, 0, root)?;
    }
    // The tree shrinks at the top: a root with only one child takes the child's cells.
    // On page 1, the database header can leave too little space for them.
    while let (Some(child), true) = (root.right_child, root.cells.is_empty()) {
        let content = Draft::read(pager, child, root.tree)?;
        if content.size() > content.capacity(root.number, page_len) {
            break;
        }
        pager.free_page(child)?;
        root = Draft {
            number: root.number,
            ..content
        };
    }
    root.write(pager)
}

/// Shares the cells of a child and its neighbours out over as few pages as possible.
///
/// Writes the children, and returns the parent with its new keys. It may not fit.
fn share_cells(
    pager: &mut Pager,
    mut parent: Draft,
    position: usize,
    child: Draft,
) -> Result<Draft> {
    let children = parent.cells.len() + 1;
    let count = children.min(SIBLINGS);
    let first = position.saturating_sub(1).min(children - count);
    let tree = parent.tree;
    let is_leaf = child.right_child.is_none();
    // The keys above the leaves of a table are copies, so nobody needs the old ones.
    let has_copies = is_leaf && tree == TreeKind::Table;
    let capacity = page::capacity(child.number, child.kind(), pager.page_len());

    // Collect all cells in one list, from the smallest key to the largest.
    let mut numbers = Vec::new();
    let mut cells = Vec::new();
    let mut right_child = None;
    let mut child = Some(child);
    for i in first..first + count {
        let number = parent.child(i)?;
        if number == parent.number || numbers.contains(&number) {
            return Err(Error::Corrupt("two pointers lead to the same page"));
        }
        if number == PageNo::FIRST {
            return Err(Error::Corrupt("page 1 is below another page"));
        }
        let sibling = match child.take_if(|_| i == position) {
            Some(child) => child,
            None => Draft::read(pager, number, tree)?,
        };
        if sibling.right_child.is_none() != is_leaf {
            return Err(Error::Corrupt("the leaves have different depths"));
        }
        // The key between two children becomes a normal cell of their level.
        if i > first && !has_copies {
            let mut key = parent.cells[i - 1].clone();
            match right_child {
                Some(left_child) => cell::set_left_child(&mut key, left_child),
                None => drop(key.drain(..4)), // a leaf has no children
            }
            cells.push(key);
        }
        numbers.push(number);
        cells.extend(sibling.cells);
        right_child = sibling.right_child;
    }

    let sizes: Vec<usize> = cells.iter().map(|cell| page::space_for(cell)).collect();
    let ranges = distribute(&sizes, capacity, usize::from(!has_copies));
    while numbers.len() < ranges.len() {
        numbers.push(pager.allocate_page()?);
    }
    for unused in numbers.drain(ranges.len()..) {
        pager.free_page(unused)?;
    }
    numbers.sort_unstable(); // a scan then reads the file from the start to the end

    let mut keys = Vec::new();
    for (i, (&number, range)) in numbers.iter().zip(&ranges).enumerate() {
        let mut page_right_child = right_child;
        if i + 1 < ranges.len() {
            keys.push(if has_copies {
                let last = LeafCell::parse(&cells[range.end - 1], pager.page_len())?;
                InteriorCell::new(number, last.rowid).to_bytes()
            } else {
                // The cell after the page moves up. Its child stays, as the right child.
                let next = &cells[range.end];
                if is_leaf {
                    cell::with_left_child(number, next)
                } else {
                    page_right_child = Some(cell::left_child(next)?);
                    cell::with_left_child(number, &next[4..])
                }
            });
        }
        let kind = page_kind(tree, page_right_child);
        let page = pager.change_page(number)?;
        page::write(number, page, kind, &cells[range.clone()]);
    }

    // The old keys between the children are gone. The pointer after them stays, but it
    // must lead to the last of the new pages.
    parent.cells.splice(first..first + count - 1, keys);
    parent.set_child(first + ranges.len() - 1, numbers[ranges.len() - 1]);
    Ok(parent)
}

/// Decides which cells go to which page. Every size must fit on a page.
///
/// `between` is the number of cells between two pages that move up to the parent: 0 for the
/// leaves of a table, and 1 for all other pages.
fn distribute(sizes: &[usize], capacity: usize, between: usize) -> Vec<Range<usize>> {
    // First, fill the pages from the left. This gives the smallest number of pages.
    let mut pages = Vec::new();
    let mut start = 0;
    loop {
        let mut end = start;
        let mut used = 0;
        while end < sizes.len() && used + sizes[end] <= capacity {
            used += sizes[end];
            end += 1;
        }
        pages.push(start..end);
        if end == sizes.len() {
            break;
        }
        start = end + between;
    }

    // The last page can now be almost empty, or have no cell at all. So move cells to the
    // right, as long as the right page does not become larger than the left one.
    for right in (1..pages.len()).rev() {
        let left = right - 1;
        let mut left_size: usize = sizes[pages[left].clone()].iter().sum();
        let mut right_size: usize = sizes[pages[right].clone()].iter().sum();
        loop {
            // On interior pages, the key between the two pages moves down to the right
            // page, and the last cell of the left page takes its place.
            let joins_right = sizes[pages[right].start - 1];
            let leaves_left = sizes[pages[left].end - 1];
            if right_size > 0 && right_size + joins_right > left_size - leaves_left {
                break;
            }
            pages[right].start -= 1;
            pages[left].end -= 1;
            right_size += joins_right;
            left_size -= leaves_left;
        }
    }
    pages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_are_shared_out_evenly() {
        // A page of 10 bytes gets one cell too many, and is split in the middle.
        assert_eq!(distribute(&[2; 6], 10, 0), [0..3, 3..6]);
        // The key in the middle moves up.
        assert_eq!(distribute(&[2; 7], 10, 1), [0..3, 4..7]);
        // Two pages are not enough for these sizes, although their sum is only 18.
        assert_eq!(distribute(&[6, 6, 6], 10, 0), [0..1, 1..2, 2..3]);
        // After the first pass, the last interior page has no cells.
        assert_eq!(distribute(&[2; 6], 10, 1), [0..3, 4..6]);
        assert_eq!(distribute(&[2; 5], 10, 1), vec![0..5; 1]);
        assert_eq!(distribute(&[], 10, 0), vec![0..0; 1]);
    }

    #[test]
    fn every_distribution_is_valid() {
        // All lists of up to 7 cells with sizes from 1 to 5, for a page of 10 bytes.
        for len in 0..=7_u32 {
            for code in 0..5_usize.pow(len) {
                let sizes: Vec<usize> = (0..len).map(|i| code / 5_usize.pow(i) % 5 + 1).collect();
                for between in [0, 1] {
                    let pages = distribute(&sizes, 10, between);
                    let context = format!("{sizes:?} between {between}: {pages:?}");
                    assert_eq!(pages[0].start, 0, "{context}");
                    assert_eq!(pages[pages.len() - 1].end, sizes.len(), "{context}");
                    for pair in pages.windows(2) {
                        assert_eq!(pair[0].end + between, pair[1].start, "{context}");
                    }
                    for page in &pages {
                        assert!(pages.len() == 1 || !page.is_empty(), "{context}");
                        assert!(sizes[page.clone()].iter().sum::<usize>() <= 10, "{context}");
                    }
                }
            }
        }
    }
}
