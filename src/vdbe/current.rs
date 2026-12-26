//! The record under a cursor.

use std::borrow::Cow;

use crate::btree::read_record;
use crate::format::cell::Payload;
use crate::format::record::{self, Field};
use crate::pager::Pager;
use crate::value::ValueRef;
use crate::{Error, Result};

/// What a cursor knows about its current record.
///
/// The first read finds the place of all values. Each value is only decoded when a program reads
/// it. The list of places keeps its memory for the next record.
#[derive(Debug, Default)]
pub(super) struct CurrentRecord {
    is_known: bool,
    fields: Vec<Field>,
    /// The whole record, if a part of it is on overflow pages.
    joined: Option<Vec<u8>>,
}

impl CurrentRecord {
    /// Must be called when the cursor moves.
    pub(super) fn forget(&mut self) {
        self.is_known = false;
        self.joined = None;
    }

    /// Returns the fields and the bytes of the record at `payload`, which is the current one.
    fn read<'a>(
        &'a mut self,
        pager: &Pager,
        payload: &Payload<'a>,
    ) -> Result<(&'a [Field], &'a [u8])> {
        if !self.is_known {
            let record = read_record(pager, payload)?;
            self.fields.clear();
            for field in record::fields(&record)? {
                self.fields.push(field?);
            }
            if let Cow::Owned(record) = record {
                self.joined = Some(record);
            }
            self.is_known = true;
        }
        let record = self.joined.as_deref().unwrap_or(payload.local);
        Ok((&self.fields, record))
    }

    /// Returns one value, or `None` if the record has fewer values.
    pub(super) fn column<'a>(
        &'a mut self,
        pager: &Pager,
        payload: &Payload<'a>,
        column: usize,
    ) -> Result<Option<ValueRef<'a>>> {
        let (fields, record) = self.read(pager, payload)?;
        fields
            .get(column)
            .map(|field| field.value(record))
            .transpose()
    }

    /// Returns all values, without decoding them yet.
    pub(super) fn values<'a>(
        &'a mut self,
        pager: &Pager,
        payload: &Payload<'a>,
    ) -> Result<impl Iterator<Item = Result<ValueRef<'a>>>> {
        let (fields, record) = self.read(pager, payload)?;
        Ok(fields.iter().map(|field| field.value(record)))
    }

    /// Returns the rowid at the end of an index entry.
    pub(super) fn rowid(&mut self, pager: &Pager, payload: &Payload<'_>) -> Result<i64> {
        let (fields, record) = self.read(pager, payload)?;
        match fields.last().map(|field| field.value(record)).transpose()? {
            Some(ValueRef::Integer(rowid)) => Ok(rowid),
            _ => Err(Error::Corrupt("an index entry has no rowid")),
        }
    }
}
