//! The write-ahead log, which holds the newest pages until a checkpoint.
//!
//! A commit adds pages at the end of the log. It does not touch the database, so a crash cannot
//! damage anything that is already there. A reader looks for a page in the log first:
//!
//! ```text
//! log:       | 3 | 1* | 3 | 7 | 1* | 4 |        * = a transaction ends here
//! frame:       0   1    2   3   4    5
//!
//! index:     page 1 -> frame 4,  page 3 -> frame 2,  page 7 -> frame 3
//! ```
//!
//! Frame 5 is not in the index, because its transaction has no end. Page 4 is still the one in
//! the database.
//!
//! When all frames are in the database, SQLite writes the next ones over them, from the start of
//! the log. It first asks its own readers, but it does not know about ours. So after each page that
//! we read, we look whether the log still has the same header, and we check the bytes of the page.
//! After a new start, the database file has our version of the page, and on Windows, SQLite cannot
//! change this file while we are reading.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, ErrorKind};
use std::rc::Rc;

use super::Page;
use crate::format::header::PageSize;
use crate::format::page::PageNo;
use crate::format::wal::{Checksum, FRAME_HEADER_LEN, HEADER_LEN, WalHeader};
use crate::io::{Completion, File};
use crate::{Error, Result};

/// The log as one transaction sees it.
///
/// Another connection can add frames at any time. They stay invisible until the next
/// [`refresh`](Self::refresh), and this is what makes a snapshot.
#[derive(Debug, Default)]
pub(super) struct Wal {
    /// This stays open between two transactions, so somebody can delete it in the meantime.
    file: Option<Box<dyn File>>,
    /// Whether the name of the file survives a power failure.
    has_safe_name: bool,
    known: Known,
    /// The header, or `None` if the log has no valid data.
    header: Option<WalHeader>,
    end: End,
    /// The newest frame of each page.
    index: HashMap<PageNo, Place>,
}

/// Whether SQLite knows all of our frames.
///
/// While it has the log open, it keeps a list of the frames in the `-shm` file. If somebody kills
/// it in the middle of a commit, we can read this commit, but it is not in the list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Known {
    /// Our last commit is perhaps not in the list. SQLite can write another one over it, or delete
    /// the log without copying it.
    #[default]
    No,
    /// All frames are in the list. SQLite writes over them only after it has copied all of them.
    Listed,
    /// There is no list, so whoever opens the log next must read all of our frames.
    ToAll,
}

/// One frame of the log.
#[derive(Debug, Clone, Copy)]
struct Place {
    frame: u64,
    /// The checksum of the log up to the start of the page.
    start: Checksum,
    /// The checksum up to the end of the page.
    end: Checksum,
}

/// The place after the last complete transaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct End {
    /// The number of frames before this place.
    frames: u64,
    /// The checksum of everything before this place.
    checksum: Checksum,
    /// The number of pages in the database, if there is a transaction.
    page_count: Option<u32>,
}

/// What the log file has now, compared with the last time.
pub(super) struct Look {
    header: Option<WalHeader>,
    /// Whether the log still starts with all the frames that we know.
    is_continued: bool,
    end: End,
    /// The pages of all new transactions, from the oldest to the newest.
    new_frames: Vec<(PageNo, Place)>,
    known: Known,
}

impl Look {
    /// Notes that SQLite has a list of the frames that ends with this checksum.
    ///
    /// `None` means that we could not read it.
    pub(super) fn set_list(&mut self, last: Option<Checksum>) {
        let is_listed = last == Some(self.end.checksum);
        self.known = if is_listed { Known::Listed } else { Known::No };
    }

    /// Notes that SQLite has no list of the frames.
    pub(super) fn set_no_list(&mut self) {
        self.known = Known::ToAll;
    }

    /// Returns true if the log still starts with all the frames that we know.
    pub(super) fn is_continued(&self) -> bool {
        self.is_continued
    }

    /// Returns true if nobody has committed anything.
    pub(super) fn is_unchanged(&self) -> bool {
        self.is_continued && self.new_frames.is_empty()
    }
}

impl Wal {
    /// Returns the number of frames in complete transactions.
    pub(super) fn frames(&self) -> u64 {
        self.end.frames
    }

    /// Returns the page size and the number of pages, if the log has a complete transaction.
    pub(super) fn database_size(&self) -> Option<(PageSize, u32)> {
        Some((self.header?.page_size, self.end.page_count?))
    }

    /// Uses the log file that somebody has just opened, or `None` if there is no log.
    pub(super) fn set_file(&mut self, file: Option<Box<dyn File>>) {
        self.file = file;
        self.has_safe_name = false;
    }

    /// Like [`set_file`](Self::set_file), for a file that [`Disk::create`] has returned.
    ///
    /// [`Disk::create`]: crate::io::Disk::create
    pub(super) fn set_file_with_safe_name(&mut self, file: Box<dyn File>) {
        self.file = Some(file);
        self.has_safe_name = true;
    }

    /// Returns true if there was a log when somebody last looked for it.
    pub(super) fn has_file(&self) -> bool {
        self.file.is_some()
    }

    /// Returns true if a commit can go into the file that we have.
    pub(super) fn has_safe_name(&self) -> bool {
        self.has_safe_name
    }

    /// Returns true if nobody deletes the log before our frames are in the database file.
    pub(super) fn is_known_to_all(&self) -> bool {
        self.known == Known::ToAll
    }

    /// Returns true if nobody has started the log again since this look.
    pub(super) fn is_current(&mut self, look: &Look) -> Result<bool> {
        Ok(self.read_header()? == look.header)
    }

    fn read_header(&mut self) -> Result<Option<WalHeader>> {
        let mut bytes = [0; HEADER_LEN];
        if let Some(file) = &mut self.file
            && read(file.as_mut(), 0, &mut bytes)?
        {
            return WalHeader::parse(&bytes);
        }
        Ok(None)
    }

    /// Compares the log file with what we know, without using the result yet.
    pub(super) fn look(&mut self) -> Result<Look> {
        let header = self.read_header()?;
        let mut end = End::default();
        let mut is_continued = false;
        let mut new_frames = Vec::new();
        if let (Some(file), Some(header)) = (&mut self.file, &header) {
            // The last frame is not enough if SQLite does not know our last commit. A shorter one
            // can have replaced only the frames before.
            is_continued = self.header.as_ref() == Some(header)
                && self.known != Known::No
                && still_has_last_frame(self.end, header, file.as_mut())?;
            end = if is_continued {
                self.end
            } else {
                End {
                    checksum: header.to_bytes().1,
                    ..End::default()
                }
            };
            end = find_transactions(file.as_mut(), header, end, &mut new_frames)?;
        }
        Ok(Look {
            // Without a log before and after, there is no new transaction either.
            is_continued: is_continued || (header.is_none() && self.header.is_none()),
            header,
            end,
            new_frames,
            known: self.known,
        })
    }

    /// Moves to the end of the log that `look` found.
    ///
    /// Returns the pages that have changed, or `None` if any page can be different.
    pub(super) fn refresh(&mut self, look: Look) -> Option<Vec<PageNo>> {
        if !look.is_continued {
            self.index.clear();
        }
        self.header = look.header;
        self.end = look.end;
        self.known = look.known;
        let changed = look.new_frames.iter().map(|(page, _)| *page).collect();
        self.index.extend(look.new_frames);
        // Without a log, nothing shows whether somebody has changed the database.
        (look.is_continued && self.header.is_some()).then_some(changed)
    }

    /// Reads a page with its reserved bytes. Returns `None` if the log lacks it.
    pub(super) fn read_page(&mut self, page: PageNo) -> Result<Option<Page>> {
        let Some((file, offset, len)) = self.find(page) else {
            return Ok(None);
        };
        let mut bytes: Page = vec![0; len].into();
        let result = file.read_at(offset, Rc::make_mut(&mut bytes));
        let result = result.map(|()| bytes);
        let is_ours = self.check_read(page, &result)?;
        Ok(if is_ours { Some(result?) } else { None })
    }

    /// Starts to read a page with its reserved bytes. Returns `None` if the log lacks it.
    ///
    /// Call [`check_read`](Self::check_read) when the bytes are here.
    pub(super) fn start_read(&mut self, page: PageNo) -> Option<Completion> {
        let (file, offset, len) = self.find(page)?;
        Some(file.start_read(offset, len))
    }

    /// Returns the file with a page, and where the page is.
    fn find(&mut self, page: PageNo) -> Option<(&mut dyn File, u64, usize)> {
        let (header, place) = (self.header.as_ref()?, self.index.get(&page)?);
        let offset = header.frame_offset(place.frame) + FRAME_HEADER_LEN as u64;
        let len = header.page_size.get() as usize;
        Some((self.file.as_deref_mut()?, offset, len))
    }

    /// Checks that we have read our version of a page, and not a newer one or a half of it.
    ///
    /// If this returns false, SQLite has started the log again. Our version is then in the database
    /// file, and the log lacks it from now on. For a page that is not in the log, this returns true.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Locked`] if nobody has our version of the page any more.
    pub(super) fn check_read(&mut self, page: PageNo, result: &io::Result<Page>) -> Result<bool> {
        let (Some(header), Some(place)) = (&self.header, self.index.get(&page)) else {
            return Ok(true);
        };
        // We do not ask whether the header of the frame is as before. Some versions of SQLite write it
        // before the page, and others after it.
        let is_right = match result {
            Ok(bytes) => place.start.add(header.byte_order, bytes) == place.end,
            Err(_) => true, // if SQLite has cut the log, the old header is gone too
        };
        // A right checksum is not enough. It is a sum, so if a number becomes smaller and another
        // one larger, it can stay the same. But a log that starts again gets a new header first.
        let is_same_log = self.read_header()? == self.header;
        if is_right && is_same_log {
            return Ok(true);
        }
        // Only a new start proves that the database file has all of our pages. On Unix, it can
        // already have newer ones, because SQLite does not see our lock.
        if is_same_log || self.known != Known::Listed || !cfg!(windows) {
            self.known = Known::No; // the next snapshot must not trust the frames that we know
            return Err(Error::Locked);
        }
        self.index.remove(&page);
        Ok(false)
    }

    /// Adds a transaction, and waits until it is on the disk.
    ///
    /// The caller must have the lock for writing, and must have called
    /// [`refresh`](Self::refresh) after it got the lock. There must be a file
    /// [with a safe name](Self::has_safe_name). If the database reserves
    /// bytes at the end of each page, `reserved` has them for all `pages`. A new log needs a random
    /// `salt`, which makes it different from every older one.
    ///
    /// # Errors
    ///
    /// After an error, call [`cut`](Self::cut).
    pub(super) fn append(
        &mut self,
        page_size: PageSize,
        pages: &BTreeMap<PageNo, Page>,
        reserved: &HashMap<PageNo, Vec<u8>>,
        page_count: u32,
        salt: u64,
    ) -> Result<()> {
        let file = self.file.as_mut().expect("the caller has set a file");
        let (header, mut end) = match self.header {
            Some(header) if self.end.frames > 0 => (header, self.end),
            _ => {
                // An older log can still be on the disk, even if the file looks empty to us. Its
                // frames become useless when the new header, with another salt, is safe. If they
                // got new neighbours before that, a part of the old log could look valid.
                let header = WalHeader::new(page_size, salt.to_ne_bytes());
                let (bytes, checksum) = header.to_bytes();
                file.write_at(0, &bytes)?;
                file.sync()?;
                let end = End {
                    checksum,
                    ..End::default()
                };
                (header, end)
            }
        };

        let mut frame = vec![0; header.frame_len()];
        let mut new_frames = Vec::new();
        for (i, (page, bytes)) in pages.iter().enumerate() {
            let is_last = i + 1 == pages.len();
            let (own, rest) = frame[FRAME_HEADER_LEN..].split_at_mut(bytes.len());
            own.copy_from_slice(bytes);
            if let Some(reserved) = reserved.get(page) {
                rest.copy_from_slice(reserved);
            }
            let commit = is_last.then_some(page_count);
            let before = end.checksum;
            end.checksum = header.seal_frame(&mut frame, *page, commit, before);
            file.write_at(header.frame_offset(end.frames), &frame)?;
            let place = Place {
                frame: end.frames,
                start: header.page_start(&frame, before),
                end: end.checksum,
            };
            new_frames.push((*page, place));
            end.frames += 1;
        }
        file.sync()?;

        end.page_count = Some(page_count);
        // A writer has a lock on the `-shm` file, and the file is empty. So SQLite has no list of
        // the frames now, and must read ours to make one.
        self.known = Known::ToAll;
        self.header = Some(header);
        self.end = end;
        self.index.extend(new_frames);
        Ok(())
    }

    /// Removes the frames of a commit that failed.
    ///
    /// The commit may be complete in the file although we got an error. Nobody may find it
    /// later, because we have told our caller that it failed.
    pub(super) fn cut(&mut self) -> Result<()> {
        let end = match &self.header {
            Some(header) if self.end.frames > 0 => header.frame_offset(self.end.frames),
            _ => 0,
        };
        if let Some(file) = &mut self.file
            && file.size()? > end
        {
            file.set_size(end)?;
            file.sync()?;
        }
        Ok(())
    }

    /// Returns the pages in the log, sorted by number.
    pub(super) fn pages(&self) -> Vec<PageNo> {
        let mut pages: Vec<PageNo> = self.index.keys().copied().collect();
        pages.sort_unstable();
        pages
    }

    /// Waits until all frames are on the disk, also those of other connections.
    pub(super) fn sync(&mut self) -> Result<()> {
        if let Some(file) = &mut self.file {
            file.sync()?;
        }
        Ok(())
    }

    /// Empties the log, because the database has all of its pages.
    ///
    /// This does not wait for the disk. If the old log comes back after a crash, it has the same
    /// pages as the database.
    pub(super) fn clear(&mut self) -> Result<()> {
        self.index.clear();
        self.header = None;
        self.end = End::default();
        if let Some(file) = &mut self.file {
            file.set_size(0)?;
        }
        Ok(())
    }
}

/// Checks the frame before `end`, which is enough. Its checksum covers all frames before it.
fn still_has_last_frame(end: End, header: &WalHeader, file: &mut dyn File) -> Result<bool> {
    let Some(last) = end.frames.checked_sub(1) else {
        return Ok(true);
    };
    let mut checksum = [0; 8];
    let is_there = read(file, header.frame_offset(last) + 16, &mut checksum)?;
    Ok(is_there && Checksum::from_bytes(checksum) == end.checksum)
}

/// Reads all complete transactions after `end`, and returns the new end.
///
/// The first frame that is not valid ends the log. It can be the rest of a crash, a frame of an
/// older log, or a frame that another connection is writing right now.
fn find_transactions(
    file: &mut dyn File,
    header: &WalHeader,
    mut end: End,
    found: &mut Vec<(PageNo, Place)>,
) -> Result<End> {
    let mut bytes = vec![0; header.frame_len()];
    let mut checksum = end.checksum;
    let mut frame = end.frames;
    let mut complete = found.len();
    while read(file, header.frame_offset(frame), &mut bytes)? {
        let Some(opened) = header.open_frame(&bytes, checksum) else {
            break;
        };
        let place = Place {
            frame,
            start: header.page_start(&bytes, checksum),
            end: opened.checksum,
        };
        checksum = opened.checksum;
        found.push((opened.page, place));
        frame += 1;
        if opened.commit.is_some() {
            complete = found.len();
            end = End {
                frames: frame,
                checksum,
                page_count: opened.commit,
            };
        }
    }
    found.truncate(complete);
    Ok(end)
}

/// Fills `bytes`, or returns false if the file ends before.
pub(super) fn read(file: &mut dyn File, offset: u64, bytes: &mut [u8]) -> Result<bool> {
    match file.read_at(offset, bytes) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err.into()),
    }
}
