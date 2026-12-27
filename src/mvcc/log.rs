//! The bytes of the row log.
//!
//! The page log of lesson 8 has whole pages. This log has only the rows that a transaction has
//! changed, so many transactions fit into one write:
//!
//! ```text
//! | header | transaction | transaction | ...
//!
//! header:       "liteRust" | salt | checksum                   8 bytes each
//! transaction:  length | changes | zeros | checksum            a multiple of 8 bytes
//! change:       tree | deleted? | key length | key | record length | record
//! ```
//!
//! As in the page log, each checksum starts from the one before it, and the first one from the
//! random salt. So a transaction only counts if everything in front of it is right too.

use std::io;

use super::{Change, Changes};
use crate::format::page::PageNo;
use crate::format::varint;
use crate::format::wal::{ByteOrder, Checksum};
use crate::io::File;
use crate::{Error, Result};

const MAGIC: [u8; 8] = *b"liteRust";

pub(super) const HEADER_LEN: usize = 24;

const DAMAGED: Error = Error::Corrupt("the row log has a transaction that makes no sense");

/// The place for the next transaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct End {
    pub(super) offset: u64,
    checksum: Checksum,
}

/// Starts an empty log, and waits for the disk.
///
/// The new salt makes sure that nobody reads old transactions after the header. A crash can leave
/// some of them behind.
pub(super) fn start(log: &mut dyn File, salt: u64) -> io::Result<End> {
    let mut header = [0; HEADER_LEN];
    header[..8].copy_from_slice(&MAGIC);
    header[8..16].copy_from_slice(&salt.to_be_bytes());
    let checksum = Checksum::default().add(ByteOrder::LowFirst, &header[..16]);
    checksum.write(&mut header[16..]);
    log.write_at(0, &header)?;
    log.set_size(HEADER_LEN as u64)?;
    log.sync()?;
    Ok(End {
        offset: HEADER_LEN as u64,
        checksum,
    })
}

/// Reads the header. Returns the place of the first transaction, or `None` if this is no log.
pub(super) fn read_start(log: &mut dyn File) -> io::Result<Option<End>> {
    let mut header = [0; HEADER_LEN];
    if log.size()? < HEADER_LEN as u64 {
        return Ok(None);
    }
    log.read_at(0, &mut header)?;
    let checksum = Checksum::default().add(ByteOrder::LowFirst, &header[..16]);
    let is_valid = header[..8] == MAGIC && Checksum::read(&header, 16) == checksum;
    Ok(is_valid.then_some(End {
        offset: HEADER_LEN as u64,
        checksum,
    }))
}

/// Returns true if the file belongs to another program.
///
/// A crash can leave only zeros in a new log, because the size can reach the disk before the
/// content.
pub(super) fn is_foreign(log: &mut dyn File) -> io::Result<bool> {
    let len = log.size()?.min(MAGIC.len() as u64);
    let mut start = vec![0; usize::try_from(len).expect("it is at most 8")];
    log.read_at(0, &mut start)?;
    let is_empty = start.iter().all(|&byte| byte == 0);
    Ok(!is_empty && !MAGIC.starts_with(&start))
}

/// Returns the bytes of a transaction, without the length and the checksum.
pub(super) fn encode(changes: &Changes) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (root, tree) in changes {
        for (key, change) in tree {
            varint::write(root.get().into(), &mut bytes);
            bytes.push(change.is_deleted.into());
            for part in [key, &change.record[..]] {
                varint::write(part.len() as u64, &mut bytes);
                bytes.extend_from_slice(part);
            }
        }
    }
    bytes
}

/// Joins transactions for one write, and returns the place after them.
pub(super) fn seal(transactions: &[Vec<u8>], mut end: End) -> (Vec<u8>, End) {
    let mut bytes = Vec::new();
    for transaction in transactions {
        let start = bytes.len();
        bytes.extend_from_slice(&(transaction.len() as u64).to_be_bytes());
        bytes.extend_from_slice(transaction);
        bytes.resize(bytes.len().next_multiple_of(8), 0);
        end.checksum = end.checksum.add(ByteOrder::LowFirst, &bytes[start..]);
        let checksum = bytes.len();
        bytes.resize(checksum + 8, 0);
        end.checksum.write(&mut bytes[checksum..]);
    }
    end.offset += bytes.len() as u64;
    (bytes, end)
}

/// Reads all complete transactions, and returns the newest change of each row.
///
/// A transaction whose write was interrupted ends the log. Nobody was told that it is safe.
pub(super) fn read(log: &mut dyn File) -> Result<Changes> {
    let mut changes = Changes::new();
    let Some(End { mut checksum, .. }) = read_start(log)? else {
        return Ok(changes);
    };
    let len = usize::try_from(log.size()?).map_err(|_| DAMAGED)?;
    let mut bytes = vec![0; len - HEADER_LEN];
    log.read_at(HEADER_LEN as u64, &mut bytes)?;
    let mut rest = bytes.as_slice();
    while let Some((len, after)) = rest.split_first_chunk() {
        let Ok(len) = usize::try_from(u64::from_be_bytes(*len)) else {
            break;
        };
        let Some(transaction) = after.get(..len) else {
            break;
        };
        let end = (8 + len).next_multiple_of(8);
        if rest.len() < end + 8 {
            break;
        }
        checksum = checksum.add(ByteOrder::LowFirst, &rest[..end]);
        if Checksum::read(rest, end) != checksum {
            break;
        }
        decode(transaction, &mut changes)?;
        rest = &rest[end + 8..];
    }
    Ok(changes)
}

fn decode(mut bytes: &[u8], changes: &mut Changes) -> Result<()> {
    while !bytes.is_empty() {
        let root = u32::try_from(read_number(&mut bytes)?).ok();
        let root = root.and_then(PageNo::new).ok_or(DAMAGED)?;
        let is_deleted = read_number(&mut bytes)? != 0;
        let key = read_part(&mut bytes)?.to_vec();
        let record = read_part(&mut bytes)?.into();
        let tree = changes.entry(root).or_default();
        tree.insert(key, Change { record, is_deleted });
    }
    Ok(())
}

fn read_number(bytes: &mut &[u8]) -> Result<u64> {
    let (number, len) = varint::read(bytes).ok_or(DAMAGED)?;
    *bytes = &bytes[len..];
    Ok(number)
}

fn read_part<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = usize::try_from(read_number(bytes)?).map_err(|_| DAMAGED)?;
    let (part, rest) = bytes.split_at_checked(len).ok_or(DAMAGED)?;
    *bytes = rest;
    Ok(part)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{FileName, MemoryDisk};

    fn change(tree: u32, key: &[u8], record: &[u8], is_deleted: bool) -> Changes {
        let change = Change {
            record: record.into(),
            is_deleted,
        };
        let root = PageNo::new(tree).unwrap();
        Changes::from([(root, [(key.to_vec(), change)].into())])
    }

    /// Cuts the log at every place, and changes every byte.
    #[test]
    fn a_damaged_log_ends_before_the_damage() {
        let disk = MemoryDisk::default();
        let mut log = disk.file(FileName::RowLog);
        let mut end = start(&mut log, 12).unwrap();
        assert_eq!(read_start(&mut log).unwrap(), Some(end));
        let transactions = [
            change(2, &[1], b"one", false),
            change(3, &[9; 200], &[7; 300], false),
            change(2, &[1], b"", true),
            change(2, &[2], b"four", false),
        ];
        // What a reader finds after each transaction, and where it ends.
        let mut states = vec![(end.offset, Changes::new())];
        for transaction in &transactions {
            let (bytes, new_end) = seal(&[encode(transaction)], end);
            log.write_at(end.offset, &bytes).unwrap();
            end = new_end;
            let mut changes = states.last().unwrap().1.clone();
            for (root, tree) in transaction {
                changes.entry(*root).or_default().extend(tree.clone());
            }
            assert_eq!(read(&mut log).unwrap(), changes);
            states.push((end.offset, changes));
        }

        let good = disk.read(FileName::RowLog);
        assert_eq!(good.len() as u64, end.offset);
        for at in 0..good.len() {
            let mut damaged = good.clone();
            damaged[at] ^= 1 << (at % 8);
            for bytes in [&good[..at], &damaged] {
                disk.write(FileName::RowLog, bytes.to_vec());
                let mut complete = states.iter().rev();
                let state = complete.find(|(end, _)| *end <= at as u64);
                let expected = state.map_or_else(Changes::new, |state| state.1.clone());
                assert_eq!(read(&mut log).unwrap(), expected, "at {at}");
            }
        }
        // Old transactions do not come back when the log starts again.
        disk.write(FileName::RowLog, good.clone());
        start(&mut log, 13).unwrap();
        let mut bytes = disk.read(FileName::RowLog);
        bytes.extend_from_slice(&good[HEADER_LEN..]);
        disk.write(FileName::RowLog, bytes);
        assert_eq!(read(&mut log).unwrap(), Changes::new());
    }
}
