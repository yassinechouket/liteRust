//! Index trees: sorted entries, spread over many pages.
//!
//! ```text
//!                  [ (Bob, 7) | (Eve, 2) ]                interior page
//!                 /           |           \
//!   [ (Ada, 1) (Ada, 9) ] [ (Dan, 4) ] [ (Max, 3) ]       leaf pages
//! ```
//!
//! An entry has the values of the indexed columns, and then the rowid of the row. The rowid makes
//! every entry different, even if two rows have the same values.
//!
//! In a table tree, an interior page only guides the search. Here it holds entries that are
//! nowhere else. So a scan must stop on it, between the child on the left of an entry and the
//! child on the right.

use std::cmp::Ordering;

use crate::btree::balance::{self, Draft};
use crate::btree::write::{
    all_or_nothing, ancestors, create_root, free_overflow_pages, free_pages, overflow_pages,
    store_cell, write_record,
};
use crate::btree::{Level, Node, TreeKind, descend, read_record};
use crate::format::cell::{self, Payload};
use crate::format::page::{PageKind, PageNo};
use crate::format::{record, varint};
use crate::pager::{Pager, Snapshot};
use crate::value::KeyOrder;
use crate::{Error, Result, Value};

/// Walks over the entries of one index in their order.
///
/// A new cursor is not on an entry. Call [`first`](Self::first) to move it to one. Do the same
/// after an error.
#[derive(Debug)]
pub struct IndexCursor<'db> {
    /// Keeps the pages of the index as they are while the cursor exists.
    snapshot: Snapshot<'db>,
    position: IndexPosition,
}

impl<'db> IndexCursor<'db> {
    pub(crate) fn new(snapshot: Snapshot<'db>, root: PageNo) -> Self {
        Self {
            snapshot,
            position: IndexPosition::new(root),
        }
    }

    /// Returns the page where the tree starts.
    pub fn root(&self) -> PageNo {
        self.position.root
    }

    /// Moves to the first entry. Returns false if the index is empty.
    pub fn first(&mut self) -> Result<bool> {
        self.position.first(self.snapshot.pager())
    }

    /// Moves to the next entry. Returns false if there are no more entries.
    pub fn advance(&mut self) -> Result<bool> {
        self.position.advance(self.snapshot.pager())
    }

    /// Reads the values of the current entry, or `None` if the cursor is not on an entry.
    ///
    /// The last value is the rowid of the row in the table.
    pub fn entry(&self) -> Result<Option<Vec<Value>>> {
        self.position.entry(self.snapshot.pager())
    }

    /// Returns the pages from the root to the page of the current entry.
    pub fn path(&self) -> impl Iterator<Item = PageNo> {
        self.position.path.iter().map(|level| level.node.number)
    }
}

/// A place in an index tree, which is a cursor without its pager.
#[derive(Debug)]
pub(crate) struct IndexPosition {
    root: PageNo,
    /// The pages from the root to the page of the current entry.
    path: Vec<Level>,
    /// How many more pages a scan can read before it must have seen one of them twice.
    pages_left: u64,
}

impl IndexPosition {
    pub(crate) fn new(root: PageNo) -> Self {
        Self {
            root,
            path: Vec::new(),
            pages_left: 0,
        }
    }

    pub(crate) fn root(&self) -> PageNo {
        self.root
    }

    /// Moves to the first entry. Returns false if there is none.
    pub(crate) fn first(&mut self, pager: &Pager) -> Result<bool> {
        let moved = self.descend_from_root(pager, |_| Ok(0));
        self.finish_move(moved)
    }

    /// Moves to the next entry. Returns false if there are no more entries.
    pub(crate) fn advance(&mut self, pager: &Pager) -> Result<bool> {
        let Some(level) = self.path.last_mut() else {
            return Ok(false);
        };
        level.position += 1;
        // After an entry on an interior page comes everything below its next child.
        let moved = match level.node.child(level.position) {
            Ok(Some(child)) => self.descend(pager, child, |_| Ok(0)),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        self.finish_move(moved)
    }

    /// Moves to the first entry that is not before the key. Returns false if there is none.
    ///
    /// The key can have fewer values than the entries. Then many entries can be equal to it.
    /// `after` skips them.
    pub(crate) fn seek(
        &mut self,
        pager: &Pager,
        order: &KeyOrder,
        key: &[Value],
        after: bool,
    ) -> Result<bool> {
        let moved = self.descend_from_root(pager, |node| node.first_from(pager, order, key, after));
        self.finish_move(moved)
    }

    /// Finds the record of the current entry on its page, or `None` if there is no current entry.
    pub(crate) fn payload(&self) -> Result<Option<Payload<'_>>> {
        let level = self.path.last();
        level
            .map(|level| Ok(level.node.index_cell(level.position)?.payload))
            .transpose()
    }

    /// Reads the values of the current entry, or `None` if there is none.
    fn entry(&self, pager: &Pager) -> Result<Option<Vec<Value>>> {
        let level = self.path.last();
        level
            .map(|level| level.node.entry(pager, level.position))
            .transpose()
    }

    /// Leaves the current entry, and gives back the pages on the way to it.
    pub(crate) fn reset(&mut self) {
        self.path.clear();
    }

    fn descend_from_root(
        &mut self,
        pager: &Pager,
        choose: impl Fn(&Node) -> Result<usize>,
    ) -> Result<()> {
        self.reset();
        self.pages_left = pager.page_count();
        self.descend(pager, self.root, choose)
    }

    /// Goes down to a leaf. `choose` returns the position on each page.
    fn descend(
        &mut self,
        pager: &Pager,
        page: PageNo,
        choose: impl Fn(&Node) -> Result<usize>,
    ) -> Result<()> {
        let mut next = Some(page);
        while let Some(page) = next {
            // A damaged file can send us to the same page again, and the scan would not end.
            let left = self.pages_left.checked_sub(1);
            self.pages_left = left.ok_or_else(|| Error::Corrupt("an index uses a page twice"))?;
            let level = descend(&mut self.path, pager, page, TreeKind::Index)?;
            level.position = choose(&level.node)?;
            next = level.node.child(level.position)?;
        }
        Ok(())
    }

    /// Ends a move on an entry, or on none after an error. Returns false if there is none.
    fn finish_move(&mut self, moved: Result<()>) -> Result<bool> {
        if let Err(error) = moved {
            self.reset();
            return Err(error);
        }
        Ok(self.settle())
    }

    /// Goes up from the end of a page to the entry that comes next.
    ///
    /// On an interior page, the child and the entry after it have the same number.
    fn settle(&mut self) -> bool {
        while let Some(level) = self.path.last() {
            if level.position < level.node.cells() {
                return true;
            }
            self.path.pop();
        }
        false
    }
}

impl Node {
    /// Returns the first cell that is not before the key, or the number of cells.
    ///
    /// `after` also skips the cells that are equal to the key.
    fn first_from(
        &self,
        pager: &Pager,
        order: &KeyOrder,
        key: &[Value],
        after: bool,
    ) -> Result<usize> {
        let (mut low, mut high) = (0, self.cells());
        while low < high {
            let middle = usize::midpoint(low, high);
            let is_before = match self.compare(pager, middle, order, key)? {
                Ordering::Less => true,
                Ordering::Equal => after,
                Ordering::Greater => false,
            };
            if is_before {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    /// Compares an entry with a key.
    fn compare(
        &self,
        pager: &Pager,
        cell: usize,
        order: &KeyOrder,
        key: &[Value],
    ) -> Result<Ordering> {
        let record = read_record(pager, &self.index_cell(cell)?.payload)?;
        order.compare(record::values(&record)?, key)
    }

    fn entry(&self, pager: &Pager, cell: usize) -> Result<Vec<Value>> {
        record::decode(&read_record(pager, &self.index_cell(cell)?.payload)?)
    }
}

/// Creates an empty index tree and returns its root page.
pub(crate) fn create(pager: &mut Pager) -> Result<PageNo> {
    create_root(pager, PageKind::IndexLeaf)
}

/// Adds an entry. Its last value is the rowid, so no other entry is equal to it.
///
/// # Errors
///
/// After an error, all changes since the last commit are gone, or those of the current statement.
pub(crate) fn insert(
    pager: &mut Pager,
    root: PageNo,
    order: &KeyOrder,
    entry: &[Value],
) -> Result<()> {
    all_or_nothing(pager, |pager| {
        let (path, leaf) = find_leaf(pager, root, order, entry)?;
        let record = record::encode(entry);
        let mut cell = Vec::new();
        varint::write(record.len() as u64, &mut cell);
        let local_len = cell::index_local_len(record.len(), pager.page_len());
        write_record(pager, &mut cell, &record, local_len)?;
        store_cell(pager, ancestors(path), leaf, 0, cell)
    })
}

/// Deletes an entry. Returns false if there is no such entry.
///
/// # Errors
///
/// After an error, all changes since the last commit are gone, or those of the current statement.
pub(crate) fn delete(
    pager: &mut Pager,
    root: PageNo,
    order: &KeyOrder,
    entry: &[Value],
) -> Result<bool> {
    all_or_nothing(pager, |pager| {
        let mut position = IndexPosition::new(root);
        position.seek(pager, order, entry, false)?;
        if !is_at(&position, pager, order, entry)? {
            return Ok(false);
        }
        let depth = position.path.len();
        let Level { node, position: at } = &position.path[depth - 1];
        free_overflow_pages(pager, &node.index_cell(*at)?.payload)?;
        let mut draft = Draft::new(node)?;
        let at = *at;
        let Some(child) = node.child(at)? else {
            draft.cells.remove(at);
            position.path.pop();
            balance::store(pager, ancestors(position.path), draft)?;
            return Ok(true);
        };

        // The entry is between two children, so another entry must take its place. The largest
        // one of the left child is on a leaf. First copy it, and then delete the original.
        position.descend(pager, child, |node| Ok(node.cells()))?;
        let leaf = &position.path[position.path.len() - 1].node;
        let last = leaf.cells() - 1;
        let largest = leaf.entry(pager, last)?;
        draft.cells[at] = cell::with_left_child(child, leaf.whole_cell(last)?);
        position.path.truncate(depth - 1);
        balance::store(pager, ancestors(position.path), draft)?;

        // The search goes to the left of the copy, and so to the original. The copy uses the
        // same overflow pages, so they stay.
        let (path, leaf) = find_leaf(pager, root, order, &largest)?;
        let Level { node, position: at } = leaf;
        let mut draft = Draft::new(&node)?;
        if at >= node.cells() || node.compare(pager, at, order, &largest)?.is_ne() {
            return Err(Error::Corrupt("the entries of an index are out of order"));
        }
        draft.cells.remove(at);
        balance::store(pager, ancestors(path), draft)?;
        Ok(true)
    })
}

/// Frees all pages of an index.
///
/// # Errors
///
/// After an error, all changes since the last commit are gone, or those of the current statement.
pub(crate) fn drop(pager: &mut Pager, root: PageNo) -> Result<()> {
    all_or_nothing(pager, |pager| {
        let mut unused = Vec::new();
        let mut waiting = vec![root];
        while let Some(page) = waiting.pop() {
            unused.push(page);
            if unused.len() as u64 > pager.page_count() {
                return Err(Error::Corrupt("an index uses a page twice"));
            }
            let node = Node::read(pager, page, TreeKind::Index)?;
            for child in 0..node.positions() {
                waiting.extend(node.child(child)?);
            }
            for cell in 0..node.cells() {
                unused.extend(overflow_pages(pager, &node.index_cell(cell)?.payload)?);
            }
        }
        free_pages(pager, unused)
    })
}

/// Returns true if the current entry is equal to this one.
fn is_at(
    position: &IndexPosition,
    pager: &Pager,
    order: &KeyOrder,
    entry: &[Value],
) -> Result<bool> {
    let Some(level) = position.path.last() else {
        return Ok(false);
    };
    let found = level.node.compare(pager, level.position, order, entry)?;
    Ok(found.is_eq())
}

/// Finds the leaf where an entry belongs, and the pages above it.
fn find_leaf(
    pager: &Pager,
    root: PageNo,
    order: &KeyOrder,
    entry: &[Value],
) -> Result<(Vec<Level>, Level)> {
    let mut position = IndexPosition::new(root);
    position.descend_from_root(pager, |node| node.first_from(pager, order, entry, false))?;
    let mut path = position.path;
    let leaf = path.pop().expect("a path has at least the root");
    Ok((path, leaf))
}
