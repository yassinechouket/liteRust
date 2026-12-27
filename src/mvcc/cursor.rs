//! Cursors that see a tree and the changes of a transaction as one.
//!
//! Both are sorted by the same keys, so this is one step of a merge:
//!
//! ```text
//! tree:      1   2   3       5
//! changes:       2'      4   5 (deleted)
//! rows:      1   2'  3   4
//! ```
//!
//! If a key is on both sides, the change wins.

use std::cmp::Ordering;
use std::ops::Bound;
use std::rc::Rc;
use std::task::Poll;

use super::{Change, Transaction, key};
use crate::btree::{IndexPosition, Position, read_record};
use crate::format::cell::Payload;
use crate::format::page::PageNo;
use crate::format::record;
use crate::pager::Pager;
use crate::value::KeyOrder;
use crate::{Result, Value};

/// What a program reads: the pages, and the changes that are not in them yet.
#[derive(Debug, Clone, Copy)]
pub(crate) struct View<'a> {
    pub(crate) pager: &'a Pager,
    /// The transaction of a version store, if there is one.
    pub(crate) transaction: Option<&'a Transaction>,
}

/// A place in a B-tree.
pub(crate) trait TreePosition {
    fn root(&self) -> PageNo;
    fn reset(&mut self);
    fn poll_first(&mut self, pager: &Pager) -> Poll<Result<bool>>;
    fn poll_advance(&mut self, pager: &Pager) -> Poll<Result<bool>>;
    fn payload(&self) -> Result<Option<Payload<'_>>>;

    /// Writes the key of the current row to `out`. Returns false if there is no current row.
    fn read_key(&self, pager: &Pager, out: &mut Vec<u8>) -> Result<bool>;
}

impl TreePosition for Position {
    fn root(&self) -> PageNo {
        self.root()
    }

    fn reset(&mut self) {
        self.reset();
    }

    fn poll_first(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        self.poll_first(pager)
    }

    fn poll_advance(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        self.poll_advance(pager)
    }

    fn payload(&self) -> Result<Option<Payload<'_>>> {
        self.payload()
    }

    fn read_key(&self, _: &Pager, out: &mut Vec<u8>) -> Result<bool> {
        out.clear();
        if let Some(rowid) = self.rowid() {
            key::write_rowid(rowid, out);
        }
        Ok(self.rowid().is_some())
    }
}

/// A place in an index, together with the order of its entries.
#[derive(Debug)]
pub(crate) struct EntryPosition {
    position: IndexPosition,
    order: Rc<KeyOrder>,
}

impl TreePosition for EntryPosition {
    fn root(&self) -> PageNo {
        self.position.root()
    }

    fn reset(&mut self) {
        self.position.reset();
    }

    fn poll_first(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        Poll::Ready(self.position.first(pager))
    }

    fn poll_advance(&mut self, pager: &Pager) -> Poll<Result<bool>> {
        Poll::Ready(self.position.advance(pager))
    }

    fn payload(&self) -> Result<Option<Payload<'_>>> {
        self.position.payload()
    }

    fn read_key(&self, pager: &Pager, out: &mut Vec<u8>) -> Result<bool> {
        out.clear();
        let Some(payload) = self.position.payload()? else {
            return Ok(false);
        };
        let entry = record::decode(&read_record(pager, &payload)?)?;
        key::write_entry(&self.order, &entry, out);
        Ok(true)
    }
}

/// A place in a tree and in the changes of a transaction.
///
/// Without a transaction, this is only the place in the tree.
#[derive(Debug)]
pub(crate) struct Merged<P> {
    tree: P,
    /// The first change that is not before the current row, with its key.
    ///
    /// A key without a change means that there is none up to this key, and nobody has looked
    /// further.
    change: Option<(Vec<u8>, Option<Change>)>,
    /// True if the change is the current row, and not the row of the tree.
    is_on_change: bool,
    /// The key of the row in the tree. It is only here to keep its memory.
    key: Vec<u8>,
}

impl Merged<Position> {
    pub(crate) fn table(root: PageNo) -> Self {
        Self::new(Position::new(root))
    }

    /// Returns the rowid of the current row, or `None` if there is none.
    pub(crate) fn rowid(&self) -> Option<i64> {
        match self.current_change() {
            Some((key, _)) => key::to_rowid(key),
            None => self.tree.rowid(),
        }
    }

    /// Moves to the row with this rowid, or to the next one. Returns false if it is another row.
    pub(crate) fn seek(&mut self, view: View<'_>, rowid: i64) -> Result<bool> {
        self.reset();
        let is_in_tree = self.tree.seek(view.pager, rowid)?;
        let Some(transaction) = view.transaction else {
            return Ok(is_in_tree);
        };
        let key = key::of_rowid(rowid);
        self.change = transaction.next_change(self.root(), Bound::Included(&key));
        self.settle(view.pager, transaction)?;
        Ok(self.rowid() == Some(rowid))
    }

    /// Returns the largest rowid in the tree, and leaves the current row.
    ///
    /// This does not look at the changes, because the store knows about all of them.
    pub(crate) fn largest_in_tree(&mut self, pager: &Pager) -> Result<Option<i64>> {
        self.reset();
        self.tree.last(pager)?;
        Ok(self.tree.rowid())
    }
}

impl Merged<EntryPosition> {
    pub(crate) fn index(root: PageNo, order: &Rc<KeyOrder>) -> Self {
        Self::new(EntryPosition {
            position: IndexPosition::new(root),
            order: Rc::clone(order),
        })
    }

    pub(crate) fn order(&self) -> &Rc<KeyOrder> {
        &self.tree.order
    }

    /// Moves to the first entry that is not before `values`. Returns false if there is none.
    ///
    /// There can be fewer values than in an entry. `after` skips all entries that start with
    /// them.
    pub(crate) fn seek(&mut self, view: View<'_>, values: &[Value], after: bool) -> Result<bool> {
        self.reset();
        let EntryPosition { position, order } = &mut self.tree;
        let is_in_tree = position.seek(view.pager, order, values, after)?;
        let Some(transaction) = view.transaction else {
            return Ok(is_in_tree);
        };
        let start = key::of_entry(order, values);
        let start = if after {
            key::after_all(&start)
        } else {
            Some(start)
        };
        self.change =
            start.and_then(|start| transaction.next_change(self.root(), Bound::Included(&start)));
        self.settle(view.pager, transaction)
    }
}

impl<P: TreePosition> Merged<P> {
    fn new(tree: P) -> Self {
        Self {
            tree,
            change: None,
            is_on_change: false,
            key: Vec::new(),
        }
    }

    pub(crate) fn root(&self) -> PageNo {
        self.tree.root()
    }

    /// Leaves the current row.
    pub(crate) fn reset(&mut self) {
        self.tree.reset();
        self.change = None;
        self.is_on_change = false;
    }

    /// Moves to the first row. Returns false if there is none.
    ///
    /// Only a table without a transaction returns [`Poll::Pending`].
    pub(crate) fn poll_first(&mut self, view: View<'_>) -> Poll<Result<bool>> {
        match view.transaction {
            None => self.tree.poll_first(view.pager),
            Some(transaction) => Poll::Ready(self.first(view.pager, transaction)),
        }
    }

    /// Moves to the next row. Returns false if there is none. Waits like
    /// [`poll_first`](Self::poll_first).
    pub(crate) fn poll_advance(&mut self, view: View<'_>) -> Poll<Result<bool>> {
        match view.transaction {
            None => self.tree.poll_advance(view.pager),
            Some(transaction) => Poll::Ready(self.advance(view.pager, transaction)),
        }
    }

    fn first(&mut self, pager: &Pager, transaction: &Transaction) -> Result<bool> {
        self.reset();
        pager.wait_for(|| self.tree.poll_first(pager))?;
        self.change = transaction.next_change(self.root(), Bound::Unbounded);
        self.settle(pager, transaction)
    }

    fn advance(&mut self, pager: &Pager, transaction: &Transaction) -> Result<bool> {
        if self.is_on_change {
            self.skip_change(transaction);
        } else {
            pager.wait_for(|| self.tree.poll_advance(pager))?;
        }
        self.settle(pager, transaction)
    }

    fn skip_change(&mut self, transaction: &Transaction) {
        if let Some((key, _)) = &self.change {
            self.change = transaction.next_change(self.root(), Bound::Excluded(key));
        }
    }

    /// Decides which side has the current row. Returns false if both are at their end.
    fn settle(&mut self, pager: &Pager, transaction: &Transaction) -> Result<bool> {
        loop {
            let Some((key, change)) = &self.change else {
                self.is_on_change = false;
                return Ok(self.tree.payload()?.is_some());
            };
            let order = if self.tree.read_key(pager, &mut self.key)? {
                self.key.cmp(key)
            } else {
                Ordering::Greater // the tree has no more rows
            };
            match (order, change) {
                (Ordering::Less, _) | (Ordering::Equal, None) => {
                    self.is_on_change = false;
                    return Ok(true);
                }
                // The change replaces this row.
                (Ordering::Equal, Some(_)) => {
                    pager.wait_for(|| self.tree.poll_advance(pager))?;
                }
                (Ordering::Greater, Some(change)) if !change.is_deleted => {
                    self.is_on_change = true;
                    return Ok(true);
                }
                (Ordering::Greater, _) => self.skip_change(transaction),
            }
        }
    }

    fn current_change(&self) -> Option<(&[u8], &Change)> {
        let (key, change) = self.change.as_ref().filter(|_| self.is_on_change)?;
        Some((key, change.as_ref()?))
    }

    /// Returns the record of the current row, or `None` if there is none.
    pub(crate) fn payload(&self) -> Result<Option<Payload<'_>>> {
        match self.current_change() {
            Some((_, change)) => Ok(Some(Payload::complete(&change.record))),
            None => self.tree.payload(),
        }
    }
}
