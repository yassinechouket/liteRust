//! The database header, which is the first 100 bytes of the file.

use crate::format::page::PageNo;
use crate::{Error, Result};

/// The length of the database header in bytes.
pub const LEN: usize = 100;

const MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// The space on a page that B-trees may use must not be smaller than this.
const MIN_USABLE_SIZE: u32 = 480;

/// The newest schema format, which new databases use.
pub(crate) const MAX_SCHEMA_FORMAT: u32 = 4;

/// These three numbers could once change the B-tree rules. Now they must be the same.
const PAYLOAD_FRACTIONS: [u8; 3] = [64, 32, 32];

/// The version of SQLite whose format we write. The tests compare with this version.
pub const SQLITE_VERSION: u32 = 3_055_000;

/// The size of every page in the file: a power of two from 512 to 65,536.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageSize(u32);

impl PageSize {
    /// 4,096 bytes, which SQLite also uses for a new database.
    pub const DEFAULT: Self = Self(4096);

    /// Returns `None` if a database cannot have pages of this size.
    pub fn new(bytes: u32) -> Option<Self> {
        ((512..=65_536).contains(&bytes) && bytes.is_power_of_two()).then_some(Self(bytes))
    }

    fn from_header(raw: u16) -> Option<Self> {
        match raw {
            1 => Some(Self(65_536)), // 65,536 does not fit in 2 bytes
            512.. if raw.is_power_of_two() => Some(Self(raw.into())),
            _ => None,
        }
    }

    fn to_header(self) -> u16 {
        u16::try_from(self.0).unwrap_or(1)
    }

    /// Returns the size in bytes.
    pub fn get(self) -> u32 {
        self.0
    }

    /// Returns where a page starts in the file.
    pub fn offset_of(self, page: PageNo) -> u64 {
        u64::from(page.get() - 1) * u64::from(self.0)
    }
}

/// Where SQLite writes a change before the transaction is complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JournalMode {
    /// Changes go into the database, and a rollback journal keeps the old pages.
    Rollback,
    /// Changes go into a write-ahead log, and the database keeps the old pages.
    Wal,
    /// Changes go into a log of rows, because many transactions write at the same time.
    ///
    /// SQLite does not know this log, and would show old rows. The number for this mode makes it
    /// refuse the file. See [`VersionStore`](crate::VersionStore).
    Versions,
}

/// The number for [`JournalMode::Versions`]. SQLite only reads files with numbers up to 2.
///
/// Turso uses 255 for the same purpose. Its log has another format, so we need another number.
const VERSIONS: u8 = 254;

/// How text is stored in the whole file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextEncoding {
    /// UTF-8, the default.
    Utf8,
    /// UTF-16, low byte first.
    Utf16Le,
    /// UTF-16, high byte first.
    Utf16Be,
}

/// Whether the file shrinks when pages become free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoVacuum {
    /// Free pages stay in the file. This is the default.
    None,
    /// The file shrinks at each commit.
    Full,
    /// The file shrinks when the user asks.
    Incremental,
}

/// The parsed database header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatabaseHeader {
    /// The size of every page.
    pub page_size: PageSize,
    /// Where SQLite writes changes first.
    pub journal_mode: JournalMode,
    /// True when a newer SQLite wrote the file in a way that we may read but not change.
    pub read_only: bool,
    /// Bytes at the end of each page that belong to extensions, such as encryption.
    pub reserved_space: u8,
    /// Goes up after each transaction in rollback mode, so that other processes notice.
    pub change_counter: u32,
    /// The number of pages in the file, or `None` when the stored number is stale.
    pub page_count: Option<u32>,
    /// The first page in the list of free pages.
    pub first_freelist_page: Option<PageNo>,
    /// The number of free pages.
    pub freelist_count: u32,
    /// Goes up when the schema changes, so that prepared statements notice.
    pub schema_cookie: i32,
    /// Which schema features the file uses, from 1 to 4, or 0 before the first table.
    pub schema_format: u32,
    /// Whether the file shrinks when pages become free.
    pub auto_vacuum: AutoVacuum,
    /// How text is stored.
    pub text_encoding: TextEncoding,
    /// A number for the application, set by `PRAGMA user_version`.
    pub user_version: i32,
    /// A number that identifies the application, set by `PRAGMA application_id`.
    pub application_id: i32,
    /// The version of SQLite that last changed the file. 3.45.3 is 3045003.
    pub sqlite_version: u32,
}

impl DatabaseHeader {
    /// Returns the header of a new database with one page and no tables.
    pub fn new(page_size: PageSize) -> Self {
        Self {
            page_size,
            journal_mode: JournalMode::Rollback,
            read_only: false,
            reserved_space: 0,
            change_counter: 0,
            page_count: Some(1),
            first_freelist_page: None,
            freelist_count: 0,
            schema_cookie: 0,
            schema_format: MAX_SCHEMA_FORMAT,
            auto_vacuum: AutoVacuum::None,
            text_encoding: TextEncoding::Utf8,
            user_version: 0,
            application_id: 0,
            sqlite_version: SQLITE_VERSION,
        }
    }

    /// Writes the header into the first 100 bytes of page 1.
    ///
    /// The bytes of fields that we do not parse stay the same.
    pub fn write(&self, bytes: &mut [u8]) {
        let version = match self.journal_mode {
            JournalMode::Rollback => 1,
            JournalMode::Wal => 2,
            JournalMode::Versions => VERSIONS,
        };
        let text_encoding = match self.text_encoding {
            TextEncoding::Utf8 => 1,
            TextEncoding::Utf16Le => 2,
            TextEncoding::Utf16Be => 3,
        };
        bytes[..16].copy_from_slice(MAGIC);
        bytes[16..18].copy_from_slice(&self.page_size.to_header().to_be_bytes());
        bytes[18..20].fill(version);
        bytes[20] = self.reserved_space;
        bytes[21..24].copy_from_slice(&PAYLOAD_FRACTIONS);

        let mut put = |at: usize, value: u32| {
            bytes[at..at + 4].copy_from_slice(&value.to_be_bytes());
        };
        put(24, self.change_counter);
        put(28, self.page_count.unwrap_or(0));
        put(32, self.first_freelist_page.map_or(0, PageNo::get));
        put(36, self.freelist_count);
        put(40, self.schema_cookie.cast_unsigned());
        put(44, self.schema_format);
        put(56, text_encoding);
        put(60, self.user_version.cast_unsigned());
        put(68, self.application_id.cast_unsigned());
        put(92, self.change_counter); // the page count is valid for this change
        put(96, self.sqlite_version);
    }

    /// Parses the first 100 bytes of a database file.
    pub fn parse(bytes: &[u8; LEN]) -> Result<Self> {
        let u32_at = |at: usize| {
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };

        if !bytes.starts_with(MAGIC) {
            return Err(Error::NotADatabase("the first 16 bytes are wrong"));
        }
        let page_size = PageSize::from_header(u16::from_be_bytes([bytes[16], bytes[17]]))
            .ok_or(Error::NotADatabase("the page size is not valid"))?;
        let journal_mode = match bytes[19] {
            0 | 1 => JournalMode::Rollback,
            2 => JournalMode::Wal,
            VERSIONS => JournalMode::Versions,
            _ => return Err(Error::NotADatabase("a newer format that we cannot read")),
        };
        let reserved_space = bytes[20];
        if page_size.get() - u32::from(reserved_space) < MIN_USABLE_SIZE {
            return Err(Error::NotADatabase("the reserved space is too large"));
        }
        if bytes[21..24] != PAYLOAD_FRACTIONS {
            return Err(Error::NotADatabase(
                "the payload fractions are not 64, 32, 32",
            ));
        }

        let change_counter = u32_at(24);
        let page_count = u32_at(28);
        let version_valid_for = u32_at(92);
        // Before 3.7.0, SQLite did not update the page count. It also did not
        // update `version_valid_for`, so a mismatch reveals a stale count.
        let page_count_is_fresh = page_count != 0 && change_counter == version_valid_for;

        let auto_vacuum = match (u32_at(52), u32_at(64)) {
            (0, _) => AutoVacuum::None,
            (_, 0) => AutoVacuum::Full,
            _ => AutoVacuum::Incremental,
        };
        let text_encoding = match u32_at(56) {
            0 | 1 => TextEncoding::Utf8, // 0 means that the file has no table yet
            2 => TextEncoding::Utf16Le,
            3 => TextEncoding::Utf16Be,
            _ => return Err(Error::NotADatabase("the text encoding is not valid")),
        };
        let schema_format = u32_at(44);
        if schema_format > MAX_SCHEMA_FORMAT {
            return Err(Error::NotADatabase("a newer schema format"));
        }

        Ok(Self {
            page_size,
            journal_mode,
            read_only: bytes[18] > 2 && bytes[18] != VERSIONS,
            reserved_space,
            change_counter,
            page_count: page_count_is_fresh.then_some(page_count),
            first_freelist_page: PageNo::new(u32_at(32)),
            freelist_count: u32_at(36),
            schema_cookie: u32_at(40).cast_signed(),
            schema_format,
            auto_vacuum,
            text_encoding,
            user_version: u32_at(60).cast_signed(),
            application_id: u32_at(68).cast_signed(),
            sqlite_version: u32_at(96),
        })
    }

    /// Returns the number of pages in a file of `file_len` bytes.
    pub fn pages_in_file(&self, file_len: u64) -> u64 {
        match self.page_count {
            Some(count) => count.into(),
            None => self.stored_pages(file_len),
        }
    }

    /// Returns true if a file of `file_len` bytes has lost pages from its end.
    ///
    /// After a crash, the missing pages can still be in the write-ahead log.
    pub fn is_truncated(&self, file_len: u64) -> bool {
        self.pages_in_file(file_len) > self.stored_pages(file_len)
    }

    fn stored_pages(&self, file_len: u64) -> u64 {
        file_len.div_ceil(self.page_size.get().into())
    }
}
