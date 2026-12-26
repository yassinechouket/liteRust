//! The record under a cursor.

use std::task::{Poll, ready};

use crate::btree::LongRecord;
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
    /// The record, if a part of it is on overflow pages.
    long: Option<LongRecord>,
}

impl CurrentRecord {
    /// Must be called when the cursor moves.
    pub(super) fn forget(&mut self) {
        self.is_known = false;
        self.long = None;
    }

    /// Finds all values of the record at `payload`, which is the current one.
    ///
    /// The parts of a long record stay here while the next one is on its way.
    fn poll(&mut self, pager: &Pager, payload: &Payload<'_>) -> Poll<Result<()>> {
        if self.is_known {
            return Poll::Ready(Ok(()));
        }
        if self.long.is_none() && payload.first_overflow_page.is_some() {
            self.long = Some(LongRecord::new(pager, payload)?);
        }
        if let Some(long) = &mut self.long {
            ready!(long.poll(pager))?;
        }
        let record = self.long.as_ref().map_or(payload.local, LongRecord::bytes);
        self.fields.clear();
        for field in record::fields(record)? {
            self.fields.push(field?);
        }
        self.is_known = true;
        Poll::Ready(Ok(()))
    }

    /// Returns what [`poll`](Self::poll) has found, and the bytes of the record.
    fn known<'a>(&'a self, payload: &Payload<'a>) -> (&'a [Field], &'a [u8]) {
        let record = self.long.as_ref().map_or(payload.local, LongRecord::bytes);
        (&self.fields, record)
    }

    /// Returns one value, or `None` if the record has fewer values.
    pub(super) fn poll_column<'a>(
        &'a mut self,
        pager: &Pager,
        payload: &Payload<'a>,
        column: usize,
    ) -> Poll<Result<Option<ValueRef<'a>>>> {
        ready!(self.poll(pager, payload))?;
        let (fields, record) = self.known(payload);
        let field = fields.get(column);
        Poll::Ready(field.map(|field| field.value(record)).transpose())
    }

    /// Returns all values, without decoding them yet.
    pub(super) fn values<'a>(
        &'a mut self,
        pager: &Pager,
        payload: &Payload<'a>,
    ) -> Result<impl Iterator<Item = Result<ValueRef<'a>>>> {
        pager.wait_for(|| self.poll(pager, payload))?;
        let (fields, record) = self.known(payload);
        Ok(fields.iter().map(|field| field.value(record)))
    }

    /// Returns the rowid at the end of an index entry.
    pub(super) fn rowid(&mut self, pager: &Pager, payload: &Payload<'_>) -> Result<i64> {
        pager.wait_for(|| self.poll(pager, payload))?;
        let (fields, record) = self.known(payload);
        match fields.last().map(|field| field.value(record)).transpose()? {
            Some(ValueRef::Integer(rowid)) => Ok(rowid),
            _ => Err(Error::Corrupt("an index entry has no rowid")),
        }
    }
}
