//! Keys of rows and index entries, which can be compared as bytes.
//!
//! The store keeps tables and indexes in the same kind of map. So a rowid becomes 8 bytes, and an
//! index entry becomes a key of the [sorter](crate::sorter). In both cases, the order of the keys
//! is the order in the B-tree.

use std::slice;

use crate::Value;
use crate::sorter::{NUMBER_LEN, SortColumn, encode_key};
use crate::value::{Collation, KeyColumn, KeyOrder};

/// Adds the key of a row to `out`.
///
/// The high byte comes first. The sign bit changes, because the negative numbers must come first.
pub(super) fn write_rowid(rowid: i64, out: &mut Vec<u8>) {
    out.extend_from_slice(&(rowid ^ i64::MIN).to_be_bytes());
}

pub(super) fn of_rowid(rowid: i64) -> Vec<u8> {
    let mut key = Vec::with_capacity(8);
    write_rowid(rowid, &mut key);
    key
}

/// Returns the rowid of a key, or `None` if the key does not belong to a table.
pub(super) fn to_rowid(key: &[u8]) -> Option<i64> {
    Some(i64::from_be_bytes(key.try_into().ok()?) ^ i64::MIN)
}

/// Adds the key of an index entry to `out`, or the start of it if there are fewer values.
pub(super) fn write_entry(order: &KeyOrder, values: &[Value], out: &mut Vec<u8>) {
    const ROWID: KeyColumn = KeyColumn {
        collation: Collation::Binary,
        descending: false,
    };
    for (i, value) in values.iter().enumerate() {
        let key = order.columns.get(i).copied().unwrap_or(ROWID);
        let column = SortColumn {
            key,
            nulls_first: !key.descending,
        };
        encode_key(slice::from_ref(value), &[column], out);
    }
}

pub(super) fn of_entry(order: &KeyOrder, values: &[Value]) -> Vec<u8> {
    let mut key = Vec::new();
    write_entry(order, values, &mut key);
    key
}

/// Returns the key of an index entry without its rowid.
pub(super) fn without_rowid(key: &[u8]) -> &[u8] {
    &key[..key.len() - NUMBER_LEN]
}

/// Returns the smallest key that is larger than all keys with this start.
///
/// Returns `None` if there is no such key.
pub(super) fn after_all(start: &[u8]) -> Option<Vec<u8>> {
    let last = start.iter().rposition(|&byte| byte < u8::MAX)?;
    let mut key = start[..=last].to_vec();
    key[last] += 1;
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keys_of_rowids_have_their_order() {
        let rowids = [i64::MIN, -256, -255, -1, 0, 1, 255, 256, i64::MAX];
        for pair in rowids.windows(2) {
            assert!(of_rowid(pair[0]) < of_rowid(pair[1]), "{pair:?}");
        }
        for rowid in rowids {
            assert_eq!(to_rowid(&of_rowid(rowid)), Some(rowid));
        }
        assert_eq!(to_rowid(&[0; 9]), None);
    }

    #[test]
    fn a_key_after_all_others_has_nothing_in_between() {
        assert_eq!(after_all(&[1, 2]), Some(vec![1, 3]));
        assert_eq!(after_all(&[1, 0xff, 0xff]), Some(vec![2]));
        assert_eq!(after_all(&[0xff]), None);
        assert_eq!(after_all(&[]), None);
    }
}
