use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use rusqlite::types::FromSql;

/// A database file that is deleted when the test ends.
pub struct TempDb(PathBuf);

impl TempDb {
    /// `name` must be unique among all tests, because tests run at the same time.
    pub fn new(name: &str) -> Self {
        let db = Self(Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.db")));
        db.remove_files();
        db
    }

    /// Runs `sql` in real SQLite and closes the connection, so the file is complete.
    pub fn create(name: &str, sql: &str) -> Self {
        let db = Self::new(name);
        db.connect().execute_batch(sql).unwrap();
        db
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn wal_path(&self) -> PathBuf {
        self.0.with_extension("db-wal")
    }

    pub fn connect(&self) -> Connection {
        Connection::open(&self.0).unwrap()
    }

    pub fn read(&self) -> Vec<u8> {
        fs::read(&self.0).unwrap()
    }

    pub fn write(&self, bytes: &[u8]) {
        fs::write(&self.0, bytes).unwrap();
    }

    fn remove_files(&self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut path = self.0.clone().into_os_string();
            path.push(suffix);
            // Most of these files do not exist.
            let _ = fs::remove_file(path);
        }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        self.remove_files();
    }
}

pub fn pragma<T: FromSql>(conn: &Connection, name: &str) -> T {
    conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
        .unwrap()
}

/// `SplitMix64`, a small random number generator. The same seed gives the same numbers.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Returns a number from 0 to `limit - 1`.
    pub fn below(&mut self, limit: usize) -> usize {
        usize::try_from(self.next() % limit as u64).unwrap()
    }
}
