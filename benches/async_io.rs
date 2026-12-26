//! Measures many scans at the same time, with reads in the background.
//!
//! Run it with `cargo bench --bench async_io`. It needs one to two minutes, and prints the tables
//! of `docs/benchmarks/step-11-async-io.md`.
//!
//! liteRust has no asynchronous disk for real files. This program brings its own, which uses a
//! thread for each running read. The database does not notice the difference, because it only
//! knows the traits `Disk` and `File`.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::slice;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::thread;

use common::{Engine, ROUNDS, Sqlite, TempDir, Times, timed};
use literust::io::{Completion, Disk, File, FileName, Lock};
use literust::pager::Pager;
use literust::{Database, Value};

const TABLES: usize = 16;
/// Each table has about 1,000 pages, which are 4 MB. That is more than the page cache can hold.
const ROWS: u32 = 9_000;
/// Reads without the cache of the operating system must start and end at such a border.
const SECTOR: usize = 4096;

fn main() {
    let dir = TempDir::new();
    let path = dir.join("tables.db");
    let expected = fill(&path);
    for source in [Source::Device, Source::Memory] {
        if source == Source::Device && !(CAN_READ_DIRECTLY && Handle::open(&path, source).is_ok()) {
            println!("Direct reads do not work here, so the table for the SSD is missing.");
            continue;
        }
        println!(
            "\n| {} | One after the other | At the same time | One thread for each |\n\
            |---|---|---|---|",
            match source {
                Source::Device => "Pages from the SSD",
                Source::Memory => "Pages from the memory of the operating system",
            }
        );
        for count in [1, 2, 4, 8, 16] {
            let queries: Vec<String> = (1..=count).map(query).collect();
            let answers = &expected[..count];
            let mut ways: [(Times, Way); 3] = [
                (Times::default(), one_after_the_other),
                (Times::default(), at_the_same_time),
                (Times::default(), one_thread_for_each),
            ];
            for round in 0..=ROUNDS {
                // Another one starts each time. The first round only warms up.
                ways.rotate_left(usize::from(round > 0));
                for (times, run) in &mut ways {
                    let (time, found) = timed(|| run(&path, source, &queries));
                    assert_eq!(found, answers);
                    if round > 0 {
                        times.0.push(time);
                    }
                }
            }
            ways.rotate_right(ROUNDS % 3);
            let [alone, together, threads] = ways.map(|(mut times, _)| times.show(1));
            let scans = if count == 1 { "scan" } else { "scans" };
            println!("| {count} {scans} | {alone} | {together} | {threads} |");
        }
    }
}

/// A way to run queries. It returns one value for each of them.
type Way = fn(&Path, Source, &[String]) -> Vec<Value>;

fn query(table: usize) -> String {
    format!("SELECT max(note) FROM t{table}")
}

/// Creates the tables, and returns the answer of SQLite for each query.
fn fill(path: &Path) -> Vec<Value> {
    let mut db = Sqlite::open(path);
    db.change("BEGIN");
    for table in 1..=TABLES {
        db.change(&format!(
            "CREATE TABLE t{table}(id INTEGER PRIMARY KEY, note TEXT);
            WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {ROWS})
            INSERT INTO t{table}
                SELECT i, printf('%05d %.400c', i * 7919 % 100003 + {table}, 'x') FROM n"
        ));
    }
    db.change("COMMIT");
    let answer = |table| db.0.query_row(&query(table), [], |row| row.get(0));
    (1..=TABLES)
        .map(|table| Value::Text(answer(table).unwrap()))
        .collect()
}

fn one_after_the_other(path: &Path, source: Source, queries: &[String]) -> Vec<Value> {
    let db = open(BlockingDisk::new(path, source));
    let first = |sql: &String| db.query(sql).unwrap().next().unwrap().unwrap().remove(0);
    queries.iter().map(first).collect()
}

fn at_the_same_time(path: &Path, source: Source, queries: &[String]) -> Vec<Value> {
    let db = open(ThreadedDisk::new(path, source, queries.len()));
    let mut running: Vec<_> = queries.iter().map(|sql| db.query(sql).unwrap()).collect();
    let mut found = vec![None; queries.len()];
    loop {
        for (rows, found) in running.iter_mut().zip(&mut found) {
            if found.is_none()
                && let Poll::Ready(row) = rows.poll_next()
            {
                *found = Some(row.unwrap().unwrap().remove(0));
            }
        }
        if found.iter().all(Option::is_some) {
            return found.into_iter().flatten().collect();
        }
        db.wait();
    }
}

fn one_thread_for_each(path: &Path, source: Source, queries: &[String]) -> Vec<Value> {
    thread::scope(|scope| {
        let start =
            |sql| scope.spawn(move || one_after_the_other(path, source, slice::from_ref(sql)));
        let threads: Vec<_> = queries.iter().map(start).collect();
        let results = threads.into_iter().map(|thread| thread.join().unwrap());
        results.flatten().collect()
    })
}

fn open(disk: impl Disk + 'static) -> Database {
    Database::new(Pager::new(Box::new(disk)).unwrap()).unwrap()
}

/// Where the bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// Every read goes to the device.
    Device,
    /// The operating system still has all pages from the last run.
    Memory,
}

/// One open file of the operating system.
#[derive(Debug)]
struct Handle {
    file: fs::File,
    source: Source,
}

impl Handle {
    fn open(path: &Path, source: Source) -> io::Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        if source == Source::Device {
            read_directly(&mut options);
        }
        let file = options.open(path)?;
        Ok(Self { file, source })
    }

    fn read(&self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        if self.source == Source::Memory {
            return read_exact_at(&self.file, offset, bytes);
        }
        // The memory must start at a border too.
        let len = bytes.len().next_multiple_of(SECTOR);
        let mut buffer = vec![0; len + SECTOR];
        let start = buffer.as_ptr().align_offset(SECTOR);
        let aligned = &mut buffer[start..start + len];
        read_exact_at(&self.file, offset, aligned)?;
        bytes.copy_from_slice(&aligned[..bytes.len()]);
        Ok(())
    }
}

#[cfg(windows)]
const CAN_READ_DIRECTLY: bool = true;

/// `FILE_FLAG_NO_BUFFERING`
#[cfg(windows)]
fn read_directly(options: &mut fs::OpenOptions) {
    std::os::windows::fs::OpenOptionsExt::custom_flags(options, 0x2000_0000);
}

#[cfg(windows)]
fn read_exact_at(file: &fs::File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    // A file on a disk returns fewer bytes only at its end.
    let len = std::os::windows::fs::FileExt::seek_read(file, bytes, offset)?;
    if len == bytes.len() {
        Ok(())
    } else {
        Err(ErrorKind::UnexpectedEof.into())
    }
}

#[cfg(unix)]
const CAN_READ_DIRECTLY: bool = cfg!(all(target_os = "linux", target_arch = "x86_64"));

/// `O_DIRECT`, which has another value on other processors.
#[cfg(unix)]
fn read_directly(options: &mut fs::OpenOptions) {
    std::os::unix::fs::OpenOptionsExt::custom_flags(options, 0o40000);
}

#[cfg(unix)]
fn read_exact_at(file: &fs::File, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, bytes, offset)
}

/// Only the database exists, and nobody changes it.
fn open_database<F: File + 'static>(
    name: FileName,
    open: impl FnOnce() -> io::Result<F>,
) -> io::Result<Option<Box<dyn File>>> {
    if name == FileName::Database {
        Ok(Some(Box::new(open()?)))
    } else {
        Ok(None)
    }
}

/// A disk like the one inside liteRust, which waits for each read.
#[derive(Debug)]
struct BlockingDisk {
    path: PathBuf,
    source: Source,
}

impl BlockingDisk {
    fn new(path: &Path, source: Source) -> Self {
        Self {
            path: path.to_owned(),
            source,
        }
    }
}

impl Disk for BlockingDisk {
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>> {
        open_database(name, || {
            Ok(BlockingFile(Handle::open(&self.path, self.source)?))
        })
    }

    fn create(&self, _: FileName) -> io::Result<Box<dyn File>> {
        Err(ErrorKind::Unsupported.into())
    }

    fn create_temporary(&self) -> io::Result<Box<dyn File>> {
        Err(ErrorKind::Unsupported.into())
    }
}

#[derive(Debug)]
struct BlockingFile(Handle);

impl File for BlockingFile {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.0.file.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.0.read(offset, bytes)
    }

    fn write_at(&mut self, _: u64, _: &[u8]) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    fn set_size(&mut self, _: u64) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn try_lock(&mut self, _: Lock) -> io::Result<bool> {
        Ok(true)
    }

    fn unlock(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A disk that gives its reads to other threads.
///
/// The threads only see offsets and bytes. The database stays on the thread that opened it.
#[derive(Debug, Clone)]
struct ThreadedDisk(Rc<Shared>);

#[derive(Debug)]
struct Shared {
    blocking: BlockingDisk,
    requests: Sender<Request>,
    replies: Receiver<Reply>,
    running: RefCell<HashMap<u64, Completion>>,
    next_id: Cell<u64>,
}

#[derive(Debug)]
struct Request {
    id: u64,
    offset: u64,
    len: usize,
}

type Reply = (u64, io::Result<Vec<u8>>);

impl ThreadedDisk {
    fn new(path: &Path, source: Source, threads: usize) -> Self {
        let (requests, inbox) = channel::<Request>();
        let (outbox, replies) = channel();
        let inbox = Arc::new(Mutex::new(inbox));
        for _ in 0..threads {
            // Windows does the reads of one handle one after the other, so each thread needs its own.
            let handle = Handle::open(path, source).unwrap();
            let (inbox, outbox) = (Arc::clone(&inbox), outbox.clone());
            thread::spawn(move || {
                loop {
                    let request = inbox.lock().unwrap().recv();
                    let Ok(Request { id, offset, len }) = request else {
                        return; // the disk is closed
                    };
                    let mut bytes = vec![0; len];
                    let result = handle.read(offset, &mut bytes).map(|()| bytes);
                    let _ = outbox.send((id, result)); // maybe nobody wants it any more
                }
            });
        }
        Self(Rc::new(Shared {
            blocking: BlockingDisk::new(path, source),
            requests,
            replies,
            running: RefCell::default(),
            next_id: Cell::default(),
        }))
    }

    fn start_read(&self, offset: u64, len: usize) -> Completion {
        let id = self.0.next_id.get();
        self.0.next_id.set(id + 1);
        let completion = Completion::default();
        let mut running = self.0.running.borrow_mut();
        running.insert(id, completion.clone());
        let request = Request { id, offset, len };
        self.0.requests.send(request).expect("the threads run");
        completion
    }

    fn finish(&self, (id, result): Reply) {
        let completion = self.0.running.borrow_mut().remove(&id);
        let completion = completion.expect("each read ends once");
        completion.finish(result.map(Rc::from));
    }
}

impl Disk for ThreadedDisk {
    fn open(&self, name: FileName) -> io::Result<Option<Box<dyn File>>> {
        open_database(name, || {
            let BlockingDisk { path, source } = &self.0.blocking;
            Ok(ThreadedFile {
                disk: self.clone(),
                blocking: BlockingFile(Handle::open(path, *source)?),
            })
        })
    }

    fn create(&self, name: FileName) -> io::Result<Box<dyn File>> {
        self.0.blocking.create(name)
    }

    fn create_temporary(&self) -> io::Result<Box<dyn File>> {
        self.0.blocking.create_temporary()
    }

    fn wait(&self) -> io::Result<()> {
        if self.0.running.borrow().is_empty() {
            return Err(io::Error::other("no read is running"));
        }
        self.finish(self.0.replies.recv().expect("the threads run"));
        while let Ok(reply) = self.0.replies.try_recv() {
            self.finish(reply); // it was finished at the same time
        }
        Ok(())
    }
}

#[derive(Debug)]
struct ThreadedFile {
    disk: ThreadedDisk,
    blocking: BlockingFile,
}

impl File for ThreadedFile {
    fn size(&mut self) -> io::Result<u64> {
        self.blocking.size()
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.blocking.read_at(offset, bytes)
    }

    fn start_read(&mut self, offset: u64, len: usize) -> Completion {
        self.disk.start_read(offset, len)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.blocking.write_at(offset, bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.blocking.set_size(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.blocking.sync()
    }

    fn try_lock(&mut self, lock: Lock) -> io::Result<bool> {
        self.blocking.try_lock(lock)
    }

    fn unlock(&mut self) -> io::Result<()> {
        self.blocking.unlock()
    }
}
