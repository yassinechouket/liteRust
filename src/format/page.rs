//! Page numbers and the header at the start of every B-tree page.

use std::num::NonZeroU32;

use crate::format::header;
use crate::{Error, Result};

/// The number of a page. Pages count from 1, and the format uses 0 for "no page".
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PageNo(NonZeroU32);

impl PageNo {
    /// Page 1 holds the database header and the root of `sqlite_schema`.
    pub const FIRST: Self = Self(NonZeroU32::MIN);

    /// Returns `None` for 0.
    pub fn new(number: u32) -> Option<Self> {
        NonZeroU32::new(number).map(Self)
    }

    /// Returns the number.
    pub fn get(self) -> u32 {
        self.0.get()
    }
}

/// What a B-tree page stores.
///
/// Tables keep whole rows in their leaves. Indexes keep only keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    /// Type byte 0x0d. Holds rows.
    TableLeaf,
    /// Type byte 0x0a. Holds index keys.
    IndexLeaf,
    /// Type byte 0x05. Holds rowids that guide a search to a child page.
    TableInterior {
        /// The child for keys larger than every key on this page.
        right_child: PageNo,
    },
    /// Type byte 0x02. Holds index keys that also guide a search to a child page.
    IndexInterior {
        /// The child for keys larger than every key on this page.
        right_child: PageNo,
    },
}

impl PageKind {
    /// Returns true for a page of a table and false for a page of an index.
    pub fn is_table(self) -> bool {
        matches!(self, Self::TableLeaf | Self::TableInterior { .. })
    }
}

const TABLE_LEAF: u8 = 0x0d;

/// The header of a B-tree page. It uses 8 bytes on a leaf and 12 on an interior page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageHeader {
    /// What the page stores.
    pub kind: PageKind,
    /// The offset of the first free block inside the cell area, if there is one.
    pub first_freeblock: Option<u16>,
    /// The number of cells, which are rows or keys.
    pub cell_count: u16,
    /// The offset where the cell area starts. An empty 65,536-byte page needs a `u32`.
    pub content_start: u32,
    /// The total size of free gaps that are too small to be free blocks.
    pub fragmented_bytes: u8,
    /// The offset of the array that holds one 2-byte offset for each cell.
    pub cell_pointers_start: usize,
}

impl PageHeader {
    /// Parses the header of page `number` from the bytes of the whole page.
    pub fn parse(number: PageNo, page: &[u8]) -> Result<Self> {
        const TOO_SHORT: Error = Error::Corrupt("page is too short for its header");

        let start = Self::start(number);
        let bytes = page.get(start..).ok_or(TOO_SHORT)?;

        let &[
            kind,
            free_hi,
            free_lo,
            count_hi,
            count_lo,
            content_hi,
            content_lo,
            fragmented_bytes,
        ] = bytes.first_chunk().ok_or(TOO_SHORT)?;
        let right_child = || {
            let number = bytes
                .get(8..12)
                .and_then(<[u8]>::first_chunk)
                .ok_or(TOO_SHORT)?;
            PageNo::new(u32::from_be_bytes(*number))
                .ok_or(Error::Corrupt("interior page has no right child"))
        };
        let (kind, header_len) = match kind {
            TABLE_LEAF => (PageKind::TableLeaf, 8),
            0x0a => (PageKind::IndexLeaf, 8),
            0x05 => (
                PageKind::TableInterior {
                    right_child: right_child()?,
                },
                12,
            ),
            0x02 => (
                PageKind::IndexInterior {
                    right_child: right_child()?,
                },
                12,
            ),
            _ => return Err(Error::Corrupt("unknown page type")),
        };
        if number == PageNo::FIRST && !kind.is_table() {
            return Err(Error::Corrupt("page 1 must belong to a table"));
        }

        let first_freeblock = u16::from_be_bytes([free_hi, free_lo]);
        let cell_count = u16::from_be_bytes([count_hi, count_lo]);
        let content_start = match u16::from_be_bytes([content_hi, content_lo]) {
            0 => 65_536, // 65,536 does not fit in 2 bytes, so the format writes 0
            offset => u32::from(offset),
        };

        let cell_pointers_start = start + header_len;
        let cell_pointers_end = cell_pointers_start + 2 * usize::from(cell_count);
        if cell_pointers_end > content_start as usize || content_start as usize > page.len() {
            return Err(Error::Corrupt(
                "cell area overlaps the page header or the page end",
            ));
        }

        Ok(Self {
            kind,
            first_freeblock: (first_freeblock != 0).then_some(first_freeblock),
            cell_count,
            content_start,
            fragmented_bytes,
            cell_pointers_start,
        })
    }

    /// Turns a page of zeros into a table leaf without cells.
    pub fn init_table_leaf(number: PageNo, page: &mut [u8]) {
        let start = Self::start(number);
        // The cells will grow from the end of the page towards its start.
        let content_start = u16::try_from(page.len()).unwrap_or(0); // 0 means 65,536
        page[start] = TABLE_LEAF;
        page[start + 5..start + 7].copy_from_slice(&content_start.to_be_bytes());
    }

    /// Returns the offset of the header. The database header comes first on page 1.
    fn start(number: PageNo) -> usize {
        if number == PageNo::FIRST {
            header::LEN
        } else {
            0
        }
    }

    /// Returns the size of the gap between the cell pointers and the cells.
    pub fn gap(&self) -> usize {
        let cell_pointers_end = self.cell_pointers_start + 2 * usize::from(self.cell_count);
        self.content_start as usize - cell_pointers_end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE_2: PageNo = PageNo(NonZeroU32::new(2).unwrap());

    fn page(size: usize, header: &[u8]) -> Vec<u8> {
        let mut page = vec![0; size];
        page[..header.len()].copy_from_slice(header);
        page
    }

    #[test]
    fn parses_the_page_from_lesson_0() {
        let page = page(4096, &[0x0d, 0, 0, 0, 3, 0x0f, 0xde, 0]);
        let header = PageHeader::parse(PAGE_2, &page).unwrap();
        assert_eq!(header.kind, PageKind::TableLeaf);
        assert_eq!(header.cell_count, 3);
        assert_eq!(header.content_start, 4062);
        assert_eq!(header.first_freeblock, None);
        assert_eq!(header.gap(), 4062 - 8 - 3 * 2);
    }

    #[test]
    fn an_interior_page_has_a_right_child() {
        let page = page(512, &[0x05, 0, 0, 0, 0, 2, 0, 0, 0, 0, 1, 7]);
        let right_child = PageNo::new(0x107).unwrap();
        let header = PageHeader::parse(PAGE_2, &page).unwrap();
        assert_eq!(header.kind, PageKind::TableInterior { right_child });
        assert_eq!(header.cell_pointers_start, 12);
    }

    #[test]
    fn content_start_zero_means_65536() {
        let header = PageHeader::parse(PAGE_2, &page(65_536, &[0x0d])).unwrap();
        assert_eq!(header.content_start, 65_536);
        assert!(PageHeader::parse(PAGE_2, &page(4096, &[0x0d])).is_err());
    }

    #[test]
    fn rejects_broken_pages() {
        let cases: [(&str, Vec<u8>); 6] = [
            (
                "pointers overlap cells after a 12-byte header",
                page(512, &[0x05, 0, 0, 0, 1, 0, 12, 0, 0, 0, 0, 9]),
            ),
            ("7 bytes", vec![0x0d; 7]),
            ("unknown type", page(512, &[0x0c, 0, 0, 0, 0, 2, 0, 0])),
            ("no right child", page(512, &[0x02, 0, 0, 0, 0, 2, 0, 0])),
            (
                "pointers overlap cells",
                page(512, &[0x0d, 0, 0, 1, 0, 0, 100, 0]),
            ),
            (
                "cells start after the page",
                page(512, &[0x0d, 0, 0, 0, 0, 2, 1, 0]),
            ),
        ];
        for (name, page) in cases {
            let result = PageHeader::parse(PAGE_2, &page);
            assert!(
                matches!(result, Err(Error::Corrupt(_))),
                "{name}: {result:?}"
            );
        }
    }
}
