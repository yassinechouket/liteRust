//! Transactions: who may read and write, and how changes reach the disk.
//!
//! Two locks are enough for many readers and one writer at the same time:
//!
//! ```text
//!              database file        -shm file
//! reader       shared lock
//! writer       shared lock          exclusive lock
//! checkpoint   exclusive lock       exclusive lock
//! ```
//!
//! A writer only adds frames at the end of the log, so it does not disturb any reader. A
//! checkpoint changes the database file itself, so it needs the file for itself.
//!
//! The first commit to a database with a rollback journal needs it too, because that commit
//! creates the log. SQLite looks for a log only when it starts to read. A connection that is
//! already reading would go on without the log, and one of the two changes would be lost.
//!
//! A connection keeps the log open between its transactions, because to look for a file by its name
//! can take half as long as a sync. It has no lock then, so SQLite can delete the log. But SQLite
//! first copies all commits that it knows into the database file, and this also copies the newest
//! change counter. So if SQLite knows our newest commit, and the counter in the database file is
//! older than ours, the log is still the right one.
//!
//! The connections of a version store share the lock on a third file for as long as they are open,
//! the `-lock` file. This keeps other stores out, and the header keeps everybody else out. They
//! cannot use the `-shm` file for this, because SQLite deletes it, even if it cannot read the
//! database. To change the log, they lock the `-shm` file like all other writers.

use std::collections::HashMap;
use std::mem;
use std::thread;
use std::time::{Duration, Instant};

use super::wal::{self, Look};
use super::{Condition, Pager, State, has_data, has_hot_journal};
use crate::format::header::{self, DatabaseHeader, JournalMode};
use crate::format::page::PageNo;
use crate::format::wal::{Checksum, LIST_CHECKSUM};
use crate::io::{File, FileName, Lock};
use crate::{Error, Result};

/// A commit starts a checkpoint when the log has this many frames. SQLite has the same default.
const CHECKPOINT_FRAMES: u64 = 1000;

/// How long a reader waits for a checkpoint of another connection.
const PATIENCE: Duration = Duration::from_secs(5);

/// What this connection may do now.
#[derive(Debug)]
pub(super) enum Access {
    /// No transaction is open, and we have no lock.
    None,
    /// We have a snapshot, and a shared lock on the database keeps it valid.
    Read,
    /// We are also the only writer. This is the locked file.
    Write(Box<dyn File>),
}

/// The parts of the database's state that are not in its pages.
#[derive(Debug, Clone, Copy)]
pub(super) struct Mark {
    pub(super) header: DatabaseHeader,
    pub(super) page_count: u64,
}

/// Keeps one state of the database readable for as long as it exists.
///
/// Every read of this connection then sees the same transaction, even if another connection
/// commits a newer one.
#[derive(Debug)]
pub struct Snapshot<'a> {
    pager: &'a Pager,
}

impl<'a> Snapshot<'a> {
    /// Returns the pager that reads this state.
    pub fn pager(&self) -> &'a Pager {
        self.pager
    }

    /// Starts a transaction that stays at this state.
    pub(crate) fn keep(self) {
        self.pager.state.borrow_mut().in_transaction = true;
    }
}

impl Drop for Snapshot<'_> {
    fn drop(&mut self) {
        let mut state = self.pager.state.borrow_mut();
        state.readers -= 1;
        if state.readers == 0 && !state.in_transaction && matches!(state.access, Access::Read) {
            state.release();
        }
    }
}

impl Pager {
    /// Starts to read the newest state of the database.
    ///
    /// If this connection is already reading, or inside a transaction, it stays at its state.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Locked`] if another connection blocks the database for a long time.
    pub fn snapshot(&self) -> Result<Snapshot<'_>> {
        self.open_snapshot()?;
        self.state.borrow_mut().readers += 1;
        Ok(Snapshot { pager: self })
    }

    /// Returns true if this connection stays at one state of the database for now.
    pub(crate) fn has_snapshot(&self) -> bool {
        !matches!(self.state.borrow().access, Access::None)
    }

    /// Lets a transaction choose its state again, if it has not changed anything.
    pub(crate) fn end_snapshot(&mut self) {
        let state = self.state.get_mut();
        if matches!(state.access, Access::Read) {
            state.release();
        }
    }

    fn open_snapshot(&self) -> Result<()> {
        if self.has_snapshot() {
            return self.state.borrow().check_usable();
        }
        self.state.borrow_mut().lock_database()?;
        let result = self.refresh_snapshot();
        if result.is_err() {
            self.state.borrow_mut().release();
        }
        result
    }

    /// Moves to the newest state. We must have a lock on the database, and nobody may be reading.
    fn refresh_snapshot(&self) -> Result<()> {
        let mark = self.state.borrow_mut().refresh_for_use()?;
        self.set_mark(mark);
        Ok(())
    }

    /// Reads the header when the database opens. An unfinished transaction is no error here.
    pub(super) fn load_header(&self) -> Result<()> {
        let mut state = self.state.borrow_mut();
        lock_for_reading(state.file.as_mut())?;
        let result = state.refresh();
        state.release();
        self.set_mark(result?);
        Ok(())
    }

    /// Returns true between [`begin`](Self::begin) and the end of the transaction.
    pub fn in_transaction(&self) -> bool {
        self.state.borrow().in_transaction
    }

    /// Starts a transaction that lasts until [`commit`](Self::commit) or
    /// [`rollback`](Self::rollback).
    ///
    /// The first read chooses the state that the transaction sees, and the first change makes
    /// this connection the writer.
    pub fn begin(&mut self) {
        self.state.get_mut().in_transaction = true;
    }

    /// Becomes the only writer. Every change calls this, but only the first call has an effect.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Locked`] if there is another writer. The same happens if somebody has
    /// committed since our snapshot. Our changes would otherwise undo theirs.
    pub fn begin_write(&mut self) -> Result<()> {
        let had_snapshot = match self.state.get_mut().access {
            Access::Write(_) => return Ok(()),
            Access::Read => true,
            Access::None => false,
        };
        let result = self.lock_newest_state(had_snapshot);
        let state = self.state.get_mut();
        match result {
            Ok(lock) => {
                state.access = Access::Write(lock);
                Ok(())
            }
            Err(err) => {
                if !had_snapshot && matches!(state.access, Access::Read) {
                    state.release();
                }
                Err(err)
            }
        }
    }

    /// Gets the lock for writing, and a snapshot that is certainly the newest.
    fn lock_newest_state(&mut self, had_snapshot: bool) -> Result<Box<dyn File>> {
        let state = self.state.get_mut();
        if state.store_lock.is_some() && !had_snapshot {
            // On Windows, SQLite then cannot delete the file that we lock next.
            state.lock_database()?;
        }
        let mut lock = self.lock_for_writing()?;
        let result = self.find_newest_state(had_snapshot);
        if result.is_err() {
            unlock(lock.as_mut());
        }
        result.map(|()| lock)
    }

    /// Nobody else can commit now, so the state that we find stays the newest.
    fn find_newest_state(&mut self, had_snapshot: bool) -> Result<()> {
        self.state.get_mut().lock_database()?;
        if !had_snapshot {
            self.refresh_snapshot()?;
        }
        self.check_supports_changes()?;
        if had_snapshot {
            self.state.get_mut().check_newest()?;
        }
        Ok(())
    }

    /// Locks the `-shm` file, so that we are the only writer.
    ///
    /// SQLite has its own locks inside this file. On Windows, they exclude ours. On Unix, the
    /// two kinds do not see each other, but SQLite deletes the file when it is done.
    fn lock_for_writing(&mut self) -> Result<Box<dyn File>> {
        let mut lock = self.lock_file(FileName::Lock, Lock::Exclusive)?;
        if lock.size()? > 0 {
            if !self.state.get_mut().can_clean_up() {
                return Err(Error::Unsupported(
                    "changing a database while SQLite uses it, or after a crash of SQLite",
                ));
            }
            // The next SQLite could believe that the old list of frames is still complete. It would
            // then delete the log without our commit.
            lock.set_size(0)?;
        }
        Ok(lock)
    }

    /// Joins a version store, or changes the lock that keeps other stores out.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Locked`] if another connection has a lock that forbids this one. After
    /// an error, we have no lock.
    pub(crate) fn lock_for_store(&mut self, lock: Lock) -> Result<()> {
        self.unlock_for_store();
        self.state.get_mut().store_lock = Some(self.lock_file(FileName::StoreLock, lock)?);
        Ok(())
    }

    /// Gives back the lock of [`lock_for_store`](Self::lock_for_store).
    pub(crate) fn unlock_for_store(&mut self) {
        if let Some(mut lock) = self.state.get_mut().store_lock.take() {
            unlock(lock.as_mut());
        }
    }

    /// Leaves the version store. After this, the files belong to the others, so there will be no
    /// checkpoint when the pager closes.
    pub(crate) fn leave_store(&mut self) {
        self.unlock_for_store();
        self.state.get_mut().has_committed = false;
    }

    /// Returns true if nobody can say whether the last transaction is saved.
    pub(crate) fn is_lost(&self) -> bool {
        self.state.borrow().condition == Condition::Lost
    }

    fn lock_file(&mut self, name: FileName, lock: Lock) -> Result<Box<dyn File>> {
        let state = self.state.get_mut();
        if state.file.is_read_only() {
            return Err(Error::Unsupported(
                "changing a file without the permission to write",
            ));
        }
        let mut file = state.disk.create(name)?;
        if !file.try_lock(lock)? {
            return Err(Error::Locked);
        }
        Ok(file)
    }

    /// Saves all changes, and ends the transaction.
    ///
    /// The changed pages go into the log, and the database file stays as it is. When this
    /// function returns, the changes survive a crash.
    ///
    /// # Errors
    ///
    /// After an error, nothing is saved, and the transaction is still open. You can call this
    /// function again, or [`rollback`](Self::rollback).
    ///
    /// There are two exceptions. The error can come so late that the log already has the complete
    /// transaction. If we then cannot remove it, the changes may be saved or not. Every later
    /// call fails, and you must open the database again to find out.
    ///
    /// The other one is only possible for the first change of a database with a rollback journal.
    /// We must change our lock, and another program can be faster, or the disk can fail. This
    /// undoes the transaction, and [`in_transaction`](Self::in_transaction) then returns false.
    pub fn commit(&mut self) -> Result<()> {
        if !self.state.get_mut().cache.changed().is_empty() {
            self.save_changes()?;
        }
        let state = self.state.get_mut();
        state.end_transaction();
        if state.wal.frames() >= CHECKPOINT_FRAMES {
            // The commit is already safe. After an error, the next commit tries again.
            let _ = self.checkpoint();
        }
        Ok(())
    }

    fn save_changes(&mut self) -> Result<()> {
        let state = self.state.get_mut();
        if state.needs_first_log()? {
            match state.lock_for_first_log() {
                Ok(true) => {}
                Ok(false) => return Err(Error::Locked),
                Err(err) => {
                    self.rollback();
                    return Err(err);
                }
            }
        }
        let mut header = self.header.get();
        let page_count = u32::try_from(self.page_count.get()).expect("the freelist checks this");
        header.change_counter = header.change_counter.wrapping_add(1);
        header.page_count = Some(page_count);
        header.sqlite_version = header::SQLITE_VERSION;
        if header.journal_mode == JournalMode::Rollback {
            // SQLite then looks for the log, and also uses it for its own changes.
            header.journal_mode = JournalMode::Wal;
        }
        header.write(self.change_page(PageNo::FIRST)?);

        let state = self.state.get_mut();
        state.append_to_log(&header, page_count)?;
        state.cache.mark_unchanged();
        let mark = Mark {
            header,
            page_count: page_count.into(),
        };
        state.committed = Some(mark);
        state.has_committed = true;
        self.set_mark(mark);
        Ok(())
    }

    /// Forgets all changes since the last commit, and ends the transaction.
    pub fn rollback(&mut self) {
        let state = self.state.get_mut();
        state.cache.forget_changes();
        state.end_transaction();
        if let Some(mark) = state.committed {
            self.set_mark(mark);
        }
    }

    /// Notes the current state, so that [`undo`](Self::undo) can go back to it.
    ///
    /// A transaction needs this for each statement. If one fails, the others must stay.
    pub(crate) fn begin_statement(&mut self) {
        let mark = self.mark();
        let state = self.state.get_mut();
        state.cache.keep_old_pages();
        state.statement = Some(mark);
    }

    /// Accepts the changes since [`begin_statement`](Self::begin_statement).
    pub(crate) fn end_statement(&mut self) {
        let state = self.state.get_mut();
        state.cache.drop_old_pages();
        state.statement = None;
    }

    /// Forgets the changes of the current statement. Without one, this is a
    /// [`rollback`](Self::rollback).
    pub(crate) fn undo(&mut self) {
        let state = self.state.get_mut();
        match state.statement {
            Some(mark) => {
                state.cache.restore_old_pages();
                self.set_mark(mark);
            }
            None => self.rollback(),
        }
    }

    /// Copies the newest pages from the log into the database, and empties the log.
    ///
    /// Returns false if another connection reads or writes at the moment. Then nothing happens.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Invalid`] inside a transaction. After any other error, the log still has
    /// all changes.
    pub fn checkpoint(&mut self) -> Result<bool> {
        if !matches!(self.state.get_mut().access, Access::None) || self.in_transaction() {
            return Err(Error::Invalid(
                "a checkpoint is not possible inside a transaction".to_owned(),
            ));
        }
        self.state.get_mut().check_usable()?;
        let mut lock = match self.lock_for_writing() {
            Err(Error::Locked) => return Ok(false),
            lock => lock?,
        };
        let state = self.state.get_mut();
        if !state.file.try_lock(Lock::Exclusive)? {
            return Ok(false);
        }
        let result = state.refresh_for_use().and_then(|mark| {
            state.move_log_to_database()?;
            Ok(mark)
        });
        state.release();
        unlock(lock.as_mut());
        self.set_mark(result?);
        Ok(true)
    }

    fn mark(&self) -> Mark {
        Mark {
            header: self.header.get(),
            page_count: self.page_count.get(),
        }
    }

    pub(super) fn set_mark(&self, mark: Mark) {
        self.header.set(mark.header);
        self.page_count.set(mark.page_count);
    }
}

impl Drop for Pager {
    /// Leaves a complete database file behind, if nobody else uses it.
    fn drop(&mut self) {
        if self.state.get_mut().has_committed {
            self.rollback();
            // After an error, the changes stay in the log, where they are just as safe.
            let _ = self.checkpoint();
        }
    }
}

impl State {
    pub(super) fn check_usable(&self) -> Result<()> {
        if self.condition == Condition::Lost {
            return Err(Error::must_open_again());
        }
        Ok(())
    }

    /// Gets a shared lock on the database, if we have none yet.
    fn lock_database(&mut self) -> Result<()> {
        self.check_usable()?;
        if matches!(self.access, Access::None) {
            lock_for_reading(self.file.as_mut())?;
            self.access = Access::Read;
        }
        Ok(())
    }

    /// Returns true if we may empty the `-shm` file. We must have the lock on it.
    ///
    /// If somebody is reading when SQLite closes, it leaves the file behind. On Windows, our lock
    /// shows that SQLite is gone, because it keeps a lock while it has the file open. But it closes
    /// this file before it deletes it. An ordinary writer is not reading yet, so it could now have
    /// the lock on a deleted file, and the next writer would lock a new one.
    fn can_clean_up(&self) -> bool {
        cfg!(windows) && self.store_lock.is_some()
    }

    /// Like [`refresh`](Self::refresh), but an unfinished transaction of SQLite is an error.
    ///
    /// The same is true for a version store of others, because it has rows that we cannot see.
    fn refresh_for_use(&mut self) -> Result<Mark> {
        let mark = self.refresh()?;
        if mark.header.journal_mode == JournalMode::Versions && self.store_lock.is_none() {
            return Err(Error::Locked);
        }
        if self.condition == Condition::HotJournal {
            return Err(Error::Unsupported(
                "the -journal file shows an unfinished transaction, which we cannot undo",
            ));
        }
        Ok(mark)
    }

    /// Finds the newest state of the database. We must have a lock on its file.
    fn refresh(&mut self) -> Result<Mark> {
        // On Unix, SQLite does not see our locks. If it was already reading before our first change,
        // it can write a journal while the log is there. So we always look for one.
        self.condition = if has_hot_journal(self.disk.as_ref())? {
            Condition::HotJournal
        } else {
            Condition::Good
        };
        let look = self.look_at_log()?;
        // If reading the new state fails, the old one must not come back at the next call.
        let known = self.committed.take();
        match self.wal.refresh(look) {
            Some(changed) => {
                for page in &changed {
                    self.cache.remove(*page);
                }
                if changed.is_empty() {
                    self.committed = known;
                }
            }
            None => self.cache.clear(),
        }
        let mark = match self.committed {
            Some(mark) => mark,
            None => self.read_mark()?,
        };
        self.committed = Some(mark);
        Ok(mark)
    }

    /// Looks for new transactions in the log, and opens it again if somebody can have deleted it.
    fn look_at_log(&mut self) -> Result<Look> {
        let mut can_keep_file = false;
        if self.wal.is_known_to_all() && self.wal.frames() > 0 && self.is_database_older()? {
            let look = self.wal.look()?;
            if look.is_unchanged() {
                return Ok(look);
            }
            // If the log does not continue, a failed commit was cut out of it. It can even be empty
            // now, and SQLite deletes an empty log without a change of the database.
            can_keep_file = look.is_continued();
        }
        if !can_keep_file {
            self.wal.set_file(self.disk.open(FileName::Log)?);
        }
        self.look_at_log_and_list()
    }

    /// Looks for new transactions, and finds out whether SQLite knows all of our frames.
    fn look_at_log_and_list(&mut self) -> Result<Look> {
        let mut list = self.disk.open(FileName::Lock)?;
        loop {
            let was_empty = is_empty(&mut list)?;
            let mut look = self.wal.look()?;
            if list.is_none() {
                list = self.disk.open(FileName::Lock)?;
            }
            if let Some(list) = &mut list
                && list.size()? > 0
            {
                let mut checksum = [0; 8];
                // If somebody has locked the file, we cannot read it, and do not know the answer.
                let is_there = list.read_at(LIST_CHECKSUM, &mut checksum).is_ok();
                look.set_list(is_there.then(|| Checksum::from_memory(checksum)));
            } else if was_empty {
                look.set_no_list();
            } else {
                continue; // SQLite has stopped in the meantime, and can have written before
            }
            // If it has started the log again, we have perhaps read only a part of the old one.
            if self.wal.is_current(&look)? {
                return Ok(look);
            }
        }
    }

    /// Returns true if the database file does not have the newest transaction that we know.
    ///
    /// The change counter never goes back, but after 2^32 changes it starts again at zero.
    fn is_database_older(&mut self) -> Result<bool> {
        let mut start = [0; header::LEN];
        let is_there = wal::read(self.file.as_mut(), 0, &mut start)?;
        let (Some(known), true) = (&self.committed, is_there) else {
            return Ok(false);
        };
        Ok(DatabaseHeader::parse(&start).is_ok_and(|saved| {
            let missing = known
                .header
                .change_counter
                .wrapping_sub(saved.change_counter);
            missing.cast_signed() > 0
        }))
    }

    /// Returns an error if somebody has committed since our snapshot.
    fn check_newest(&mut self) -> Result<()> {
        // Our lock keeps the log where it is. But if there was none, there can be one now.
        if !self.wal.has_file() {
            self.wal.set_file(self.disk.open(FileName::Log)?);
        }
        if self.wal.look()?.is_unchanged() {
            Ok(())
        } else {
            Err(Error::Locked)
        }
    }

    /// Returns true if another program can use the database without looking for a log.
    ///
    /// A log with data is enough for SQLite, whatever the header says.
    fn needs_first_log(&self) -> Result<bool> {
        let known = self.committed.as_ref();
        let has_journal =
            known.is_some_and(|mark| mark.header.journal_mode == JournalMode::Rollback);
        Ok(has_journal && !has_data(self.disk.as_ref(), FileName::Log)?)
    }

    /// Gets the database for ourselves, or returns false if somebody is reading it.
    ///
    /// # Errors
    ///
    /// After an error, our snapshot is not valid any more.
    fn lock_for_first_log(&mut self) -> Result<bool> {
        // Windows cannot turn a shared lock into an exclusive one, so we give it back first.
        self.file.unlock()?;
        let is_alone = self.file.try_lock(Lock::Exclusive)?;
        let is_locked = is_alone || self.file.try_lock(Lock::Shared)?;
        if is_locked && self.is_file_unchanged()? {
            return Ok(is_alone);
        }
        let message = "another program was faster, so the transaction is undone";
        Err(Error::Invalid(message.to_owned()))
    }

    /// Returns true if the database file is still the one of our snapshot.
    ///
    /// SQLite counts its changes in the header, and a switch to the log is a change too. After a
    /// crash, the journal shows that there was one.
    fn is_file_unchanged(&mut self) -> Result<bool> {
        let mut start = [0; header::LEN];
        self.file.read_at(0, &mut start)?;
        let header = DatabaseHeader::parse(&start)?;
        let is_known = self.committed.is_some_and(|mark| mark.header == header);
        Ok(is_known && !has_hot_journal(self.disk.as_ref())?)
    }

    fn append_to_log(&mut self, header: &DatabaseHeader, page_count: u32) -> Result<()> {
        let mut reserved = HashMap::new();
        if header.reserved_space > 0 {
            let numbers: Vec<PageNo> = self.cache.changed().keys().copied().collect();
            for page in numbers {
                reserved.insert(page, self.read_reserved(header, page)?);
            }
        }
        if !self.wal.has_safe_name() {
            let file = self.disk.create(FileName::Log)?;
            self.wal.set_file_with_safe_name(file);
        }
        let salt = self.disk.random();
        let pages = self.cache.changed();
        let result = self
            .wal
            .append(header.page_size, pages, &reserved, page_count, salt);
        if result.is_err() && !matches!(self.remove_failed_commit(), Ok(true)) {
            self.condition = Condition::Lost;
        }
        result
    }

    /// Cuts the frames of a failed commit out of the log. Returns false if this is not possible.
    ///
    /// All frames can be there, and only the last sync has failed. Then other connections can
    /// already read them. New frames in the same places would change what these readers see, so
    /// we need the database for ourselves.
    fn remove_failed_commit(&mut self) -> Result<bool> {
        self.file.unlock()?;
        let is_alone = self.file.try_lock(Lock::Exclusive)?;
        if is_alone {
            self.wal.cut()?;
            self.file.unlock()?;
        }
        // Our lock on the other file still prevents a checkpoint, so our snapshot stays valid.
        Ok(self.file.try_lock(Lock::Shared)? && is_alone)
    }

    fn move_log_to_database(&mut self) -> Result<()> {
        let Some((page_size, page_count)) = self.wal.database_size() else {
            return Ok(());
        };
        // The writer of the newest frames can have stopped before its sync. If we lost them now,
        // the database would have only some of their pages.
        self.wal.sync()?;
        let file = self.file.as_mut();
        let file_len = u64::from(page_size.get()) * u64::from(page_count);
        if file.size()? != file_len {
            file.set_size(file_len)?;
        }
        for page in self.wal.pages() {
            // The database can become smaller, and the log can still have a page from before.
            if page.get() <= page_count
                && let Some(bytes) = self.wal.read_page(page)?
            {
                file.write_at(page_size.offset_of(page), &bytes)?;
            }
        }
        // The log may go only after all pages are safe in the database.
        file.sync()?;
        self.wal.clear()
    }

    fn end_transaction(&mut self) {
        self.in_transaction = false;
        self.cache.drop_old_pages();
        self.statement = None;
        if !matches!(self.access, Access::None) {
            self.release();
        }
    }

    /// Gives back all locks. After an error, we close the file, which does the same.
    fn release(&mut self) {
        // The next snapshot can have newer versions of these pages.
        self.reads.clear();
        if let Access::Write(mut lock) = mem::replace(&mut self.access, Access::None) {
            unlock(lock.as_mut());
        }
        if self.file.unlock().is_err() {
            match self.disk.open(FileName::Database) {
                Ok(Some(file)) => self.file = file,
                _ => self.condition = Condition::Lost,
            }
        }
    }
}

/// Gives a lock back. After an error, closing the file does the same.
fn unlock(file: &mut dyn File) {
    let _ = file.unlock();
}

/// Gets a shared lock. A checkpoint can be in the way, but only for a short time.
fn lock_for_reading(file: &mut dyn File) -> Result<()> {
    let start = Instant::now();
    while !file.try_lock(Lock::Shared)? {
        if start.elapsed() > PATIENCE {
            return Err(Error::Locked);
        }
        thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn is_empty(file: &mut Option<Box<dyn File>>) -> Result<bool> {
    Ok(match file {
        Some(file) => file.size()? == 0,
        None => true,
    })
}
