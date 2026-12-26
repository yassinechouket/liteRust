//! Sorted runs in a file, and the merge of many runs into one.

use std::ops::Range;

use super::Row;
use crate::Result;
use crate::format::varint;
use crate::io::File;

/// How many bytes go to the file or come from it at once.
///
/// All runs are in the same file. With small reads, the disk would jump between them all the
/// time.
const CHUNK: usize = 64 * 1024;

/// A temporary file with sorted runs, one after the other.
///
/// A row has two lengths, then its key, and then its record:
///
/// ```text
/// +------------+---------------+-----+--------+
/// | key length | record length | key | record |
/// +------------+---------------+-----+--------+
/// ```
#[derive(Debug)]
pub(super) struct RunFile {
    file: Box<dyn File>,
    /// Bytes that are not in the file yet.
    waiting: Vec<u8>,
    /// The length of the file.
    len: u64,
    runs: Vec<Range<u64>>,
    /// The number of rows in all runs.
    row_count: usize,
}

impl RunFile {
    pub(super) fn new(file: Box<dyn File>) -> Self {
        Self {
            file,
            waiting: Vec::new(),
            len: 0,
            runs: Vec::new(),
            row_count: 0,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.runs.len()
    }

    pub(super) fn row_count(&self) -> usize {
        self.row_count
    }

    /// Adds a row to the last run. The rows of a run must come in their order.
    pub(super) fn push(&mut self, row: Row<'_>) -> Result<()> {
        varint::write(row.key.len() as u64, &mut self.waiting);
        varint::write(row.record.len() as u64, &mut self.waiting);
        self.waiting.extend_from_slice(row.key);
        self.waiting.extend_from_slice(row.record);
        self.row_count += 1;
        if self.waiting.len() >= CHUNK {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.file.write_at(self.len, &self.waiting)?;
        self.len += self.waiting.len() as u64;
        self.waiting.clear();
        Ok(())
    }

    /// Ends the last run. The next row starts another one.
    pub(super) fn end_run(&mut self) -> Result<()> {
        self.flush()?;
        let start = self.runs.last().map_or(0, |run| run.end);
        self.runs.push(start..self.len);
        Ok(())
    }
}

/// Reads one run from its start to its end.
#[derive(Debug)]
struct RunReader {
    /// The part of the run that is still only in the file.
    rest: Range<u64>,
    /// The part of the run in memory, with the current row at its start.
    bytes: Vec<u8>,
    /// The start of the current row in `bytes`.
    start: usize,
    /// The current row, or `None` at the end.
    current: Option<Lengths>,
}

/// The lengths of the parts of a row in the file.
#[derive(Debug, Clone, Copy)]
struct Lengths {
    header: usize,
    key: usize,
    record: usize,
}

impl Lengths {
    /// Reads the start of a row. It is `None` if the bytes end there.
    fn read(bytes: &[u8]) -> Option<Self> {
        let (key, used) = varint::read(bytes)?;
        let (record, more) = varint::read(&bytes[used..])?;
        Some(Self {
            header: used + more,
            key: usize::try_from(key).ok()?,
            record: usize::try_from(record).ok()?,
        })
    }

    fn total(self) -> usize {
        self.header + self.key + self.record
    }
}

impl RunReader {
    /// Moves to the next row, or to the end.
    fn advance(&mut self, file: &mut dyn File) -> Result<()> {
        self.start += self.current.map_or(0, Lengths::total);
        self.fill(file, 2 * varint::MAX_LEN)?;
        self.current = Lengths::read(&self.bytes[self.start..]);
        if let Some(lengths) = self.current {
            self.fill(file, lengths.total())?;
        }
        Ok(())
    }

    /// Reads until there are `len` bytes in memory after the start, or until the run ends.
    fn fill(&mut self, file: &mut dyn File, len: usize) -> Result<()> {
        let present = self.bytes.len() - self.start;
        if present >= len {
            return Ok(());
        }
        self.bytes.drain(..self.start);
        self.start = 0;
        let rest = self.rest.end - self.rest.start;
        let missing = (len - present).max(CHUNK) as u64;
        let count = missing.min(rest);
        let new = usize::try_from(count).unwrap_or(usize::MAX);
        self.bytes.resize(present + new, 0);
        file.read_at(self.rest.start, &mut self.bytes[present..])?;
        self.rest.start += count;
        Ok(())
    }

    fn row(&self) -> Option<Row<'_>> {
        let lengths = self.current?;
        let content = &self.bytes[self.start + lengths.header..];
        let (key, rest) = content.split_at(lengths.key);
        Some(Row {
            key,
            record: &rest[..lengths.record],
        })
    }
}

/// Merges up to 16 runs into one.
///
/// The smallest of the first rows comes next. To find it, the runs play a tournament:
///
/// ```text
///              3               place 1: the winner
///         3         5          places 2 and 3
///       7   3     9   5        places 4 to 7: the runs
/// ```
///
/// After the winner has moved to its next row, only the games on its way to the top change. With
/// 16 runs, these are 4 games, and not 15. SQLite does the same.
#[derive(Debug)]
pub(super) struct Merge {
    readers: Vec<RunReader>,
    /// Which run has won the game at each place. The number of places for runs is a power of 2.
    winners: Vec<usize>,
}

impl Merge {
    /// Starts to merge at most `count` runs of a file, from the run `first`.
    pub(super) fn new(runs: &mut RunFile, first: usize, count: usize) -> Result<Self> {
        let mut readers = Vec::new();
        for run in runs.runs.iter().skip(first).take(count) {
            let mut reader = RunReader {
                rest: run.clone(),
                bytes: Vec::new(),
                start: 0,
                current: None,
            };
            reader.advance(&mut *runs.file)?;
            readers.push(reader);
        }
        let places = readers.len().next_power_of_two();
        let mut merge = Self {
            readers,
            winners: vec![0; places],
        };
        for place in (1..places).rev() {
            merge.winners[place] = merge.play(place);
        }
        Ok(merge)
    }

    /// Returns the run at a place. The places after those of the games belong to the runs.
    fn run_at(&self, place: usize) -> usize {
        match place.checked_sub(self.winners.len()) {
            Some(run) => run,
            None => self.winners[place],
        }
    }

    /// Returns the winner of the game at a place, which is between the two places below it.
    fn play(&self, place: usize) -> usize {
        let (left, right) = (self.run_at(2 * place), self.run_at(2 * place + 1));
        let key = |run: usize| Some(self.readers.get(run)?.row()?.key);
        match (key(left), key(right)) {
            // For equal keys, the left run wins. Its rows are older.
            (Some(left_key), Some(right_key)) if right_key < left_key => right,
            (None, Some(_)) => right,
            _ => left,
        }
    }

    /// Moves to the next row.
    pub(super) fn advance(&mut self, runs: &mut RunFile) -> Result<()> {
        let winner = self.run_at(1);
        self.readers[winner].advance(&mut *runs.file)?;
        let mut place = usize::midpoint(self.winners.len(), winner);
        while place > 0 {
            self.winners[place] = self.play(place);
            place /= 2;
        }
        Ok(())
    }

    /// Returns the current row, or `None` at the end.
    pub(super) fn row(&self) -> Option<Row<'_>> {
        self.readers.get(self.run_at(1))?.row()
    }
}
