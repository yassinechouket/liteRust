//! One connection to a version store, and its work with the files.
//!
//! The row log exists only while a store is open. The header of the database then has the mode
//! [`JournalMode::Versions`], so nobody reads the B-trees without the log. After a crash, the next
//! connection finds this mode, and moves the changes from the log into the B-trees.
//!
//! SQLite cannot read a file with this mode. But it can open and close it, and then it moves the
//! page log into the database, as far as it knows this log. If we wrote a new transaction there in
//! the meantime, it would be lost. So the store changes the B-trees only if no SQLite has the file
//! open. Until then, the changes are safe in the row log.

use std::cell::RefCell;
use std::io;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use super::{Changes, Transaction, TurnGuard, VersionStore, key, log};
use crate::btree;
use crate::compile::key_order;
use crate::format::header::JournalMode;
use crate::format::record;
use crate::io::{File, Lock};
use crate::pager::{Pager, Snapshot};
use crate::schema::Schema;
use crate::{Error, Result};

/// The log goes into the B-trees when it has this many bytes. This keeps the store small, and
/// limits the work after a crash.
const LARGE_LOG: u64 = 1 << 20;

/// What a connection has besides its pager.
#[derive(Debug)]
pub(crate) struct Connection {
    store: Arc<VersionStore>,
    log: Box<dyn File>,
    /// The transaction since `BEGIN CONCURRENT`.
    transaction: Option<Transaction>,
    /// The transaction of the queries that are running now.
    readers: RefCell<Weak<Transaction>>,
    /// True after all other kinds of `BEGIN`.
    is_exclusive: bool,
}

impl Connection {
    /// Joins a store. The first connection also opens the log.
    ///
    /// `open` runs while no other connection of the store works with the files. The first one
    /// can need the database for itself.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Locked`] if somebody else writes, or has another store for this database.
    pub(crate) fn join(
        store: &Arc<VersionStore>,
        open: impl FnOnce() -> Result<Pager>,
    ) -> Result<(Pager, Self)> {
        let turn = store.take_turn()?;
        let mut pager = open()?;
        let log = if store.lock().connections == 0 {
            open_first(&mut pager, &turn)?
        } else {
            open_next(&mut pager, &turn)?
        };
        store.lock().connections += 1;
        let connection = Self {
            store: Arc::clone(store),
            log,
            transaction: None,
            readers: RefCell::default(),
            is_exclusive: false,
        };
        Ok((pager, connection))
    }

    /// Leaves the store. The last connection leaves an ordinary database behind.
    ///
    /// If that fails, the log still has all changes, and the next connection finds them.
    pub(crate) fn leave(mut self, pager: &mut Pager) {
        self.rollback(pager);
        let turn = self.store.count_out();
        let is_last = self.store.lock().connections == 0;
        if let Some(turn) = &turn
            && is_last
            && merge(pager, self.log.as_mut(), turn, JournalMode::Wal).is_ok()
        {
            let _ = self.log.set_size(0);
            let _ = pager.checkpoint();
        }
        pager.leave_store();
    }

    /// Returns the transaction since `BEGIN CONCURRENT`.
    pub(crate) fn transaction(&self) -> Option<&Transaction> {
        self.transaction.as_ref()
    }

    pub(crate) fn transaction_mut(&mut self) -> Option<&mut Transaction> {
        self.transaction.as_mut()
    }

    /// Starts a query outside of a transaction.
    ///
    /// All queries that run at the same time share one snapshot of the B-trees, because the pager
    /// has only one. So they must also share one start time.
    pub(crate) fn begin_query<'a>(
        &self,
        pager: &'a Pager,
    ) -> Result<(Rc<Transaction>, Snapshot<'a>)> {
        let mut readers = self.readers.borrow_mut();
        if let Some(transaction) = readers.upgrade() {
            return Ok((transaction, pager.snapshot()?));
        }
        let (transaction, snapshot) = self.begin(pager)?;
        let transaction = Rc::new(transaction);
        *readers = Rc::downgrade(&transaction);
        Ok((transaction, snapshot))
    }

    /// Starts a transaction, and a snapshot of the B-trees that belongs to it.
    fn begin<'a>(&self, pager: &'a Pager) -> Result<(Transaction, Snapshot<'a>)> {
        loop {
            let transaction = self.store.begin()?;
            let snapshot = pager.snapshot()?;
            if transaction.has_right_trees() {
                return Ok((transaction, snapshot));
            }
            // Somebody has just changed the B-trees, which is rare. Try again.
        }
    }

    /// Runs `BEGIN CONCURRENT`.
    pub(crate) fn begin_concurrent(&mut self, pager: &Pager) -> Result<()> {
        // Rust allows this only after a `mem::forget`. The pager is still at the old state.
        if self.readers.get_mut().strong_count() > 0 {
            let message = "a query of this connection has never ended";
            return Err(Error::Invalid(message.to_owned()));
        }
        let (transaction, snapshot) = self.begin(pager)?;
        snapshot.keep();
        self.transaction = Some(transaction);
        Ok(())
    }

    /// Starts a transaction that changes the B-trees without the store.
    ///
    /// `CREATE TABLE` needs this, because the store has no versions of the schema. Others can
    /// still read, but not commit.
    pub(crate) fn begin_exclusive(&mut self, pager: &mut Pager) -> Result<()> {
        let turn = self.store.take_turn()?;
        merge(pager, self.log.as_mut(), &turn, JournalMode::Versions)?;
        // From now on, no other connection can commit. So we need the lock now. If SQLite came
        // before our first change, we would stop all others for nothing.
        pager.begin_write()?;
        pager.begin();
        turn.make_exclusive();
        self.is_exclusive = true;
        Ok(())
    }

    /// Saves the changes of the current transaction.
    ///
    /// # Errors
    ///
    /// After [`Error::Locked`], the transaction is still open. After all other errors, it is
    /// gone.
    pub(crate) fn commit(&mut self, pager: &mut Pager) -> Result<()> {
        if let Some(transaction) = &mut self.transaction {
            let result = self.store.commit(transaction, self.log.as_mut());
            if matches!(result, Err(Error::Locked)) {
                return result;
            }
            self.rollback(pager);
            if result.is_ok() && self.has_large_log() {
                // The commit is already safe. After an error, the next one tries again.
                let _ = self.merge_large_log(pager);
            }
            return result;
        }
        let turn = self.store.end_exclusive();
        self.is_exclusive = false;
        let before = pager.header().change_counter;
        let result = pager.commit().inspect_err(|_| pager.rollback());
        if pager.header().change_counter != before {
            turn.set_exclusive_commit();
        }
        // Perhaps the log has the transaction, and others see it. Nobody can say when it was.
        self.store.lock().is_lost |= pager.is_lost();
        result
    }

    /// Ends the current transaction, if there is one, and forgets its changes.
    pub(crate) fn rollback(&mut self, pager: &mut Pager) {
        pager.rollback();
        self.transaction = None;
        if self.is_exclusive {
            self.is_exclusive = false;
            drop(self.store.end_exclusive());
        }
    }

    /// Moves all changes into the B-trees. Returns false during an exclusive transaction, or if
    /// another program has the files open.
    ///
    /// Other transactions can go on. They still have their snapshot of the old B-trees.
    pub(crate) fn checkpoint(&mut self, pager: &mut Pager) -> Result<bool> {
        let turn = match self.store.take_turn() {
            Err(Error::Locked) => return Ok(false),
            turn => turn?,
        };
        match merge(pager, self.log.as_mut(), &turn, JournalMode::Versions) {
            Err(Error::Locked) => Ok(false),
            result => result.and_then(|()| pager.checkpoint()),
        }
    }

    fn has_large_log(&self) -> bool {
        self.store.lock().log_end.offset > LARGE_LOG
    }

    fn merge_large_log(&mut self, pager: &mut Pager) -> Result<()> {
        let turn = self.store.take_turn()?;
        // Somebody else can have been faster.
        if self.has_large_log() {
            merge(pager, self.log.as_mut(), &turn, JournalMode::Versions)?;
        }
        Ok(())
    }
}

/// Opens the log of a database that no store uses yet.
fn open_first(pager: &mut Pager, turn: &TurnGuard<'_>) -> Result<Box<dyn File>> {
    pager.lock_for_store(Lock::Exclusive)?;
    let mut log = pager.open_row_log()?;
    if log::is_foreign(log.as_mut())? {
        return Err(Error::Unsupported(
            "a -log file that belongs to another program",
        ));
    }
    if journal_mode(pager)? == JournalMode::Versions {
        let changes = log::read(log.as_mut())?;
        change_trees(pager, &changes, JournalMode::Versions)?;
    }
    // From here on, the log has nothing that the B-trees do not have. It must be empty before the
    // header says that it counts.
    let end = log::start(log.as_mut(), pager.random())?;
    change_trees(pager, &Changes::new(), JournalMode::Versions)?;
    turn.start_store(end);

    // Others must be able to join. Nobody can change a lock in one step, so another program can
    // come in between. It would then change the mode and clear our log, or only one of them if it
    // crashes.
    pager.lock_for_store(Lock::Shared)?;
    let is_ours = log::read_start(log.as_mut())? == Some(end);
    if !is_ours || journal_mode(pager)? != JournalMode::Versions {
        return Err(Error::Locked);
    }
    Ok(log)
}

/// Opens the log of a store that has other connections.
fn open_next(pager: &mut Pager, turn: &TurnGuard<'_>) -> Result<Box<dyn File>> {
    pager.lock_for_store(Lock::Shared)?;
    let mut log = pager.open_row_log()?;
    if log::read_start(log.as_mut())? != Some(turn.log_start()) {
        let message = "the version store belongs to another database";
        return Err(Error::Invalid(message.to_owned()));
    }
    Ok(log)
}

/// Repairs a database after a crash of all connections to its version store.
pub(crate) fn recover(pager: &mut Pager) -> Result<()> {
    pager.lock_for_store(Lock::Exclusive)?;
    let result = recover_locked(pager);
    pager.unlock_for_store();
    result
}

fn recover_locked(pager: &mut Pager) -> Result<()> {
    // Another program can have done this while we had no lock.
    if journal_mode(pager)? == JournalMode::Versions {
        let mut log = pager.open_row_log()?;
        let changes = log::read(log.as_mut())?;
        change_trees(pager, &changes, JournalMode::Wal)?;
        // If this fails, the old rows do no harm. The mode has changed, so nobody reads them, and
        // the next store starts with an empty log.
        let _ = log.set_size(0);
    }
    Ok(())
}

/// Reads the mode of the newest state.
fn journal_mode(pager: &Pager) -> Result<JournalMode> {
    let _snapshot = pager.snapshot()?;
    Ok(pager.header().journal_mode)
}

/// Moves all changes from the store into the B-trees, and empties the log.
///
/// A crash in between is no problem. The log then has changes that the B-trees already have, and
/// the recovery makes them again, with the same result.
fn merge(
    pager: &mut Pager,
    log: &mut dyn File,
    turn: &TurnGuard<'_>,
    mode: JournalMode,
) -> Result<()> {
    turn.store.lock().check_usable()?;
    turn.write_queue(log)?;
    // This can fail for as long as a visitor stays, so do it before the long work.
    pager.begin_write()?;
    let changes = turn.store.lock().unmerged();
    change_trees(pager, &changes, mode)?;
    turn.set_merged();
    if !changes.is_empty() {
        turn.restart_log(log, pager.random())?;
    }
    Ok(())
}

/// Saves changes in the B-trees, all together or not at all.
fn change_trees(pager: &mut Pager, changes: &Changes, mode: JournalMode) -> Result<()> {
    let result = write_changes(pager, changes, mode).and_then(|()| pager.commit());
    result.inspect_err(|_| pager.rollback())
}

fn write_changes(pager: &mut Pager, changes: &Changes, mode: JournalMode) -> Result<()> {
    pager.begin_write()?;
    if pager.header().journal_mode != mode {
        pager.set_journal_mode(mode)?;
    }
    let schema = Schema::read(pager)?;
    for (root, changes) in changes {
        let order = key_order(&schema, *root)?;
        for (key, change) in changes {
            if let Some(order) = &order {
                let entry = record::decode(&change.record)?;
                // An equal entry can be there, for example `Bob` instead of `BOB`, or this one
                // after a crash.
                btree::delete_entry(pager, *root, order, &entry)?;
                if !change.is_deleted {
                    btree::insert_entry(pager, *root, order, &entry)?;
                }
                continue;
            }
            let rowid = key::to_rowid(key);
            let rowid = rowid.ok_or(Error::Corrupt("the row log has a key that is no rowid"))?;
            if change.is_deleted {
                btree::delete(pager, *root, rowid)?;
            } else {
                btree::insert(pager, *root, rowid, &change.record)?;
            }
        }
    }
    Ok(())
}

impl TurnGuard<'_> {
    /// Starts with an empty store. An error of earlier connections does not count any more.
    fn start_store(&self, log_end: log::End) {
        let mut state = self.store.lock();
        *state = super::State {
            turn: state.turn,
            log_start: log_end,
            log_end,
            ..super::State::default()
        };
    }

    fn log_start(&self) -> log::End {
        self.store.lock().log_start
    }

    /// Empties the log. If this fails, nobody knows what is in it.
    fn restart_log(&self, log: &mut dyn File, salt: u64) -> Result<()> {
        let result: io::Result<log::End> = log::start(log, salt);
        let mut state = self.store.lock();
        match &result {
            Ok(end) => (state.log_start, state.log_end) = (*end, *end),
            Err(_) => state.is_lost = true,
        }
        result?;
        Ok(())
    }
}
