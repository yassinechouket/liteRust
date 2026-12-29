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

use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;

use super::Page;
use crate::Result;
use crate::format::header::PageSize;
use crate::format::page::PageNo;
use crate::format::wal::{Checksum, FRAME_HEADER_LEN, HEADER_LEN, WalHeader};
use crate::io::{Completion, File};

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
    /// Whether everybody who empties or deletes the log knows all of our frames, and copies them.
    is_known_to_all: bool,
    /// The header, or `None` if the log has no valid data.
    header: Option<WalHeader>,
    end: End,
    /// The newest frame of each page.
    index: HashMap<PageNo, u64>,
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
    new_frames: Vec<(PageNo, u64)>,
}

impl Look {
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

    /// Notes whether others know all the frames that we know, or will read them.
    pub(super) fn set_known_to_all(&mut self, is_known: bool) {
        self.is_known_to_all = is_known;
    }

    /// Returns true if nobody deletes the log before our frames are in the database file.
    pub(super) fn is_known_to_all(&self) -> bool {
        self.is_known_to_all
    }

    /// Forgets all frames, so that the next [`look`](Self::look) reads the whole log.
    ///
    /// Usually, it checks only our last frame. But a shorter commit can replace the frames before.
    pub(super) fn forget(&mut self) {
        self.index.clear();
        self.header = None;
        self.end = End::default();
    }

    /// Compares the log file with what we know, without using the result yet.
    pub(super) fn look(&mut self) -> Result<Look> {
        let mut header = None;
        let mut end = End::default();
        let mut is_continued = false;
        if let Some(file) = &mut self.file {
            let mut bytes = [0; HEADER_LEN];
            if read(file.as_mut(), 0, &mut bytes)? {
                header = WalHeader::parse(&bytes)?;
            }
            if let Some(header) = &header {
                is_continued = self.header.as_ref() == Some(header)
                    && still_has_last_frame(self.end, header, file.as_mut())?;
                end = if is_continued {
                    self.end
                } else {
                    End {
                        checksum: header.to_bytes().1,
                        ..End::default()
                    }
                };
            }
        }
        let mut new_frames = Vec::new();
        if let (Some(file), Some(header)) = (&mut self.file, &header) {
            end = find_transactions(file.as_mut(), header, end, &mut new_frames)?;
        }
        Ok(Look {
            // Without a log before and after, there is no new transaction either.
            is_continued: is_continued || (header.is_none() && self.header.is_none()),
            header,
            end,
            new_frames,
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
        let changed = look.new_frames.iter().map(|(page, _)| *page).collect();
        self.index.extend(look.new_frames);
        // Without a log, nothing shows whether somebody has changed the database.
        (look.is_continued && self.header.is_some()).then_some(changed)
    }

    /// Fills `bytes` with a page, from the byte `skip` on. Returns false if the log lacks it.
    pub(super) fn read_page(
        &mut self,
        page: PageNo,
        skip: usize,
        bytes: &mut [u8],
    ) -> Result<bool> {
        let (Some(file), Some(header)) = (&mut self.file, &self.header) else {
            return Ok(false);
        };
        let Some(&frame) = self.index.get(&page) else {
            return Ok(false);
        };
        let page_start = header.frame_offset(frame) + FRAME_HEADER_LEN as u64;
        file.read_at(page_start + skip as u64, bytes)?;
        Ok(true)
    }

    /// Starts to read the first `len` bytes of a page. Returns `None` if the log lacks it.
    pub(super) fn start_read(&mut self, page: PageNo, len: usize) -> Option<Completion> {
        let (file, header) = (self.file.as_mut()?, self.header.as_ref()?);
        let page_start = header.frame_offset(*self.index.get(&page)?) + FRAME_HEADER_LEN as u64;
        Some(file.start_read(page_start, len))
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
            end.checksum = header.seal_frame(&mut frame, *page, commit, end.checksum);
            file.write_at(header.frame_offset(end.frames), &frame)?;
            new_frames.push((*page, end.frames));
            end.frames += 1;
        }
        file.sync()?;

        end.page_count = Some(page_count);
        // A writer has a lock on the `-shm` file, and the file is empty. So SQLite has no list of
        // the frames now, and must read ours to make one.
        self.is_known_to_all = true;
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
        self.forget();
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
    found: &mut Vec<(PageNo, u64)>,
) -> Result<End> {
    let mut bytes = vec![0; header.frame_len()];
    let mut checksum = end.checksum;
    let mut frame = end.frames;
    let mut complete = found.len();
    while read(file, header.frame_offset(frame), &mut bytes)? {
        let Some(opened) = header.open_frame(&bytes, checksum) else {
            break;
        };
        checksum = opened.checksum;
        found.push((opened.page, frame));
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
