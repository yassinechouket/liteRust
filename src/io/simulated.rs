//! A disk whose reads need time, in a world where the same seed always gives the same run.
//!
//! The clock of this disk is only a number. It stands still while the program works, and
//! [`wait`](Disk::wait) moves it to the end of the next read:
//!
//! ```text
//! started:    A at 0 µs     B at 0 µs     C at 0 µs
//! finished:   B at 61 µs    A at 87 µs    C at 140 µs       the seed chooses these times
//! ```
//!
//! So a run with thousands of slow reads needs almost no real time. And because nothing else
//! decides about the order, a run that found a bug finds it again.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::{self, ErrorKind};
use std::rc::{Rc, Weak};
use std::task::Poll;
use std::time::Duration;

use super::{Completion, Disk, File, FileName, Lock};

/// The shortest time that a read needs, in nanoseconds. A fast SSD is similar.
const SHORTEST_READ: u64 = 50_000;
/// A read can need up to this much more time.
const EXTRA_TIME: u64 = 100_000;

/// Adds time, chance, and errors to the reads of another disk. A clone is the same disk.
///
/// Changes happen at once, and temporary files belong to the other disk alone.
#[derive(Debug, Clone)]
pub struct SimulatedDisk(Rc<State>);

/// A finished read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadEvent {
    /// The time on the clock of the disk.
    pub time: Duration,
    /// The file.
    pub file: FileName,
    /// The first byte.
    pub offset: u64,
    /// Whether the read has failed.
    pub is_error: bool,
}

#[derive(Debug)]
struct State {
    disk: Box<dyn Disk>,
    random: Cell<u64>,
    now: Cell<Duration>,
    /// The running reads, sorted by the time when they end. The number makes each key unique.
    running: RefCell<BTreeMap<(Duration, u64), RunningRead>>,
    started: Cell<u64>,
    error_percent: Cell<u8>,
    events: RefCell<Vec<ReadEvent>>,
}

type SharedFile = RefCell<Box<dyn File>>;

#[derive(Debug)]
struct RunningRead {
    /// The file closes even if a read is still running, because its locks must go.
    file: Weak<SharedFile>,
    name: FileName,
    offset: u64,
    len: usize,
    fails: bool,
    completion: Completion,
}

impl SimulatedDisk {
    /// Slows down a disk. The seed decides about everything that seems to be chance.
    pub fn new(disk: Box<dyn Disk>, seed: u64) -> Self {
        Self(Rc::new(State {
            disk,
            random: Cell::new(seed),
            now: Cell::default(),
            running: RefCell::default(),
            started: Cell::default(),
            error_percent: Cell::default(),
            events: RefCell::default(),
        }))
    }

    /// Returns the time since the start of the simulation.
    pub fn now(&self) -> Duration {
        self.0.now.get()
    }

    /// Returns all finished reads, from the oldest to the newest.
    pub fn events(&self) -> Vec<ReadEvent> {
        self.0.events.borrow().clone()
    }

    /// Lets some of the reads that start from now on fail.
    pub fn set_error_percent(&self, percent: u8) {
        self.0.error_percent.set(percent);
    }

    fn file(&self, name: FileName, file: Box<dyn File>) -> Box<dyn File> {
        Box::new(SimulatedFile {
            disk: self.clone(),
            name,
            file: Rc::new(RefCell::new(file)),
        })
    }
}

impl Disk for SimulatedDisk {
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>> {
        let file = self.0.disk.open(name)?;
        Ok(file.map(|file| self.file(name, file)))
    }

    fn create(&self, name: FileName) -> io::Result<Box<dyn File>> {
        Ok(self.file(name, self.0.disk.create(name)?))
    }

    fn create_temporary(&self) -> io::Result<Box<dyn File>> {
        self.0.disk.create_temporary()
    }

    fn wait(&self) -> io::Result<()> {
        let state = &self.0;
        let next = state.running.borrow_mut().pop_first();
        let ((time, _), read) = next.ok_or_else(|| io::Error::other("no read is running"))?;
        state.now.set(time);
        let Some(file) = read.file.upgrade() else {
            return Ok(());
        };
        // The bytes are the ones at the end of the read. So a change that comes too early, while
        // somebody still reads the old version, cannot stay hidden.
        let mut bytes: Rc<[u8]> = vec![0; read.len].into();
        let result = if read.fails {
            Err(ErrorKind::TimedOut.into())
        } else {
            file.borrow_mut()
                .read_at(read.offset, Rc::make_mut(&mut bytes))
        };
        state.events.borrow_mut().push(ReadEvent {
            time,
            file: read.name,
            offset: read.offset,
            is_error: result.is_err(),
        });
        read.completion.finish(result.map(|()| bytes));
        Ok(())
    }

    /// The generator is `SplitMix64`. It adds a constant to its state, and mixes the bits.
    fn random(&self) -> u64 {
        let state = self.0.random.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.0.random.set(state);
        let mixed = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }
}

#[derive(Debug)]
struct SimulatedFile {
    disk: SimulatedDisk,
    name: FileName,
    file: Rc<SharedFile>,
}

impl File for SimulatedFile {
    fn size(&mut self) -> io::Result<u64> {
        self.file.borrow_mut().size()
    }

    /// Waits for its own read. Other reads can end before, and their readers find them later.
    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let read = self.start_read(offset, bytes.len());
        loop {
            if let Poll::Ready(result) = read.poll() {
                bytes.copy_from_slice(&result?);
                return Ok(());
            }
            self.disk.wait()?;
        }
    }

    fn start_read(&mut self, offset: u64, len: usize) -> Completion {
        let state = &self.disk.0;
        let duration = SHORTEST_READ + self.disk.random() % EXTRA_TIME;
        let end = state.now.get() + Duration::from_nanos(duration);
        let number = state.started.get();
        state.started.set(number + 1);
        let completion = Completion::default();
        let read = RunningRead {
            file: Rc::downgrade(&self.file),
            name: self.name,
            offset,
            len,
            fails: self.disk.random() % 100 < state.error_percent.get().into(),
            completion: completion.clone(),
        };
        state.running.borrow_mut().insert((end, number), read);
        completion
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.file.borrow_mut().write_at(offset, bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.file.borrow_mut().set_size(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.file.borrow_mut().sync()
    }

    fn is_read_only(&self) -> bool {
        self.file.borrow().is_read_only()
    }

    fn try_lock(&mut self, lock: Lock) -> io::Result<bool> {
        self.file.borrow_mut().try_lock(lock)
    }

    fn unlock(&mut self) -> io::Result<()> {
        self.file.borrow_mut().unlock()
    }
}
