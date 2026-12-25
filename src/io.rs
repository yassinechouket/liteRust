//! Files that hold a database.
//!
//! The pager only uses the [`File`] trait. It does not know whether the bytes are on a
//! disk, in memory, or in a test that makes reads and writes fail.

use std::fmt::Debug;
use std::fs;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};

/// A file that is read and written at given positions.
///
/// Every method takes `&mut self`, because a file on a disk has one position that all
/// reads and writes share. So the compiler rejects two reads at the same time.
pub trait File: Debug {
    /// Returns the size in bytes.
    fn size(&mut self) -> io::Result<u64>;

    /// Fills `bytes` from the file, starting at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`ErrorKind::UnexpectedEof`] if the file ends too early.
    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()>;

    /// Writes all of `bytes`, starting at `offset`.
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;

    /// Cuts the file, or extends it with zeros.
    fn set_size(&mut self, size: u64) -> io::Result<()>;

    /// Waits until all earlier writes are on the disk.
    ///
    /// Without this call, the operating system may keep them in memory for a while. They
    /// are then lost if the power fails.
    fn sync(&mut self) -> io::Result<()>;
}

impl File for fs::File {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(bytes)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.write_all(bytes)
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        self.set_len(size)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

/// A file that exists only in memory.
#[derive(Debug, Clone, Default)]
pub struct MemoryFile {
    /// The content of the file.
    pub bytes: Vec<u8>,
}

impl File for MemoryFile {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.bytes.len() as u64)
    }

    fn read_at(&mut self, offset: u64, bytes: &mut [u8]) -> io::Result<()> {
        let stored = usize::try_from(offset)
            .ok()
            .and_then(|start| self.bytes.get(start..)?.get(..bytes.len()))
            .ok_or(ErrorKind::UnexpectedEof)?;
        bytes.copy_from_slice(stored);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| ErrorKind::FileTooLarge)?;
        let end = start + bytes.len();
        if end > self.bytes.len() {
            self.bytes.resize(end, 0);
        }
        self.bytes[start..end].copy_from_slice(bytes);
        Ok(())
    }

    fn set_size(&mut self, size: u64) -> io::Result<()> {
        let size = usize::try_from(size).map_err(|_| ErrorKind::FileTooLarge)?;
        self.bytes.resize(size, 0);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        Ok(())
    }
}
