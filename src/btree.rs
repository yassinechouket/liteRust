//! B-trees: sorted rows or index entries, spread over many pages.
//!
//! This is a table tree:
//!
//! ```text
//!                  [ 40 | 90 ]                interior page: rowids and children
//!                 /     |     \
//!      [ 7 | 21 | 40 ] [ 55 | 90 ] [ 91 | 120 ]     leaf pages: rows
//! ```
//!
//! An interior cell holds a child and the largest rowid that the child may hold.
//! Rowids above the last cell are in the right child. [`IndexCursor`] shows an index tree.

mod balance;
mod index;
mod load;
mod write;

pub use index::IndexCursor;
pub(crate) use index::{
    IndexPosition, create as create_index, delete as delete_entry, drop as drop_index,
    insert as insert_entry,
};
pub(crate) use load::IndexLoader;
pub use write::{create, delete, insert};

use std::borrow::Cow;
use std::task::{Poll, ready};

use crate::format::cell::{self, IndexCell, InteriorCell, LeafCell, Payload};
use crate::format::page::{PageHeader, PageKind, PageNo};
use crate::pager::{Page, Pager, Snapshot};
use crate::{Error, Result};

/// The deepest tree that we follow, as in SQLite and Turso.
///
/// Real trees have 1 to 5 levels. With only three children on each page, 20 levels
/// already need a billion leaves. A deeper path means that a damaged page points
/// back to a page above it.
const MAX_DEPTH: usize = 20;

/// Walks over the rows of one table in rowid order.
///
/// A new cursor is not on a row. Call [`first`](Self::first) or
/// [`seek`](Self::seek) to move it to one. Do the same after an error.
#[derive(Debug)]
pub struct TableCursor<'db> {
    pager: &'db Pager,
    position: Position,
    /// Keeps the pages of the table as they are while the cursor exists.
    _snapshot: Option<Snapshot<'db>>,
}

/// A place in a table tree, which is a cursor without its pager.
///
/// Because it does not borrow the pager, the machine can change a table between two reads. The
/// place then has no meaning any more, so the machine calls [`reset`](Self::reset) before.
#[derive(Debug)]
pub(crate) struct Position {
    root: PageNo,
    /// The pages from the root to the current leaf, with the position in each.
    path: Vec<Level>,
    /// The rowid of the current row, or `None` if the cursor is not on a row.
    rowid: Option<i64>,
    step: Step,
}

/// Where a move to the next row goes on after it has waited for a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// No move is under way.
    Rest,
    /// The scan starts, and it needs the root page.
    Root,
    /// The path is right, and the next row is the first one after it. Its rowid must be larger
    /// than `previous`.
    Settle { previous: Option<i64> },
}

#[derive(Debug)]
struct Level {
    node: Node,
    /// The current row or entry on a leaf, or the current child on an interior page.
    position: usize,
}

/// What a tree stores. All pages of a tree have the same kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TreeKind {
    Table,
    Index,
}

impl<'db> TableCursor<'db> {
    /// Creates a cursor for the table whose tree starts at `root`.
    ///
    /// The caller needs a [`Snapshot`] if other connections can change the table.
    pub fn new(pager: &'db Pager, root: PageNo) -> Self {
        Self {
            pager,
            position: Position::new(root),
            _snapshot: None,
        }
    }

    /// Creates a cursor that keeps its snapshot.
    pub(crate) fn with_snapshot(snapshot: Snapshot<'db>, root: PageNo) -> Self {
        Self {
            pager: snapshot.pager(),
            position: Position::new(root),
            _snapshot: Some(snapshot),
        }
    }

    /// Returns the page where the tree starts.
    pub fn root(&self) -> PageNo {
        self.position.root
    }

    /// Moves to the first row. Returns false if the table is empty.
    pub fn first(&mut self) -> Result<bool> {
        self.pager.wait_for(|| self.position.poll_first(self.pager))
    }

    /// Moves to the next row. Returns false if there are no more rows.
    pub fn advance(&mut self) -> Result<bool> {
        self.pager
            .wait_for(|| self.position.poll_advance(self.pager))
    }

    /// Moves to the row with this rowid. Returns false if there is no such row.
    ///
    /// Without such a row, the cursor moves to the row with the next larger rowid,
    /// or to no row if all rowids are smaller.
    pub fn seek(&mut self, rowid: i64) -> Result<bool> {
        self.position.seek(self.pager, rowid)
    }

    /// Returns the rowid of the current row, or `None` if the cursor is not on a row.
    pub fn rowid(&self) -> Option<i64> {
        self.position.rowid
    }

    /// Reads the record of the current row, or `None` if the cursor is not on a row.
    pub fn record(&self) -> Result<Option<Vec<u8>>> {
        let payload = self.position.payload()?;
        payload
            .map(|payload| Ok(read_record(self.pager, &payload)?.into_owned()))
            .transpose()
    }

    /// Returns the pages from the root to the leaf of the current row.
    pub fn path(&self) -> impl Iterator<Item = PageNo> {
        self.position.path.iter().map(|level| level.node.number)
    }
}

impl Position {
    pub(crate) fn new(root: PageNo) -> Self {
        Self {
            root,
            path: Vec::new(),
            rowid: None,
            step: Step::Rest,
        }
    }

    pub(crate) fn root(&self) -> PageNo {
        self.root
    }

    pub(crate) fn rowid(&self) -> Option<i64> {
        self.rowid
    }

    /// Moves to the first row. Returns false if the table is empty.
    ///
    /// After [`Poll::Pending`], the same call goes on where this one has stopped.
    pub(crate) fn poll_first(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        if self.step == Step::Rest {
            self.reset();
            self.step = Step::Root;
        }
        self.go_on(pager)
    }

    /// Moves to the next row. Returns false if there are no more rows.
    ///
    /// After [`Poll::Pending`], the same call goes on where this one has stopped.
    pub(crate) fn poll_advance(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        if self.step == Step::Rest {
            let previous = self.rowid.take();
            let (Some(leaf), Some(_)) = (self.path.last_mut(), previous) else {
                return Poll::Ready(Ok(false));
            };
            leaf.position += 1;
            self.step = Step::Settle { previous };
        }
        self.go_on(pager)
    }

    fn go_on(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        let result = ready!(self.poll_step(pager));
        self.step = Step::Rest; // also after an error
        Poll::Ready(result)
    }

    fn poll_step(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        if self.step == Step::Root {
            let page = ready!(pager.poll_page(self.root))?;
            enter(&mut self.path, self.root, page, TreeKind::Table)?;
            self.step = Step::Settle { previous: None };
        }
        let Step::Settle { previous } = self.step else {
            unreachable!("both moves start with a step");
        };
        self.settle(pager, previous)
    }

    /// Moves to the last row. Returns false if the table is empty.
    pub(crate) fn last(&mut self, pager: &Pager) -> Result<bool> {
        self.reset();
        let mut next = Some(self.root);
        while let Some(page) = next {
            let level = self.descend(pager, page)?;
            let Some(last) = level.node.positions().checked_sub(1) else {
                return Ok(false);
            };
            level.position = last;
            next = level.node.child(last)?;
        }
        let leaf = self.path.last().expect("a path has at least the root");
        self.rowid = Some(leaf.node.rowid(leaf.position)?);
        Ok(true)
    }

    pub(crate) fn seek(&mut self, pager: &Pager, rowid: i64) -> Result<bool> {
        self.descend_to_leaf(pager, rowid)?;
        // Every row from here on must have at least this rowid.
        pager.wait_for(|| self.settle(pager, rowid.checked_sub(1)))?;
        Ok(self.rowid == Some(rowid))
    }

    /// Finds the record of the current row on its page, or `None` if there is no current row.
    pub(crate) fn payload(&self) -> Result<Option<Payload<'_>>> {
        let (Some(leaf), Some(_)) = (self.path.last(), self.rowid) else {
            return Ok(None);
        };
        Ok(Some(leaf.node.leaf_cell(leaf.position)?.payload))
    }

    /// Leaves the current row, and gives back the pages on the way to it.
    pub(crate) fn reset(&mut self) {
        self.path.clear();
        self.rowid = None;
        self.step = Step::Rest;
    }

    /// Goes to the leaf for a rowid, and there to the first row that is not smaller.
    ///
    /// The position can also be after the last row of the leaf.
    fn descend_to_leaf(&mut self, pager: &Pager, rowid: i64) -> Result<()> {
        self.reset();
        let mut next = Some(self.root);
        while let Some(page) = next {
            let level = self.descend(pager, page)?;
            level.position = level.node.lower_bound(rowid)?;
            next = level.node.child(level.position)?;
        }
        Ok(())
    }

    /// Reads a page and adds it to the end of the path, at its first position.
    fn descend(&mut self, pager: &Pager, page: PageNo) -> Result<&mut Level> {
        descend(&mut self.path, pager, page, TreeKind::Table)
    }

    /// Moves forward from any position to the nearest row.
    ///
    /// Each turn of the loop does one of three things. It stops on a row, goes
    /// down to a child, or goes up because the current page has nothing left.
    ///
    /// If the child is not here yet, nothing has changed since the start of the turn. So the
    /// next call finds the same child.
    fn settle(&mut self, pager: &Pager, previous: Option<i64>) -> Poll<Result<bool>> {
        while let Some(level) = self.path.last() {
            if level.position == level.node.positions() {
                self.path.pop();
                if let Some(parent) = self.path.last_mut() {
                    parent.position += 1;
                }
            } else if let Some(child) = level.node.child(level.position)? {
                let page = ready!(pager.poll_page(child))?;
                enter(&mut self.path, child, page, TreeKind::Table)?;
            } else {
                let rowid = level.node.rowid(level.position)?;
                // A damaged file can send us to the same page again. The rowids
                // then stop growing, so this check also ends endless scans.
                if previous.is_some_and(|previous| rowid <= previous) {
                    return Poll::Ready(Err(Error::Corrupt("rowids are out of order")));
                }
                self.rowid = Some(rowid);
                return Poll::Ready(Ok(true));
            }
        }
        Poll::Ready(Ok(false))
    }
}

/// Reads a page and adds it to the end of a path, at its first position.
fn descend<'a>(
    path: &'a mut Vec<Level>,
    pager: &Pager,
    page: PageNo,
    kind: TreeKind,
) -> Result<&'a mut Level> {
    enter(path, page, pager.read_page(page)?, kind)
}

/// Adds a page to the end of a path, at its first position.
fn enter(path: &mut Vec<Level>, number: PageNo, page: Page, kind: TreeKind) -> Result<&mut Level> {
    if path.len() == MAX_DEPTH {
        return Err(Error::Corrupt("a tree is too deep"));
    }
    let node = Node::parse(number, page, kind)?;
    if node.cells() == 0 && !path.is_empty() {
        return Err(Error::Corrupt("a page below the root is empty"));
    }
    path.push(Level { node, position: 0 });
    Ok(path.last_mut().expect("a level was just pushed"))
}

impl Level {
    /// Returns true if this is a leaf, and its current row has this rowid.
    fn has_row(&self, rowid: i64) -> Result<bool> {
        Ok(self.position < self.node.cells() && self.node.rowid(self.position)? == rowid)
    }
}

/// One page of a tree.
#[derive(Debug)]
struct Node {
    number: PageNo,
    header: PageHeader,
    bytes: Page,
}

impl Node {
    fn read(pager: &Pager, number: PageNo, kind: TreeKind) -> Result<Self> {
        Self::parse(number, pager.read_page(number)?, kind)
    }

    fn parse(number: PageNo, bytes: Page, kind: TreeKind) -> Result<Self> {
        let header = PageHeader::parse(number, &bytes)?;
        match (kind, header.kind.is_table()) {
            (TreeKind::Table, true) | (TreeKind::Index, false) => {}
            (TreeKind::Table, false) => {
                return Err(Error::Corrupt("a table tree contains an index page"));
            }
            (TreeKind::Index, true) => {
                return Err(Error::Corrupt("an index tree contains a table page"));
            }
        }
        Ok(Self {
            number,
            header,
            bytes,
        })
    }

    fn cells(&self) -> usize {
        self.header.cell_count.into()
    }

    /// Returns the child for keys above the last cell, or `None` on a leaf.
    fn right_child(&self) -> Option<PageNo> {
        match self.header.kind {
            PageKind::TableInterior { right_child } | PageKind::IndexInterior { right_child } => {
                Some(right_child)
            }
            PageKind::TableLeaf | PageKind::IndexLeaf => None,
        }
    }

    /// Returns how many rows a leaf has, or how many children an interior page has.
    fn positions(&self) -> usize {
        self.cells() + usize::from(self.right_child().is_some())
    }

    /// Returns the child at `position`, or `None` on a leaf.
    fn child(&self, position: usize) -> Result<Option<PageNo>> {
        match self.right_child() {
            None => Ok(None),
            Some(right_child) if position == self.cells() => Ok(Some(right_child)),
            Some(_) => cell::left_child(self.cell_bytes(position)?).map(Some),
        }
    }

    fn rowid(&self, cell: usize) -> Result<i64> {
        match self.right_child() {
            None => Ok(self.leaf_cell(cell)?.rowid),
            Some(_) => Ok(self.interior_cell(cell)?.rowid),
        }
    }

    /// Returns the first cell whose rowid is not smaller than `rowid`.
    ///
    /// If there is no such cell, returns the number of cells. On an interior page,
    /// that is the position of the right child, which is where the search continues.
    fn lower_bound(&self, rowid: i64) -> Result<usize> {
        let (mut low, mut high) = (0, self.cells());
        while low < high {
            let middle = usize::midpoint(low, high);
            if self.rowid(middle)? < rowid {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Ok(low)
    }

    fn leaf_cell(&self, index: usize) -> Result<LeafCell<'_>> {
        LeafCell::parse(self.cell_bytes(index)?, self.bytes.len())
    }

    fn interior_cell(&self, index: usize) -> Result<InteriorCell> {
        InteriorCell::parse(self.cell_bytes(index)?)
    }

    fn index_cell(&self, index: usize) -> Result<IndexCell<'_>> {
        let child_len = if self.right_child().is_some() { 4 } else { 0 };
        IndexCell::parse(self.cell_bytes(index)?, child_len, self.bytes.len())
    }

    /// Returns the bytes of a cell.
    fn whole_cell(&self, index: usize) -> Result<&[u8]> {
        let size = match self.header.kind {
            PageKind::TableLeaf => self.leaf_cell(index)?.size,
            PageKind::TableInterior { .. } => self.interior_cell(index)?.size,
            PageKind::IndexLeaf | PageKind::IndexInterior { .. } => self.index_cell(index)?.size,
        };
        self.cell_bytes(index)?
            .get(..size)
            .ok_or_else(|| Error::Corrupt("a cell ends after the end of the page"))
    }

    /// Returns the bytes from the start of a cell to the end of the page.
    fn cell_bytes(&self, index: usize) -> Result<&[u8]> {
        let at = self.header.cell_pointers_start + 2 * index;
        let offset = u16::from_be_bytes([self.bytes[at], self.bytes[at + 1]]);
        if u32::from(offset) < self.header.content_start {
            return Err(Error::Corrupt("a cell starts before the cell area"));
        }
        self.bytes
            .get(offset.into()..)
            .ok_or_else(|| Error::Corrupt("a cell starts after the end of the page"))
    }
}

/// Without this check, a small file with a loop of pages could use 2 GB of memory.
fn check_record_len(pager: &Pager, payload: &Payload<'_>) -> Result<()> {
    if payload.record_len as u64 > pager.page_count() * u64::from(pager.header().page_size.get()) {
        return Err(Error::Corrupt("a record is larger than the file"));
    }
    Ok(())
}

/// Joins the parts of a record that are in the cell and on overflow pages.
///
/// Most records have only one part. They stay on their page, without a copy.
pub(crate) fn read_record<'page>(
    pager: &Pager,
    payload: &Payload<'page>,
) -> Result<Cow<'page, [u8]>> {
    if payload.first_overflow_page.is_none() {
        return Ok(Cow::Borrowed(payload.local));
    }
    let mut record = LongRecord::new(pager, payload)?;
    pager.wait_for(|| record.poll(pager))?;
    Ok(Cow::Owned(record.bytes))
}

/// A record whose parts come in one after the other from overflow pages.
#[derive(Debug)]
pub(crate) struct LongRecord {
    bytes: Vec<u8>,
    /// The length of the whole record.
    len: usize,
    next: Option<PageNo>,
}

impl LongRecord {
    pub(crate) fn new(pager: &Pager, payload: &Payload<'_>) -> Result<Self> {
        check_record_len(pager, payload)?;
        Ok(Self {
            bytes: payload.local.to_vec(),
            len: payload.record_len,
            next: payload.first_overflow_page,
        })
    }

    /// Reads the missing parts. Each of them can need a wait.
    pub(crate) fn poll(&mut self, pager: &Pager) -> Poll<Result<()>> {
        while self.bytes.len() < self.len {
            let number = self
                .next
                .ok_or_else(|| Error::Corrupt("a chain of overflow pages ends too early"))?;
            let page = ready!(pager.poll_page(number))?;
            let (link, content) = page
                .split_first_chunk()
                .expect("a page has at least 480 bytes");
            let missing = self.len - self.bytes.len();
            self.bytes
                .extend_from_slice(&content[..missing.min(content.len())]);
            self.next = PageNo::new(u32::from_be_bytes(*link));
        }
        Poll::Ready(Ok(()))
    }

    /// Returns the parts that are already here.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
