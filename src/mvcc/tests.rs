use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use crate::Database;
use crate::format::header::PageSize;
use crate::io::{FileName, Lock, MemoryDisk};
use crate::pager::Pager;

const TABLE: PageNo = PageNo::FIRST;

/// Changes one row in its own transaction.
fn write(store: &Arc<VersionStore>, log: &mut dyn File, rowid: i64, record: &[u8]) -> Result<()> {
    let mut transaction = store.begin()?;
    transaction.insert(TABLE, rowid, record.to_vec());
    store.commit(&mut transaction, log)
}

fn read(transaction: &Transaction, rowid: i64) -> Option<Vec<u8>> {
    let key = key::of_rowid(rowid);
    let (found, change) = transaction.next_change(TABLE, Bound::Included(&key))?;
    let change = change.filter(|_| found == key)?;
    Some(change.record.to_vec())
}

fn versions(store: &VersionStore, rowid: i64) -> usize {
    let state = store.lock();
    let tree = state.trees.get(&TABLE);
    let versions = tree.and_then(|tree| tree.get(&key::of_rowid(rowid)));
    versions.map_or(0, Vec::len)
}

#[test]
fn old_versions_stay_only_while_somebody_can_see_them() {
    let store = Arc::new(VersionStore::default());
    let mut log = MemoryDisk::default().file(FileName::RowLog);
    let mut write = |text: &str| write(&store, &mut log, 1, text.as_bytes()).unwrap();
    for i in 0..100 {
        write(&i.to_string());
        // One for new transactions, and the one before it, which was still visible.
        assert!(versions(&store, 1) <= 2);
    }
    let old = store.begin().unwrap();
    for i in 100..110 {
        write(&i.to_string());
    }
    assert_eq!(read(&old, 1).unwrap(), b"99");
    assert_eq!(versions(&store, 1), 11);
    drop(old);
    write("the last one");
    assert_eq!(versions(&store, 1), 2);

    // As soon as the B-trees have the row, only older transactions need it here.
    let old = store.begin().unwrap();
    store.take_turn().unwrap().set_merged();
    assert_eq!(read(&old, 1).unwrap(), b"the last one");
    assert_eq!(read(&store.begin().unwrap(), 1), None, "it is in the tree");
    drop(old);
    store.take_turn().unwrap().set_merged();
    assert_eq!(versions(&store, 1), 0);
}

#[test]
fn old_versions_go_away_with_the_transaction_that_needs_them() {
    let store = Arc::new(VersionStore::default());
    let mut log = MemoryDisk::default().file(FileName::RowLog);
    let mut commit = |text: &[u8]| write(&store, &mut log, 1, text).unwrap();
    let merge = || store.take_turn().unwrap().set_merged();
    commit(b"one");
    let old = store.begin().unwrap();
    merge();
    let middle = store.begin().unwrap();
    commit(b"two");
    merge();
    assert_eq!(versions(&store, 1), 2);
    drop(old);
    assert_eq!(versions(&store, 1), 1, "the middle one does not see it");
    drop(store.begin().unwrap());
    assert_eq!(versions(&store, 1), 1);
    drop(middle);
    assert_eq!(versions(&store, 1), 0, "everybody finds it in the tree");
    commit(b"three");
    merge();
    assert_eq!(versions(&store, 1), 0, "nobody is running");
}

/// Thousands of rows that only an older transaction needs must not make each search slow.
#[test]
fn a_search_gives_up_after_a_few_rows() {
    let store = Arc::new(VersionStore::default());
    let mut log = MemoryDisk::default().file(FileName::RowLog);
    let _old = store.begin().unwrap();
    let mut transaction = store.begin().unwrap();
    for rowid in 1..=1000 {
        transaction.insert(TABLE, rowid, b"old".to_vec());
    }
    store.commit(&mut transaction, &mut log).unwrap();
    store.take_turn().unwrap().set_merged();
    write(&store, &mut log, 1000, b"new").unwrap();

    let reader = store.begin().unwrap();
    let mut found = reader.next_change(TABLE, Bound::Unbounded);
    let mut searches = 1;
    while let Some((key, None)) = &found {
        found = reader.next_change(TABLE, Bound::Excluded(key));
        searches += 1;
    }
    let (key, change) = found.unwrap();
    assert_eq!(key::to_rowid(&key), Some(1000));
    assert_eq!(&*change.unwrap().record, b"new");
    assert_eq!(searches, 1000_usize.div_ceil(SEARCH_STEPS));
}

/// One connection leaves while another one ends a transaction without the store, and leaves too.
#[test]
fn one_of_the_connections_is_the_last_one() {
    let store = VersionStore::default();
    store.lock().connections = 2;
    store.take_turn().unwrap().make_exclusive();
    assert!(store.count_out().is_none());
    // From now on, the other one is the last.
    assert_eq!(store.lock().connections, 1);
    drop(store.end_exclusive());
    let turn = store.count_out();
    let found = {
        let state = store.lock();
        (state.connections, state.turn)
    };
    assert_eq!(found, (0, Turn::Trees));
    drop(turn);
    assert_eq!(store.lock().turn, Turn::Nobody);
}

/// Somebody waits while a transaction gets ready to work without the store. It can then last
/// long, so the others must go on when it is ready, and not when it is over.
#[test]
fn an_exclusive_transaction_wakes_up_those_who_can_go_on() {
    let store = &Arc::new(VersionStore::default());
    let mut transaction = store.begin().unwrap();
    transaction.insert(TABLE, 1, b"row".to_vec());
    let turn = store.take_turn().unwrap();
    let (send, results) = mpsc::channel();
    thread::scope(|scope| {
        let (reader, writer) = (send.clone(), send);
        scope.spawn(move || reader.send(store.begin().is_ok()));
        scope.spawn(move || {
            let mut log = MemoryDisk::default().file(FileName::RowLog);
            let result = store.commit(&mut transaction, &mut log);
            writer.send(matches!(result, Err(Error::Locked)))
        });
        thread::sleep(Duration::from_millis(100)); // now both of them wait
        turn.make_exclusive();
        let results = [(); 2].map(|()| results.recv_timeout(Duration::from_secs(5)));
        drop(store.end_exclusive());
        assert_eq!(results, [Ok(true); 2]);
    });
}

/// A commit is in the queue, but before somebody can write it, another connection moves all rows
/// into the B-trees.
#[test]
fn rows_reach_the_log_before_the_b_trees() {
    let disk = MemoryDisk::default();
    let pager = Pager::create(Box::new(disk.clone()), PageSize::DEFAULT).unwrap();
    let mut db = Database::new(pager).unwrap();
    db.execute("CREATE TABLE t(a)").unwrap();
    drop(db);
    let store = Arc::new(VersionStore::default());
    let pager = Pager::new(Box::new(disk)).unwrap();
    let mut db = Database::with_store(pager, &store).unwrap();

    let mut transaction = store.begin().unwrap();
    let row = record::encode(&[Value::Integer(5)]);
    transaction.insert(PageNo::new(2).unwrap(), 1, row);
    let bytes = log::encode(&transaction.changes);
    let mut state = store.lock();
    let time = state.add_versions(&mut transaction);
    state.queue.push(bytes);
    drop(state);

    db.checkpoint().unwrap();
    let found = {
        let state = store.lock();
        (state.queue.len(), state.now, state.merged)
    };
    assert_eq!(found, (0, time, time));
    let mut rows = db.query("SELECT a FROM t").unwrap();
    assert_eq!(rows.next().unwrap().unwrap(), [Value::Integer(5)]);
}

/// A log on a disk that is as slow as the test wants.
#[derive(Debug, Clone, Default)]
struct SlowLog {
    bytes: Arc<Mutex<Vec<u8>>>,
    syncs: Arc<AtomicUsize>,
    /// `sync` waits for this lock.
    disk: Arc<Mutex<()>>,
    /// What happens at the end of each `sync`.
    fault: Option<fn() -> io::Result<()>>,
}

impl File for SlowLog {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.bytes.lock().unwrap().len() as u64)
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset).unwrap();
        bytes.copy_from_slice(&self.bytes.lock().unwrap()[start..start + bytes.len()]);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut stored = self.bytes.lock().unwrap();
        stored.resize(usize::try_from(offset).unwrap(), 0);
        stored.extend_from_slice(bytes);
        Ok(())
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        let size = usize::try_from(size).unwrap();
        self.bytes.lock().unwrap().resize(size, 0);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        self.syncs.fetch_add(1, Ordering::SeqCst);
        drop(self.disk.lock().unwrap());
        self.fault.map_or(Ok(()), |fault| fault())
    }

    fn try_lock(&mut self, _: Lock) -> io::Result<bool> {
        Ok(true)
    }

    fn unlock(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Starts one commit whose sync does not end, and then nine others that have to wait.
///
/// Returns the results after the disk has finished.
fn commit_together(store: &Arc<VersionStore>, log: &SlowLog) -> Vec<Result<()>> {
    let wait_until = |is_done: &dyn Fn(&State) -> bool| {
        while !is_done(&store.lock()) {
            thread::sleep(Duration::from_millis(1));
        }
    };
    let commit = |rowid| {
        let mut log = log.clone();
        move || write(store, &mut log, rowid, b"row")
    };
    let is_busy = log.disk.lock().unwrap();
    thread::scope(|scope| {
        let mut threads = vec![scope.spawn(commit(1))];
        wait_until(&|state| state.turn == Turn::Log && state.queue.is_empty());
        threads.extend((2..=10).map(|rowid| scope.spawn(commit(rowid))));
        wait_until(&|state| state.queue.len() == 9);
        // The versions are there, but the disk does not have them. So nobody may see them.
        let reader = store.begin().unwrap();
        assert!((1..=10).all(|rowid| read(&reader, rowid).is_none()));
        // Who changes the same row now has a conflict, but hears it only when a new transaction
        // can see the other version.
        let conflict = scope.spawn(commit(1));
        wait_until(&|state| state.active.len() == 2);
        drop(is_busy);
        assert!(conflict.join().unwrap().is_err());
        let state = store.lock();
        assert!(state.now >= 1 || state.is_lost);
        drop(state);
        let results = threads.into_iter().map(|thread| thread.join().unwrap());
        results.collect()
    })
}

#[test]
fn many_commits_share_one_sync() {
    let store = Arc::new(VersionStore::default());
    let mut log = SlowLog::default();
    let end = log::start(&mut log, 1).unwrap();
    store.lock().log_end = end;
    log.syncs.store(0, Ordering::SeqCst);

    for result in commit_together(&store, &log) {
        result.unwrap();
    }
    assert_eq!(
        log.syncs.load(Ordering::SeqCst),
        2,
        "one alone, and nine together"
    );
    let reader = store.begin().unwrap();
    assert!((1..=10).all(|rowid| read(&reader, rowid).is_some()));
    let stored = log::read(&mut log).unwrap();
    assert_eq!(stored[&TABLE].len(), 10);
}

#[test]
fn nobody_gets_a_commit_that_the_disk_has_lost() {
    let store = Arc::new(VersionStore::default());
    let log = SlowLog {
        fault: Some(|| Err(io::ErrorKind::TimedOut.into())),
        ..SlowLog::default()
    };
    let results = commit_together(&store, &log);
    assert!(results.iter().all(Result::is_err));
    assert_eq!(
        log.syncs.load(Ordering::SeqCst),
        1,
        "there is no second try"
    );
    assert!(store.begin().is_err());
}

#[test]
fn nobody_goes_on_after_a_panic_in_the_disk() {
    let store = Arc::new(VersionStore::default());
    let mut log = SlowLog {
        fault: Some(|| panic!("this test wants a panic")),
        ..SlowLog::default()
    };
    let result = thread::scope(|scope| scope.spawn(|| write(&store, &mut log, 1, b"row")).join());
    assert!(result.is_err());
    assert!(store.begin().is_err());
}
