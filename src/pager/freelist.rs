//! The free pages of a database, which are waiting to be used again.
//!
//! Pages in the middle of a file can become free, but a file can only shrink at its end.
//! SQLite therefore keeps free pages in the file, as a list inside the free pages:
//!
//! ```text
//! database header          trunk page 9              trunk page 4
//! | first trunk: 9 | --->  | next: 4 | count: 3 | --->  | next: 0 | count: 2 |
//! | free pages: 7  |       | 12 | 7 | 31        |       | 5 | 8              |
//! ```
//!
//! A trunk page holds the numbers of other free pages, which are called leaves. The
//! content of a leaf has no meaning, so nobody has to read or write it.

use crate::format::page::PageNo;
use crate::pager::Pager;
use crate::{Error, Result};

/// The largest number of pages that SQLite allows in a database.
const MAX_PAGES: u64 = 0xffff_fffe;

/// The byte at this offset has a special meaning: some systems use it for file locks.
/// No page that contains it may hold data.
const LOCK_BYTE: u64 = 0x4000_0000;

const BAD_LIST: Error = Error::Corrupt("the list of free pages is damaged");

/// The start of a trunk page.
struct Trunk {
    next: Option<PageNo>,
    /// The number of leaves on this page.
    leaves: usize,
    /// The number of leaves that fit on this page.
    places: usize,
}

impl Trunk {
    fn parse(page: &[u8]) -> Result<Self> {
        let trunk = Self {
            next: PageNo::new(read_u32(page, 0)),
            leaves: read_u32(page, 4) as usize,
            places: page.len() / 4 - 2,
        };
        if trunk.leaves > trunk.places {
            return Err(BAD_LIST);
        }
        Ok(trunk)
    }

    /// Returns the offset of the number of a leaf.
    fn leaf_offset(leaf: usize) -> usize {
        8 + 4 * leaf
    }
}

impl Pager {
    /// Returns a page to write to, which is full of zeros.
    ///
    /// The page comes from the list of free pages. If the list is empty, the database grows.
    pub fn allocate_page(&mut self) -> Result<PageNo> {
        self.check_writable()?;
        let number = match self.first_trunk()? {
            Some(trunk) => self.take_free_page(trunk)?,
            None => self.grow()?,
        };
        self.insert_new_page(number);
        Ok(number)
    }

    /// Gives a page back, so that a later allocation can use it.
    ///
    /// The caller must make sure that nothing in the database points to the page.
    pub fn free_page(&mut self, number: PageNo) -> Result<()> {
        self.check_writable()?;
        if !self.can_be_free(number) {
            return Err(Error::Corrupt("a page that cannot be free was freed"));
        }
        let first = self.first_trunk()?;
        if let Some(first) = first {
            let trunk = Trunk::parse(&self.read_page(first)?)?;
            // SQLite leaves the last 6 places empty, because versions before 3.6.0
            // reported a full trunk page as corruption.
            if trunk.leaves < trunk.places - 6 {
                let page = self.change_page(first)?;
                write_u32(page, 4, read_u32(page, 4) + 1);
                write_u32(page, Trunk::leaf_offset(trunk.leaves), number.get());
                self.state.get_mut().cache.remove(number);
                self.header.freelist_count += 1;
                return Ok(());
            }
        }
        // There is no trunk page with space, so this page becomes one.
        write_u32(
            self.insert_new_page(number),
            0,
            first.map_or(0, PageNo::get),
        );
        self.header.first_freelist_page = Some(number);
        self.header.freelist_count += 1;
        Ok(())
    }

    /// Returns the first trunk page, or `None` if there are no free pages.
    fn first_trunk(&self) -> Result<Option<PageNo>> {
        let count = u64::from(self.header.freelist_count);
        match self.header.first_freelist_page {
            None if count == 0 => Ok(None),
            Some(trunk) if (1..self.page_count).contains(&count) => Ok(Some(trunk)),
            _ => Err(BAD_LIST),
        }
    }

    /// Takes a leaf of the first trunk page, or the trunk page itself if it has no leaves.
    fn take_free_page(&mut self, first: PageNo) -> Result<PageNo> {
        let page = self.read_page(first)?;
        let trunk = Trunk::parse(&page)?;
        let last_leaf = trunk.leaves.checked_sub(1);
        let number = match last_leaf {
            Some(leaf) => PageNo::new(read_u32(&page, Trunk::leaf_offset(leaf))),
            None => Some(first),
        };
        // A trunk page that is its own leaf would be allocated twice.
        let number = number
            .filter(|&number| self.can_be_free(number) && (last_leaf.is_none() || number != first))
            .ok_or(BAD_LIST)?;

        drop(page); // otherwise the change needs a copy of the page
        if last_leaf.is_some() {
            let page = self.change_page(first)?;
            write_u32(page, 4, read_u32(page, 4) - 1);
        } else {
            self.header.first_freelist_page = trunk.next;
        }
        self.header.freelist_count -= 1;
        Ok(number)
    }

    /// Adds a page at the end of the database.
    fn grow(&mut self) -> Result<PageNo> {
        let mut number = self.page_count + 1;
        if number == self.lock_page() {
            number += 1;
        }
        if number > MAX_PAGES {
            return Err(Error::Unsupported("the database has too many pages"));
        }
        self.page_count = number;
        let number = u32::try_from(number).ok().and_then(PageNo::new);
        Ok(number.expect("the number is between 2 and MAX_PAGES"))
    }

    fn can_be_free(&self, number: PageNo) -> bool {
        let number = u64::from(number.get());
        (2..=self.page_count).contains(&number) && number != self.lock_page()
    }

    /// Returns the number of the page that contains the lock byte.
    fn lock_page(&self) -> u64 {
        LOCK_BYTE / u64::from(self.header.page_size.get()) + 1
    }
}

fn read_u32(page: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
}

fn write_u32(page: &mut [u8], at: usize, value: u32) {
    page[at..at + 4].copy_from_slice(&value.to_be_bytes());
}
