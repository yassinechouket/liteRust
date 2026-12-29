//! The bytes of the write-ahead log.
//!
//! The file starts with a header of 32 bytes. After it come the frames. Each frame has a header
//! of 24 bytes and one whole page:
//!
//! ```text
//! | log header | frame header | page 3 | frame header | page 1 | frame header | page 3 | ...
//!                commit: no              commit: yes             commit: no
//! ```
//!
//! All numbers are stored with the high byte first, as in the database.

use crate::format::header::PageSize;
use crate::format::page::{PageNo, read_u32};
use crate::{Error, Result};

/// The length of the log header in bytes.
pub const HEADER_LEN: usize = 32;

/// The length of a frame header in bytes.
pub const FRAME_HEADER_LEN: usize = 24;

/// Where the `-shm` file has the checksum of the last frame that SQLite knows.
pub(crate) const LIST_CHECKSUM: u64 = 24;

/// The first four bytes. The last bit says how the checksums read the pages.
const MAGIC: u32 = 0x377f_0682;

/// The version of the format. There has only been one.
const VERSION: u32 = 3_007_000;

/// Two sums over all bytes of the log up to some place.
///
/// Each checksum starts from the one before it. So it does not only prove that a frame is
/// complete. It also proves that the same frames are in front of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Checksum(u32, u32);

impl Checksum {
    /// Adds bytes to the sums. The number of bytes must be a multiple of 8.
    #[must_use]
    pub fn add(self, order: ByteOrder, bytes: &[u8]) -> Self {
        debug_assert_eq!(bytes.len() % 8, 0);
        let read = match order {
            ByteOrder::LowFirst => u32::from_le_bytes,
            ByteOrder::HighFirst => u32::from_be_bytes,
        };
        let Self(mut a, mut b) = self;
        for pair in bytes.as_chunks::<8>().0 {
            let [b0, b1, b2, b3, b4, b5, b6, b7] = *pair;
            // The sum `b` contains every earlier `a`, so the order of the bytes matters.
            a = a.wrapping_add(read([b0, b1, b2, b3])).wrapping_add(b);
            b = b.wrapping_add(read([b4, b5, b6, b7])).wrapping_add(a);
        }
        Self(a, b)
    }

    pub(crate) fn from_bytes(bytes: [u8; 8]) -> Self {
        Self(read_u32(&bytes, 0), read_u32(&bytes, 4))
    }

    /// Reads a checksum from the `-shm` file, which has the numbers as they are in memory.
    pub(crate) fn from_memory(bytes: [u8; 8]) -> Self {
        let (numbers, _) = bytes.as_chunks();
        Self(
            u32::from_ne_bytes(numbers[0]),
            u32::from_ne_bytes(numbers[1]),
        )
    }

    pub(crate) fn read(bytes: &[u8], at: usize) -> Self {
        Self(read_u32(bytes, at), read_u32(bytes, at + 4))
    }

    pub(crate) fn write(self, bytes: &mut [u8]) {
        bytes[..4].copy_from_slice(&self.0.to_be_bytes());
        bytes[4..8].copy_from_slice(&self.1.to_be_bytes());
    }
}

/// How the checksums turn four bytes into a number.
///
/// SQLite uses the order of the processor that starts the log, because this is the fastest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteOrder {
    /// The low byte is first, as on almost every computer today.
    LowFirst,
    /// The high byte is first.
    HighFirst,
}

/// The start of the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalHeader {
    /// How the checksums read numbers.
    pub byte_order: ByteOrder,
    /// The size of the page in each frame.
    pub page_size: PageSize,
    /// How often the log has started again after a checkpoint.
    pub checkpoints: u32,
    /// Two random numbers, which are also in every frame. A frame with other numbers is from an
    /// earlier use of the file.
    pub salt: [u8; 8],
}

impl WalHeader {
    /// Starts a new log. `salt` must be random.
    pub fn new(page_size: PageSize, salt: [u8; 8]) -> Self {
        Self {
            byte_order: ByteOrder::LowFirst,
            page_size,
            checkpoints: 0,
            salt,
        }
    }

    /// Returns the bytes of the header, and the checksum where the first frame goes on.
    pub fn to_bytes(self) -> ([u8; HEADER_LEN], Checksum) {
        let mut bytes = [0; HEADER_LEN];
        let order_bit = u32::from(self.byte_order == ByteOrder::HighFirst);
        bytes[..4].copy_from_slice(&(MAGIC | order_bit).to_be_bytes());
        bytes[4..8].copy_from_slice(&VERSION.to_be_bytes());
        bytes[8..12].copy_from_slice(&self.page_size.get().to_be_bytes());
        bytes[12..16].copy_from_slice(&self.checkpoints.to_be_bytes());
        bytes[16..24].copy_from_slice(&self.salt);
        let checksum = Checksum::default().add(self.byte_order, &bytes[..24]);
        checksum.write(&mut bytes[24..]);
        (bytes, checksum)
    }

    /// Parses the header. Returns `None` if the log has no valid data.
    ///
    /// This is not an error. A crash can happen while the header is written, and then no
    /// transaction in this log is complete.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] if a newer version of SQLite wrote the log.
    pub fn parse(bytes: &[u8; HEADER_LEN]) -> Result<Option<Self>> {
        let byte_order = match read_u32(bytes, 0) ^ MAGIC {
            0 => ByteOrder::LowFirst,
            1 => ByteOrder::HighFirst,
            _ => return Ok(None),
        };
        let Some(page_size) = PageSize::new(read_u32(bytes, 8)) else {
            return Ok(None);
        };
        let checksum = Checksum::default().add(byte_order, &bytes[..24]);
        if checksum != Checksum::read(bytes, 24) {
            return Ok(None);
        }
        if read_u32(bytes, 4) != VERSION {
            return Err(Error::Unsupported("a newer format of the -wal file"));
        }
        let mut salt = [0; 8];
        salt.copy_from_slice(&bytes[16..24]);
        Ok(Some(Self {
            byte_order,
            page_size,
            checkpoints: read_u32(bytes, 12),
            salt,
        }))
    }

    /// Returns the length of a frame with its page.
    pub fn frame_len(&self) -> usize {
        FRAME_HEADER_LEN + self.page_size.get() as usize
    }

    /// Returns where a frame starts in the file. The first frame has the number 0.
    pub fn frame_offset(&self, frame: u64) -> u64 {
        HEADER_LEN as u64 + frame * self.frame_len() as u64
    }

    /// Fills in the header of a frame whose page is already there. Returns the new checksum.
    ///
    /// `commit` is the number of pages in the database if a transaction ends here.
    pub fn seal_frame(
        &self,
        frame: &mut [u8],
        page: PageNo,
        commit: Option<u32>,
        before: Checksum,
    ) -> Checksum {
        frame[..4].copy_from_slice(&page.get().to_be_bytes());
        frame[4..8].copy_from_slice(&commit.unwrap_or(0).to_be_bytes());
        frame[8..16].copy_from_slice(&self.salt);
        let checksum = self.frame_checksum(frame, before);
        checksum.write(&mut frame[16..24]);
        checksum
    }

    /// Reads a frame. Returns `None` if it is damaged, incomplete, or from an earlier log.
    pub fn open_frame(&self, frame: &[u8], before: Checksum) -> Option<Frame> {
        let page = PageNo::new(read_u32(frame, 0))?;
        let checksum = self.frame_checksum(frame, before);
        let is_valid = frame[8..16] == self.salt && checksum == Checksum::read(frame, 16);
        is_valid.then(|| Frame {
            page,
            commit: Some(read_u32(frame, 4)).filter(|&count| count != 0),
            checksum,
        })
    }

    /// The checksum leaves out the salt, which is compared, and the checksum itself.
    fn frame_checksum(&self, frame: &[u8], before: Checksum) -> Checksum {
        self.page_start(frame, before)
            .add(self.byte_order, &frame[FRAME_HEADER_LEN..])
    }

    /// Returns the checksum up to the page in a frame. If you add the page, you get the one of the
    /// whole frame.
    pub(crate) fn page_start(&self, frame: &[u8], before: Checksum) -> Checksum {
        before.add(self.byte_order, &frame[..8])
    }
}

/// What a valid frame says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    /// The page that is in the frame.
    pub page: PageNo,
    /// The number of pages in the database if this frame ends a transaction.
    pub commit: Option<u32>,
    /// The checksum of the log up to the end of this frame.
    pub checksum: Checksum,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_version_is_an_error_but_damage_is_not() {
        let (mut bytes, _) = WalHeader::new(PageSize::DEFAULT, [1; 8]).to_bytes();
        assert!(matches!(WalHeader::parse(&bytes), Ok(Some(_))));
        bytes[7] += 1; // the version
        assert!(matches!(WalHeader::parse(&bytes), Ok(None)));
        let checksum = Checksum::default().add(ByteOrder::LowFirst, &bytes[..24]);
        checksum.write(&mut bytes[24..]);
        assert!(matches!(
            WalHeader::parse(&bytes),
            Err(Error::Unsupported(_))
        ));
    }
}
