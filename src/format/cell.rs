//! Cells, which are the entries of a B-tree page.
//!
//! ```text
//! table leaf      | record length | rowid | record ... | first overflow page |
//! table interior  | left child | rowid |
//! index leaf      | record length | record ... | first overflow page |
//! index interior  | left child | record length | record ... | first overflow page |
//! ```
//!
//! The lengths and rowids are varints. Page numbers use 4 bytes. The overflow
//! page is present only when the record does not fit on the page.
//!
//! An index has no rowid of its own, because the last value of its record is the rowid of the
//! table. Its interior cells are the same as its leaf cells, with a child in front of them.

use crate::format::page::PageNo;
use crate::format::varint;
use crate::{Error, Result};

const CUT_SHORT: Error = Error::Corrupt("a cell is cut short");

/// The longest record that the format allows, in bytes.
const MAX_RECORD_LEN: u64 = 0x7fff_ffff;

/// The smallest space that a cell uses, in bytes.
///
/// When SQLite deletes a cell, it writes 4 bytes about the free space into the gap.
pub const MIN_LEN: usize = 4;

/// The part of a record that is on the page, and the way to the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Payload<'page> {
    /// The length of the whole record, including the part on overflow pages.
    pub record_len: usize,
    /// The start of the record, or all of it if there is no overflow page.
    pub local: &'page [u8],
    /// The page where the record continues.
    pub first_overflow_page: Option<PageNo>,
}

impl<'a> Payload<'a> {
    /// Returns a payload that has the whole record.
    pub(crate) fn complete(record: &'a [u8]) -> Self {
        Self {
            record_len: record.len(),
            local: record,
            first_overflow_page: None,
        }
    }
}

impl<'page> Payload<'page> {
    /// Parses a record at the start of `bytes`. Also returns the bytes after it.
    fn parse(
        bytes: &'page [u8],
        record_len: u64,
        local_len: impl FnOnce(usize) -> usize,
    ) -> Result<(Self, &'page [u8])> {
        let record_len = Some(record_len)
            .filter(|&len| len <= MAX_RECORD_LEN)
            .and_then(|len| usize::try_from(len).ok())
            .ok_or_else(|| Error::Corrupt("a record is longer than the format allows"))?;
        let (local, mut rest) = bytes
            .split_at_checked(local_len(record_len))
            .ok_or_else(|| CUT_SHORT)?;
        let mut first_overflow_page = None;
        if local.len() < record_len {
            first_overflow_page = Some(read_page_no(rest)?);
            rest = &rest[4..];
        }
        let payload = Self {
            record_len,
            local,
            first_overflow_page,
        };
        Ok((payload, rest))
    }
}

/// A cell of a table leaf, which holds one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeafCell<'page> {
    /// The key of the row.
    pub rowid: i64,
    /// The record with the values.
    pub payload: Payload<'page>,
    /// The number of bytes that the cell uses on the page.
    pub size: usize,
}

impl<'page> LeafCell<'page> {
    /// Parses the cell at the start of `bytes`, which ends where the page ends.
    pub fn parse(bytes: &'page [u8], usable_size: usize) -> Result<Self> {
        let whole = bytes;
        let (record_len, used) = varint::read(bytes).ok_or_else(|| CUT_SHORT)?;
        let bytes = &bytes[used..];
        let (rowid, used) = varint::read(bytes).ok_or_else(|| CUT_SHORT)?;
        let bytes = &bytes[used..];
        let (payload, rest) = Payload::parse(bytes, record_len, |len| local_len(len, usable_size))?;
        Ok(Self {
            rowid: rowid.cast_signed(),
            payload,
            size: (whole.len() - rest.len()).max(MIN_LEN),
        })
    }
}

/// A cell of an index page, which holds one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexCell<'page> {
    /// The record with the values of the key and the rowid.
    pub payload: Payload<'page>,
    /// The number of bytes that the cell uses on the page, together with the child.
    pub size: usize,
}

impl<'page> IndexCell<'page> {
    /// Parses the cell at the start of `bytes`, which ends where the page ends.
    ///
    /// `child_len` is the length of the child in front of the entry: 4 on an interior page, and
    /// 0 on a leaf.
    pub fn parse(bytes: &'page [u8], child_len: usize, usable_size: usize) -> Result<Self> {
        let entry = bytes.get(child_len..).ok_or_else(|| CUT_SHORT)?;
        let (record_len, used) = varint::read(entry).ok_or_else(|| CUT_SHORT)?;
        let local_len = |len| index_local_len(len, usable_size);
        let (payload, rest) = Payload::parse(&entry[used..], record_len, local_len)?;
        Ok(Self {
            payload,
            size: (bytes.len() - rest.len()).max(MIN_LEN),
        })
    }
}

/// A cell of a table interior page, which guides a search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteriorCell {
    /// The page that holds the rows up to and including `rowid`.
    pub left_child: PageNo,
    /// The largest rowid that `left_child` may hold. The row itself may be deleted.
    pub rowid: i64,
    /// The number of bytes that the cell uses on the page.
    pub size: usize,
}

impl InteriorCell {
    /// Creates a cell with a rowid in the shortest form.
    pub fn new(left_child: PageNo, rowid: i64) -> Self {
        Self {
            left_child,
            rowid,
            size: 4 + varint::len(rowid.cast_unsigned()),
        }
    }

    /// Parses the cell at the start of `bytes`.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let left_child = read_page_no(bytes)?;
        let (rowid, used) = varint::read(&bytes[4..]).ok_or_else(|| CUT_SHORT)?;
        Ok(Self {
            left_child,
            rowid: rowid.cast_signed(),
            size: 4 + used,
        })
    }

    /// Returns the bytes to store on a page.
    pub fn to_bytes(self) -> Vec<u8> {
        let mut bytes = self.left_child.get().to_be_bytes().to_vec();
        varint::write(self.rowid.cast_unsigned(), &mut bytes);
        bytes
    }
}

/// Reads the child from the bytes of an interior cell. Tables and indexes have it in the same
/// place.
pub(crate) fn left_child(cell: &[u8]) -> Result<PageNo> {
    read_page_no(cell)
}

/// Changes the child in the bytes of an interior cell.
pub(crate) fn set_left_child(cell: &mut [u8], child: PageNo) {
    cell[..4].copy_from_slice(&child.get().to_be_bytes());
}

/// Returns the bytes of an interior cell: a child, and then the key.
pub(crate) fn with_left_child(child: PageNo, key: &[u8]) -> Vec<u8> {
    let mut cell = child.get().to_be_bytes().to_vec();
    cell.extend_from_slice(key);
    cell
}

fn read_page_no(bytes: &[u8]) -> Result<PageNo> {
    let number = bytes.first_chunk().ok_or_else(|| CUT_SHORT)?;
    PageNo::new(u32::from_be_bytes(*number))
        .ok_or_else(|| Error::Corrupt("a cell points to page 0, which does not exist"))
}

/// Returns how many bytes of a record stay on a table leaf.
///
/// The rest goes to overflow pages, which hold `usable_size - 4` bytes each.
/// SQLite keeps the bytes that would not fill a whole overflow page on the leaf,
/// unless that is more than a leaf cell may hold.
pub fn local_len(record_len: usize, usable_size: usize) -> usize {
    local_len_up_to(usable_size - 35, record_len, usable_size)
}

/// Returns how many bytes of a record stay on an index page.
///
/// The limit is lower than for a table, so that every page has space for at least four entries.
/// With fewer entries, a search would exclude too little on each page.
pub fn index_local_len(record_len: usize, usable_size: usize) -> usize {
    local_len_up_to((usable_size - 12) * 64 / 255 - 23, record_len, usable_size)
}

fn local_len_up_to(max: usize, record_len: usize, usable_size: usize) -> usize {
    if record_len <= max {
        return record_len;
    }
    let min = (usable_size - 12) * 32 / 255 - 23;
    let without_partial_page = min + (record_len - min) % (usable_size - 4);
    if without_partial_page <= max {
        without_partial_page
    } else {
        min
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_row_from_lesson_0() {
        let bytes = b"\x0a\x03\x04\x00\x17\x01grace\x55, and then the next cell";
        let cell = LeafCell::parse(bytes, 4096).unwrap();
        assert_eq!(cell.rowid, 3);
        assert_eq!(cell.payload.local, b"\x04\x00\x17\x01grace\x55");
        assert_eq!(cell.payload.first_overflow_page, None);
    }

    #[test]
    fn parses_an_interior_cell_with_a_negative_rowid() {
        let bytes = [0, 0, 1, 2, 255, 255, 255, 255, 255, 255, 255, 255, 254];
        let cell = InteriorCell::parse(&bytes).unwrap();
        assert_eq!(cell.left_child.get(), 0x102);
        assert_eq!(cell.rowid, -2);
    }

    #[test]
    fn rejects_broken_cells() {
        // A record of 100 bytes, of which only 2 are there.
        assert!(LeafCell::parse(&[100, 1, 0xaa, 0xbb], 512).is_err());
        // A record that needs an overflow page, with page number 0.
        let mut no_overflow_page = vec![0x84, 0x00, 1];
        no_overflow_page.resize(400, 0);
        assert!(LeafCell::parse(&no_overflow_page, 512).is_err());
        // A record of 2^31 bytes, which is one more than SQLite allows.
        let mut too_long = vec![0x88, 0x80, 0x80, 0x80, 0x00];
        too_long.resize(512, 1);
        assert!(matches!(
            LeafCell::parse(&too_long, 512),
            Err(Error::Corrupt("a record is longer than the format allows"))
        ));
        assert!(LeafCell::parse(&[], 512).is_err());
        assert!(LeafCell::parse(&[5], 512).is_err());

        assert!(InteriorCell::parse(&[0, 0, 1]).is_err());
        assert!(InteriorCell::parse(&[0, 0, 0, 1]).is_err());
        assert!(InteriorCell::parse(&[0, 0, 0, 0, 9]).is_err());
    }
}
