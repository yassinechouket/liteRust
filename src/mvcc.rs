//! Many writers at the same time, with several versions of each row.
//!
//! This is multi-version concurrency control, or MVCC for short. The B-trees stay as they are,
//! and new versions of rows live in memory, in a [`VersionStore`]. All connections share it:
//!
//! ```text
//!   connection A        connection B        connection C
//!   own changes         own changes         own changes          only visible to their owner
//!        └───────────────────┼───────────────────┘
//!                            │ COMMIT
//!                      version store                             in memory
//!                       │         │
//!             now       │         │  later, for many commits together
//!                    row log   B-trees                           on the disk
//! ```
//!
//! Each commit has a number, which is its time. A transaction sees the commits up to the time of
//! its start, so its view never changes. This is a snapshot. At `COMMIT`, the store looks for a
//! newer version of each changed row. If there is one, somebody else was faster, and the
//! transaction fails. Nobody ever waits for a row.
//!
//! The design is called Hekaton. Turso uses it too.

mod connection;
mod cursor;
mod key;
mod log;
#[cfg(test)]
mod tests;

pub(crate) use connection::{Connection, recover};
pub(crate) use cursor::{EntryPosition, Merged, View};

use std::collections::{BTreeMap, BTreeSet};
use std::mem;
use std::ops::Bound;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;

use crate::format::page::PageNo;
use crate::format::record;
use crate::io::File;
use crate::value::KeyOrder;
use crate::{Error, Result, Value};
use log::End;

/// The newest versions of rows, which many connections share.
///
/// Give the same store to [`Database::open_shared`](crate::Database::open_shared) for every
/// connection to one database. Then their transactions can change rows at the same time.
///
/// # Examples
///
/// ```no_run
/// use std::sync::Arc;
/// use literust::{Database, Error, VersionStore};
///
/// let store = Arc::new(VersionStore::default());
/// let mut ada = Database::open_shared("bank.db", &store)?;
/// let mut linus = Database::open_shared("bank.db", &store)?;
///
/// ada.execute("BEGIN CONCURRENT; UPDATE accounts SET money = 10 WHERE id = 1")?;
/// linus.execute("BEGIN CONCURRENT; UPDATE accounts SET money = 20 WHERE id = 2")?;
/// ada.execute("COMMIT")?;
/// linus.execute("COMMIT")?; // another row, so there is no conflict
/// # Ok::<(), Error>(())
/// ```
#[derive(Debug, Default)]
pub struct VersionStore {
    state: Mutex<State>,
    /// Wakes everybody who waits for the disk, or for the end of somebody else's turn.
    changed: Condvar,
}

/// A search for the next change looks at this many rows, and then gives back the lock.
const SEARCH_STEPS: usize = 16;

/// What happens to a row or to an index entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Change {
    /// The new content. For a deleted index entry, this is the old one, which is needed to find
    /// it in the tree.
    record: Arc<[u8]>,
    is_deleted: bool,
}

/// The changes in each tree, in the order of their keys.
type Changes = BTreeMap<PageNo, BTreeMap<Vec<u8>, Change>>;

/// One version of a row. It ends when the next one begins.
#[derive(Debug)]
struct Version {
    /// The time of the commit that has created it.
    begin: u64,
    change: Change,
}

#[derive(Debug, Default)]
struct State {
    /// The versions of each row, from the oldest to the newest.
    trees: BTreeMap<PageNo, BTreeMap<Vec<u8>, Vec<Version>>>,
    /// All commits up to this time are safe on the disk. New transactions see them.
    now: u64,
    /// The time of the newest commit. It can still be on its way to the disk.
    last: u64,
    /// The B-trees have all commits up to this time.
    merged: u64,
    /// When somebody has last changed the B-trees without the store, as `CREATE TABLE` does.
    exclusive: u64,
    /// The running transactions. Later ones have larger numbers.
    active: BTreeMap<u64, Start>,
    next_number: u64,
    /// The largest rowid that somebody has got for a new row, for each table.
    rowids: BTreeMap<PageNo, i64>,
    /// Transactions that wait for the disk, with the bytes for the log.
    queue: Vec<Vec<u8>>,
    /// The place of the first transaction in the log. It also says which log this is.
    log_start: End,
    log_end: End,
    turn: Turn,
    connections: usize,
    /// A write has failed, so nobody knows what is in the files.
    is_lost: bool,
}

/// What a transaction can see.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Start {
    /// The commits up to this time.
    time: u64,
    /// Its snapshot of the B-trees has the commits up to this time.
    merged: u64,
}

/// Who works with the files. Only one connection can do that at a time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Turn {
    #[default]
    Nobody,
    /// Somebody writes transactions into the row log.
    Log,
    /// Somebody changes the B-trees. Nobody can start or commit until this is over.
    Trees,
    /// A transaction changes the B-trees without the store. It can last long, so others do not
    /// wait for it. They can still read.
    Exclusive,
}

/// The right to work with the files. It ends when this value goes away.
#[derive(Debug)]
struct TurnGuard<'a> {
    store: &'a VersionStore,
    /// True if a panic has already begun, and this thread only closes its connection.
    was_panicking: bool,
}

/// A running transaction.
///
/// Its changes stay here until `COMMIT`. So others cannot see them, and a rollback only has to
/// forget them.
#[derive(Debug)]
pub(crate) struct Transaction {
    store: Arc<VersionStore>,
    number: u64,
    start: Start,
    changes: Changes,
    /// The indexes where two entries must not have the same values.
    unique: BTreeSet<PageNo>,
    /// What the current statement has replaced in `changes`.
    replaced: Vec<(PageNo, Vec<u8>, Option<Change>)>,
}

impl VersionStore {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("no thread panics with this lock")
    }

    /// Waits as long as `is_blocked` returns true.
    fn wait_while(&self, is_blocked: impl Fn(&State) -> bool) -> MutexGuard<'_, State> {
        let state = self
            .changed
            .wait_while(self.lock(), |state| is_blocked(state));
        state.expect("no thread panics with this lock")
    }

    /// Starts a transaction that sees all commits up to now.
    fn begin(self: &Arc<Self>) -> Result<Transaction> {
        let mut state = self.wait_while(|state| state.turn == Turn::Trees);
        state.check_usable()?;
        let start = Start {
            time: state.now,
            merged: state.merged,
        };
        let number = state.next_number;
        state.next_number += 1;
        state.active.insert(number, start);
        drop(state);
        Ok(Transaction {
            store: Arc::clone(self),
            number,
            start,
            changes: Changes::new(),
            unique: BTreeSet::new(),
            replaced: Vec::new(),
        })
    }

    /// Makes the changes of a transaction visible for all that start later.
    ///
    /// When this function returns, the changes survive a crash.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Conflict`] if somebody else has changed the same row since the start of
    /// the transaction, and [`Error::Locked`] during an exclusive transaction. The changes of
    /// `transaction` are then still there.
    fn commit(&self, transaction: &mut Transaction, log: &mut dyn File) -> Result<()> {
        if transaction.changes.is_empty() {
            return Ok(());
        }
        let bytes = log::encode(&transaction.changes);
        let mut state = self.wait_while(|state| state.turn == Turn::Trees);
        state.check_usable()?;
        if state.turn == Turn::Exclusive {
            return Err(Error::Locked);
        }
        if let Some(time) = state.find_conflict(transaction)? {
            // The caller will start again. It would only fail again if it did not see the version
            // that was faster, so we wait until this one is safe.
            drop(state);
            drop(self.wait_while(|state| state.now < time && !state.is_lost));
            return Err(Error::Conflict);
        }
        let time = state.add_versions(transaction);
        state.queue.push(bytes);

        // The first one who comes here writes for all others in the queue, with only one sync.
        // This is called a group commit. The others wait, and then all of them are done.
        while state.now < time {
            state.check_usable()?;
            if state.turn == Turn::Nobody {
                state.turn = Turn::Log;
                drop(state);
                TurnGuard::new(self).write_queue(log)?;
                state = self.lock();
            } else {
                state = self
                    .changed
                    .wait(state)
                    .expect("no thread panics with this lock");
            }
        }
        Ok(())
    }

    /// Waits for the right to change the B-trees.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Locked`] during an exclusive transaction.
    fn take_turn(&self) -> Result<TurnGuard<'_>> {
        let mut state = self.wait_while(|state| matches!(state.turn, Turn::Log | Turn::Trees));
        if state.turn == Turn::Exclusive {
            return Err(Error::Locked);
        }
        state.turn = Turn::Trees;
        Ok(TurnGuard::new(self))
    }

    /// Counts a connection out, and gives it a last turn.
    ///
    /// During an exclusive transaction of another connection, there is no turn. This one is then
    /// not the last. The other one must see the new count when it leaves, so this is one step.
    fn count_out(&self) -> Option<TurnGuard<'_>> {
        let mut state = self.wait_while(|state| matches!(state.turn, Turn::Log | Turn::Trees));
        state.connections -= 1;
        if state.turn == Turn::Exclusive {
            return None;
        }
        state.turn = Turn::Trees;
        Some(TurnGuard::new(self))
    }

    /// Goes on with an exclusive transaction that is about to end.
    fn end_exclusive(&self) -> TurnGuard<'_> {
        self.lock().turn = Turn::Trees;
        TurnGuard::new(self)
    }
}

impl<'a> TurnGuard<'a> {
    fn new(store: &'a VersionStore) -> Self {
        Self {
            store,
            was_panicking: thread::panicking(),
        }
    }

    /// Writes all waiting transactions into the log.
    fn write_queue(&self, log: &mut dyn File) -> Result<()> {
        let mut state = self.store.lock();
        let queue = mem::take(&mut state.queue);
        let (time, end) = (state.last, state.log_end);
        // New transactions can join the queue while the disk works. They are for the next write.
        drop(state);
        if queue.is_empty() {
            return Ok(());
        }
        let (bytes, new_end) = log::seal(&queue, end);
        let result = log.write_at(end.offset, &bytes).and_then(|()| log.sync());
        let mut state = self.store.lock();
        match &result {
            Ok(()) => {
                state.now = time;
                state.log_end = new_end;
            }
            Err(_) => state.is_lost = true,
        }
        Ok(result?)
    }

    /// Notes that the B-trees now have all commits.
    fn set_merged(&self) {
        let mut state = self.store.lock();
        state.merged = state.now;
        state.forget_old_versions();
    }

    /// Notes that an exclusive transaction has changed the B-trees.
    ///
    /// It counts as a commit that has changed every row, so older transactions cannot commit.
    fn set_exclusive_commit(&self) {
        let mut state = self.store.lock();
        state.last += 1;
        state.now = state.last;
        state.exclusive = state.last;
        state.merged = state.last;
        state.forget_old_versions();
    }

    /// Lets a transaction change the B-trees without the store, until it takes its turn back.
    fn make_exclusive(self) {
        self.store.lock().turn = Turn::Exclusive;
        // Readers can go on now, and a commit gets its error.
        self.store.changed.notify_all();
        mem::forget(self);
    }
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.store.lock();
        state.turn = Turn::Nobody;
        // Only a bug in a disk can start a panic here, and nobody knows how far the write came.
        state.is_lost |= thread::panicking() && !self.was_panicking;
        self.store.changed.notify_all();
    }
}

impl State {
    fn check_usable(&self) -> Result<()> {
        if self.is_lost {
            return Err(Error::must_open_again());
        }
        Ok(())
    }

    /// Returns the time of a commit that was faster, or `None` if there is no conflict.
    ///
    /// The first one who commits a change of a row wins. The others would overwrite a version
    /// that they have not seen.
    fn find_conflict(&self, transaction: &Transaction) -> Result<Option<u64>> {
        let start = transaction.start.time;
        if start < self.exclusive {
            return Ok(Some(self.exclusive));
        }
        for (root, changes) in &transaction.changes {
            let Some(tree) = self.trees.get(root) else {
                continue;
            };
            for (key, change) in changes {
                let newer = tree.get(key).and_then(|versions| versions.last());
                if let Some(version) = newer.filter(|version| version.begin > start) {
                    return Ok(Some(version.begin));
                }
                if change.is_deleted
                    || !transaction.unique.contains(root)
                    || record::decode(&change.record)?.contains(&Value::Null)
                {
                    continue;
                }
                // Two new entries with the same values have different rowids, and so different
                // keys. Neither of the two transactions could see the entry of the other one.
                let values = key::without_rowid(key);
                let entries = tree.range::<[u8], _>((Bound::Included(values), Bound::Unbounded));
                let double = entries
                    .take_while(|(key, _)| key.starts_with(values))
                    .filter_map(|(_, versions)| versions.last())
                    .find(|version| version.begin > start && !version.change.is_deleted);
                if let Some(version) = double {
                    return Ok(Some(version.begin));
                }
            }
        }
        Ok(None)
    }

    /// Adds a new version of each changed row, and returns its time.
    ///
    /// Nobody can see the versions before the clock has the same time.
    fn add_versions(&mut self, transaction: &mut Transaction) -> u64 {
        self.last += 1;
        let begin = self.last;
        self.end(transaction.number);
        let oldest = self.oldest();
        for (root, changes) in mem::take(&mut transaction.changes) {
            let tree = self.trees.entry(root).or_default();
            for (key, change) in changes {
                let versions = tree.entry(key).or_default();
                forget_old(versions, oldest);
                versions.push(Version { begin, change });
            }
        }
        begin
    }

    /// Forgets a running transaction, and the versions that only this one needed.
    fn end(&mut self, number: u64) {
        let before = self.oldest().merged;
        self.active.remove(&number);
        // To look at all versions takes long. After each merge, this can only happen once for
        // each older transaction. All others end without it.
        if self.oldest().merged > before {
            self.forget_old_versions();
        }
    }

    /// Returns what the oldest transaction sees. No other one needs older versions.
    fn oldest(&self) -> Start {
        let oldest = self.active.first_key_value();
        oldest.map_or(
            Start {
                time: self.now,
                merged: self.merged,
            },
            |(_, start)| *start,
        )
    }

    fn forget_old_versions(&mut self) {
        let oldest = self.oldest();
        for tree in self.trees.values_mut() {
            tree.retain(|_, versions| {
                forget_old(versions, oldest);
                !versions.is_empty()
            });
        }
    }

    /// Returns the newest change of each row that the B-trees do not have yet.
    fn unmerged(&self) -> Changes {
        let mut changes = Changes::new();
        for (root, tree) in &self.trees {
            let newest = tree.iter().filter_map(|(key, versions)| {
                let version = versions.last()?;
                (version.begin > self.merged).then(|| (key.clone(), version.change.clone()))
            });
            let newest: BTreeMap<_, _> = newest.collect();
            if !newest.is_empty() {
                changes.insert(*root, newest);
            }
        }
        changes
    }
}

/// Removes the versions that no transaction can see any more.
fn forget_old(versions: &mut Vec<Version>, oldest: Start) {
    // The oldest transaction sees the last version before its start, and later ones see that
    // version or a newer one.
    let visible = versions.partition_point(|version| version.begin <= oldest.time);
    versions.drain(..visible.saturating_sub(1));
    // If this version is in the B-trees that the oldest transaction sees, all of them find it
    // there.
    if versions
        .first()
        .is_some_and(|version| version.begin <= oldest.merged)
    {
        versions.remove(0);
    }
}

impl Transaction {
    /// Returns true if the B-trees have not changed since the start.
    ///
    /// The snapshot of the pages is a bit younger than the transaction. Both must fit together.
    fn has_right_trees(&self) -> bool {
        let state = self.store.lock();
        state.turn != Turn::Trees && state.merged == self.start.merged
    }

    /// Finds the first change of a tree from a key on that this transaction can see.
    ///
    /// A store can have thousands of rows in a line that this transaction cannot see. The search
    /// then stops at one of them, and returns its key without a change. The caller knows whether
    /// it needs a change after this key at all.
    fn next_change(&self, root: PageNo, from: Bound<&[u8]>) -> Option<(Vec<u8>, Option<Change>)> {
        let range = (from, Bound::Unbounded);
        let own = self.changes.get(&root);
        let own = own.and_then(|changes| changes.range::<[u8], _>(range).next());

        let state = self.store.lock();
        let tree = state.trees.get(&root).into_iter();
        let rows = tree.flat_map(|tree| tree.range::<[u8], _>(range));
        let mut stored = None;
        for (key, versions) in rows.take(SEARCH_STEPS) {
            let mut versions = versions.iter().rev();
            let version = versions.find(|version| version.begin <= self.start.time);
            // Otherwise, the B-tree has this version, or even a newer one.
            let version = version.filter(|version| version.begin > self.start.merged);
            stored = Some((key, version.map(|version| &version.change)));
            if version.is_some() {
                break;
            }
        }
        let next = match (own, stored) {
            (Some(own), Some(stored)) if stored.0 < own.0 => stored,
            (Some((key, change)), _) => (key, Some(change)),
            (None, stored) => stored?,
        };
        Some((next.0.clone(), next.1.cloned()))
    }

    fn change(&mut self, root: PageNo, key: Vec<u8>, change: Change) {
        let changes = self.changes.entry(root).or_default();
        let old = changes.insert(key.clone(), change);
        self.replaced.push((root, key, old));
    }

    /// Adds a row, or replaces the one with the same rowid.
    pub(crate) fn insert(&mut self, root: PageNo, rowid: i64, record: Vec<u8>) {
        let change = Change {
            record: record.into(),
            is_deleted: false,
        };
        self.change(root, key::of_rowid(rowid), change);
    }

    /// Deletes a row.
    pub(crate) fn delete(&mut self, root: PageNo, rowid: i64) {
        let change = Change {
            record: Arc::default(),
            is_deleted: true,
        };
        self.change(root, key::of_rowid(rowid), change);
    }

    /// Adds an index entry.
    pub(crate) fn insert_entry(&mut self, root: PageNo, order: &KeyOrder, entry: &[Value]) {
        self.change_entry(root, order, entry, false);
    }

    /// Deletes an index entry.
    pub(crate) fn delete_entry(&mut self, root: PageNo, order: &KeyOrder, entry: &[Value]) {
        self.change_entry(root, order, entry, true);
    }

    fn change_entry(&mut self, root: PageNo, order: &KeyOrder, entry: &[Value], is_deleted: bool) {
        let change = Change {
            record: record::encode(entry).into(),
            is_deleted,
        };
        self.change(root, key::of_entry(order, entry), change);
    }

    /// Notes that an index must not have two entries with the same values.
    ///
    /// The program has only compared a new entry with those that it can see. `COMMIT` must
    /// compare it with those of the others.
    pub(crate) fn set_unique(&mut self, root: PageNo) {
        self.unique.insert(root);
    }

    /// Returns a rowid for a new row that no other transaction gets, or `None` if there is none.
    ///
    /// Without this, two transactions that add a row would choose the same rowid, and one of them
    /// would fail. The price are gaps after a rollback.
    pub(crate) fn new_rowid(&self, root: PageNo, largest_in_tree: Option<i64>) -> Option<i64> {
        fn last<T>(tree: Option<&BTreeMap<Vec<u8>, T>>) -> Option<i64> {
            key::to_rowid(tree?.last_key_value()?.0)
        }
        let mut state = self.store.lock();
        let largest = largest_in_tree
            .max(last(self.changes.get(&root)))
            .max(last(state.trees.get(&root)))
            .max(state.rowids.get(&root).copied());
        let rowid = largest.map_or(Some(1), |largest| largest.checked_add(1))?;
        state.rowids.insert(root, rowid);
        Some(rowid)
    }

    /// Notes the current state, so that [`undo`](Self::undo) can go back to it.
    pub(crate) fn begin_statement(&mut self) {
        self.replaced.clear();
    }

    /// Forgets the changes of the current statement.
    pub(crate) fn undo(&mut self) {
        for (root, key, old) in self.replaced.drain(..).rev() {
            let changes = self.changes.entry(root).or_default();
            match old {
                Some(old) => changes.insert(key, old),
                None => changes.remove(&key),
            };
        }
        self.changes.retain(|_, changes| !changes.is_empty());
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        self.store.lock().end(self.number);
    }
}
