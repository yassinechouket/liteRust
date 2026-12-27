//! Sorts more rows than fit into memory.
//!
//! This is an external merge sort:
//!
//! ```text
//!   rows ──► buffer in memory ──sort──► run 1 ─┐
//!                  (full)     ──sort──► run 2 ─┼─ merge ──► sorted rows
//!                             ──sort──► run 3 ─┘
//!                                    temporary file
//! ```
//!
//! If all rows fit into the buffer, there is no file and no merge.
//!
//! Each row has a key. It is encoded so that a comparison of bytes gives the order of the query.
//! So the sort needs no types, no collations, and no directions. See [`key`].

mod key;
mod merge;

pub(crate) use key::{NUMBER_LEN, encode as encode_key};

use std::rc::Rc;

use crate::format::record;
use crate::pager::Pager;
use crate::value::KeyColumn;
use crate::{Result, Value};
use merge::{Merge, RunFile};

/// How many bytes stay in memory before they become a run. SQLite has the same limit.
const MEMORY: usize = 2_048_000;

/// How many runs are merged at the same time, as in SQLite.
///
/// Each of them needs its own part of the memory. With more runs, there are several passes.
const MAX_RUNS: usize = 16;

/// How one part of the key is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SortColumn {
    pub(crate) key: KeyColumn,
    /// NULL is the smallest value, but `NULLS LAST` can move it to the other end.
    pub(crate) nulls_first: bool,
}

/// Collects rows, and then returns them in order.
///
/// Rows with the same key keep the order in which they came. SQLite does the same.
#[derive(Debug)]
pub(crate) struct Sorter {
    order: Rc<[SortColumn]>,
    /// Nobody reads more rows than this, because of a `LIMIT`.
    keep: Option<usize>,
    /// A row whose key is not smaller than this one comes after all rows that we keep.
    bound: Option<Vec<u8>>,
    memory: usize,
    buffer: Buffer,
    /// The runs, if the rows did not fit into memory.
    runs: Option<RunFile>,
    output: Output,
}

/// Where the current row is.
#[derive(Debug)]
enum Output {
    /// The sorter still collects rows.
    Nowhere,
    /// The number of the row in the buffer.
    Memory(usize),
    Merge(Merge),
}

/// A row with its key.
#[derive(Debug, Clone, Copy)]
struct Row<'a> {
    key: &'a [u8],
    record: &'a [u8],
}

/// Rows in memory. All bytes are in one list, so a new row needs no memory of its own.
#[derive(Debug, Default)]
struct Buffer {
    bytes: Vec<u8>,
    rows: Vec<Place>,
}

/// The place of a row in a [`Buffer`].
#[derive(Debug, Clone, Copy)]
struct Place {
    /// The first 8 bytes of the key. If they are different, a comparison is only one instruction,
    /// and does not have to load the key from another part of the memory.
    prefix: u64,
    key: usize,
    /// The start of the record, which is also the end of the key.
    record: usize,
    end: usize,
}

impl Sorter {
    pub(crate) fn new(order: Rc<[SortColumn]>, keep: Option<usize>) -> Self {
        Self::with_memory(order, keep, MEMORY)
    }

    fn with_memory(order: Rc<[SortColumn]>, keep: Option<usize>, memory: usize) -> Self {
        Self {
            order,
            keep,
            bound: None,
            memory,
            buffer: Buffer::default(),
            runs: None,
            output: Output::Nowhere,
        }
    }

    /// Adds a row. `key` decides about its place.
    pub(crate) fn push(&mut self, pager: &Pager, key: &[Value], row: &[Value]) -> Result<()> {
        let bytes = &mut self.buffer.bytes;
        let start = bytes.len();
        key::encode(key, &self.order, bytes);
        let bound = self.bound.as_deref();
        if bound.is_some_and(|bound| &bytes[start..] >= bound) {
            bytes.truncate(start);
            return Ok(());
        }
        let record = bytes.len();
        record::encode_into(row, bytes);
        self.buffer.rows.push(Place {
            prefix: prefix(&bytes[start..record]),
            key: start,
            record,
            end: bytes.len(),
        });

        // With `LIMIT 10`, we sort as soon as there are 20 rows, and 10 of them can go. So the
        // memory stays small, and so does the average work for each row.
        if let Some(keep) = self.keep
            && self.buffer.rows.len() / 2 >= keep
        {
            self.sort_buffer();
        }
        if self.buffer.size() > self.memory {
            self.spill(pager)?;
        }
        Ok(())
    }

    /// Sorts the rows in memory, and drops those that nobody will read.
    fn sort_buffer(&mut self) {
        self.buffer.sort();
        if let Some(keep) = self.keep
            && self.buffer.rows.len() >= keep
        {
            self.buffer.keep_first(keep);
            let last = self.buffer.rows.last();
            self.bound = last.map(|last| self.buffer.row(last).key.to_vec());
        }
    }

    /// Writes the rows from memory to the file, as a new run.
    fn spill(&mut self, pager: &Pager) -> Result<()> {
        self.sort_buffer();
        let runs = match &mut self.runs {
            Some(runs) => runs,
            None => self
                .runs
                .insert(RunFile::new(pager.create_temporary_file()?)),
        };
        for place in &self.buffer.rows {
            runs.push(self.buffer.row(place))?;
        }
        runs.end_run()?;
        let row_count = runs.row_count();
        self.buffer.clear();
        // The same as in memory: with twice as many rows as we need, half of them can go.
        if self.keep.is_some_and(|keep| row_count / 2 >= keep) {
            self.merge_runs(pager, 1)?;
        }
        Ok(())
    }

    /// Merges the runs until there are at most `count` of them.
    fn merge_runs(&mut self, pager: &Pager, count: usize) -> Result<()> {
        while let Some(runs) = &mut self.runs
            && runs.count() > count
        {
            let mut merged = RunFile::new(pager.create_temporary_file()?);
            for first in (0..runs.count()).step_by(MAX_RUNS) {
                let mut merge = Merge::new(runs, first, MAX_RUNS)?;
                let mut len = 0;
                while let Some(row) = merge.row() {
                    merged.push(row)?;
                    len += 1;
                    if Some(len) == self.keep {
                        // Nobody will read the other rows of these runs, or any larger one.
                        self.bound = Some(row.key.to_vec());
                        break;
                    }
                    merge.advance(runs)?;
                }
                merged.end_run()?;
            }
            self.runs = Some(merged); // the old file disappears
        }
        Ok(())
    }

    /// Sorts everything, except for the last merge. It gives the rows one by one.
    fn finish(&mut self, pager: &Pager) -> Result<()> {
        if self.runs.is_none() {
            self.sort_buffer();
            return Ok(());
        }
        self.spill(pager)?;
        self.merge_runs(pager, MAX_RUNS)
    }

    /// Moves to the first row. Returns false if there is none.
    ///
    /// The first call sorts the rows. After it, nobody can add another one.
    pub(crate) fn first(&mut self, pager: &Pager) -> Result<bool> {
        if let Output::Nowhere = self.output {
            self.finish(pager)?;
        }
        self.output = match &mut self.runs {
            None => Output::Memory(0),
            Some(runs) => Output::Merge(Merge::new(runs, 0, MAX_RUNS)?),
        };
        Ok(self.row().is_some())
    }

    /// Moves to the next row. Returns false if there is none.
    pub(crate) fn advance(&mut self) -> Result<bool> {
        match (&mut self.output, &mut self.runs) {
            (Output::Memory(current), _) => *current += 1,
            (Output::Merge(merge), Some(runs)) => merge.advance(runs)?,
            _ => {}
        }
        Ok(self.row().is_some())
    }

    fn row(&self) -> Option<Row<'_>> {
        match &self.output {
            Output::Nowhere => None,
            Output::Memory(current) => {
                let place = self.buffer.rows.get(*current)?;
                Some(self.buffer.row(place))
            }
            Output::Merge(merge) => merge.row(),
        }
    }

    /// Returns the values of the current row as a record.
    pub(crate) fn record(&self) -> Option<&[u8]> {
        self.row().map(|row| row.record)
    }

    /// Returns the key of the current row.
    pub(crate) fn key(&self) -> Option<&[u8]> {
        self.row().map(|row| row.key)
    }
}

impl Buffer {
    fn size(&self) -> usize {
        self.bytes.len() + self.rows.len() * size_of::<Place>()
    }

    fn row(&self, place: &Place) -> Row<'_> {
        Row {
            key: &self.bytes[place.key..place.record],
            record: &self.bytes[place.record..place.end],
        }
    }

    /// Sorts the places. The bytes do not move.
    fn sort(&mut self) {
        let key = |place: &Place| &self.bytes[place.key..place.record];
        self.rows.sort_by(|a, b| {
            let by_prefix = a.prefix.cmp(&b.prefix);
            by_prefix.then_with(|| key(a).cmp(key(b)))
        });
    }

    /// Drops all rows after the first ones, and their bytes.
    fn keep_first(&mut self, count: usize) {
        self.rows.truncate(count);
        let mut bytes = Vec::with_capacity(self.bytes.capacity());
        for place in &mut self.rows {
            let start = bytes.len();
            bytes.extend_from_slice(&self.bytes[place.key..place.end]);
            *place = Place {
                key: start,
                record: start + place.record - place.key,
                end: bytes.len(),
                ..*place
            };
        }
        self.bytes = bytes;
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.rows.clear();
    }
}

/// Returns the first 8 bytes as a number. A key that is shorter gets zeros at the end.
fn prefix(key: &[u8]) -> u64 {
    let mut bytes = [0; 8];
    let len = key.len().min(8);
    bytes[..len].copy_from_slice(&key[..len]);
    u64::from_be_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::header::PageSize;
    use crate::io::MemoryDisk;
    use crate::value::Collation;

    fn pager() -> Pager {
        Pager::create(Box::new(MemoryDisk::default()), PageSize::DEFAULT).unwrap()
    }

    fn ascending() -> Rc<[SortColumn]> {
        let key = KeyColumn {
            collation: Collation::Binary,
            descending: false,
        };
        Rc::new([SortColumn {
            key,
            nulls_first: true,
        }])
    }

    /// Sorts rows with a key and their number, and returns them.
    fn sorted(keys: &[i64], keep: Option<usize>, memory: usize) -> (Vec<Vec<Value>>, Sorter) {
        let pager = pager();
        let mut sorter = Sorter::with_memory(ascending(), keep, memory);
        for (key, number) in keys.iter().zip(0..) {
            let row = [Value::Integer(*key), Value::Integer(number)];
            sorter.push(&pager, &row[..1], &row).unwrap();
        }
        let mut rows = Vec::new();
        let mut found = sorter.first(&pager).unwrap();
        while found {
            rows.push(record::decode(sorter.record().unwrap()).unwrap());
            found = sorter.advance().unwrap();
        }
        assert!(!sorter.advance().unwrap(), "the end stays the end");
        (rows, sorter)
    }

    /// Numbers in a mixed order. Each one is there several times.
    fn keys(count: i64) -> Vec<i64> {
        (0..count).map(|i| i * 7919 % (count / 3 + 1)).collect()
    }

    fn expected(keys: &[i64]) -> Vec<Vec<Value>> {
        let mut rows: Vec<(i64, i64)> = keys.iter().copied().zip(0..).collect();
        rows.sort_unstable(); // the number makes every row different
        rows.iter()
            .map(|&(key, number)| vec![Value::Integer(key), Value::Integer(number)])
            .collect()
    }

    #[test]
    fn rows_with_the_same_key_keep_their_order() {
        // One buffer, a few runs, and so many runs that they need three passes.
        for (count, memory, passes) in [
            (0, MEMORY, "memory"),
            (1, MEMORY, "memory"),
            (500, MEMORY, "memory"),
            (500, 4000, "one merge"),
            (3000, 100, "three merges"),
            (40, 0, "every row is a run"),
        ] {
            let keys = keys(count);
            let (rows, sorter) = sorted(&keys, None, memory);
            assert_eq!(rows, expected(&keys), "{count} rows, {passes}");
            assert_eq!(sorter.runs.is_some(), passes != "memory", "{passes}");
        }
    }

    #[test]
    fn a_limit_keeps_only_the_first_rows() {
        let keys = keys(2000);
        for memory in [MEMORY, 1000, 0] {
            for keep in [1, 2, 10, 700, 1999, 2000, 5000] {
                let (rows, sorter) = sorted(&keys, Some(keep), memory);
                let count = keep.min(2000);
                assert_eq!(rows[..count], expected(&keys)[..count], "limit {keep}");
                if memory == MEMORY {
                    assert_eq!(rows.len(), count, "limit {keep}");
                    assert!(sorter.runs.is_none());
                    // The dropped rows also give their memory back.
                    let limit = 100 * (2 * keep + 1);
                    assert!(sorter.buffer.bytes.capacity() < limit, "limit {keep}");
                }
                if keep <= 700 {
                    assert!(
                        sorter.bound.is_some(),
                        "limit {keep}: later rows are not compared"
                    );
                }
                // The file does not grow with the number of rows either.
                let in_file = sorter.runs.map_or(0, |runs| runs.row_count());
                assert!(
                    in_file <= 2 * keep,
                    "limit {keep}: {in_file} rows in the file"
                );
            }
        }
    }

    #[test]
    fn a_large_row_fits_through_a_small_buffer() {
        let pager = pager();
        let mut sorter = Sorter::with_memory(ascending(), None, 1000);
        let len = |i: i64| usize::try_from((50 - i) * 10_000).unwrap();
        for i in 0..50_i64 {
            let key = [Value::Integer(-i)];
            let row = [Value::Text("x".repeat(len(i)))];
            sorter.push(&pager, &key, &row).unwrap();
        }
        assert!(sorter.first(&pager).unwrap());
        for i in (0..50).rev() {
            let row = record::decode(sorter.record().unwrap()).unwrap();
            assert_eq!(row, [Value::Text("x".repeat(len(i)))]);
            assert_eq!(sorter.advance().unwrap(), i > 0);
        }
    }
}
