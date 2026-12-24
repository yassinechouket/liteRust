//! The record format, which stores the values of one row.
//!
//! ```text
//! +------------+--------+--------+-----+---------+---------+-----+
//! | header len | type 1 | type 2 | ... | value 1 | value 2 | ... |
//! +------------+--------+--------+-----+---------+---------+-----+
//! |<------------- header ------------->|<--------- body -------->|
//! ```
//!
//! The header length and the types are varints. The header length counts itself.

use crate::format::varint;
use crate::{Error, Result, Value};

/// The storage class and the length of one value, packed into one number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialType {
    /// Code 0.
    Null,
    /// Code 1. The integer types are big-endian and signed.
    Int8,
    /// Code 2.
    Int16,
    /// Code 3.
    Int24,
    /// Code 4.
    Int32,
    /// Code 5. There is no 40-bit or 56-bit type.
    Int48,
    /// Code 6.
    Int64,
    /// Code 7.
    Real,
    /// Code 8. The integer 0, which needs no body bytes.
    Zero,
    /// Code 9. The integer 1, which needs no body bytes.
    One,
    /// Even codes from 12. Holds the length in bytes.
    Blob(usize),
    /// Odd codes from 13. Holds the length in bytes.
    Text(usize),
}

impl SerialType {
    /// Converts the number stored in a record header.
    pub fn from_code(code: u64) -> Result<Self> {
        Ok(match code {
            0 => Self::Null,
            1 => Self::Int8,
            2 => Self::Int16,
            3 => Self::Int24,
            4 => Self::Int32,
            5 => Self::Int48,
            6 => Self::Int64,
            7 => Self::Real,
            8 => Self::Zero,
            9 => Self::One,
            10 | 11 => return Err(Error::Corrupt("serial types 10 and 11 are reserved")),
            12.. => {
                let len = usize::try_from((code - 12) / 2)
                    .map_err(|_| Error::Corrupt("value is larger than memory"))?;
                if code.is_multiple_of(2) {
                    Self::Blob(len)
                } else {
                    Self::Text(len)
                }
            }
        })
    }

    /// Returns the number to store in a record header.
    pub fn code(self) -> u64 {
        match self {
            Self::Null => 0,
            Self::Int8 => 1,
            Self::Int16 => 2,
            Self::Int24 => 3,
            Self::Int32 => 4,
            Self::Int48 => 5,
            Self::Int64 => 6,
            Self::Real => 7,
            Self::Zero => 8,
            Self::One => 9,
            Self::Blob(len) => 12 + 2 * len as u64,
            Self::Text(len) => 13 + 2 * len as u64,
        }
    }

    /// Returns the number of body bytes that a value of this type uses.
    pub fn content_len(self) -> usize {
        match self {
            Self::Null | Self::Zero | Self::One => 0,
            Self::Int8 => 1,
            Self::Int16 => 2,
            Self::Int24 => 3,
            Self::Int32 => 4,
            Self::Int48 => 6,
            Self::Int64 | Self::Real => 8,
            Self::Blob(len) | Self::Text(len) => len,
        }
    }

    /// Chooses the smallest type that can store `value`.
    pub fn of(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Integer(n) => Self::of_integer(*n),
            // SQL has no NaN. SQLite stores NULL instead.
            Value::Real(x) if x.is_nan() => Self::Null,
            Value::Real(_) => Self::Real,
            Value::Text(text) => Self::Text(text.len()),
            Value::Blob(bytes) => Self::Blob(bytes.len()),
        }
    }

    fn of_integer(n: i64) -> Self {
        // A signed integer of `bits` bits holds -2^(bits-1) up to 2^(bits-1) - 1.
        let fits = |bits: u32| (-1 << (bits - 1)..1 << (bits - 1)).contains(&n);
        match n {
            0 => Self::Zero,
            1 => Self::One,
            _ if fits(8) => Self::Int8,
            _ if fits(16) => Self::Int16,
            _ if fits(24) => Self::Int24,
            _ if fits(32) => Self::Int32,
            _ if fits(48) => Self::Int48,
            _ => Self::Int64,
        }
    }
}

/// The longest record header that SQLite accepts, in bytes.
///
/// It has room for 32,768 columns with types of 3 bytes, and 3 bytes for the length.
/// One byte of header can become a [`Value`] of 32 bytes, so without this limit a
/// damaged file could use much more memory than its own size.
const MAX_HEADER_LEN: usize = 32_768 * 3 + 3;

/// Decodes a record from a UTF-8 database into its values.
///
/// # Errors
///
/// Returns [`Error::Unsupported`] for text that is not valid UTF-8. Turso also
/// rejects it, and SQLite returns it unchanged.
pub fn decode(record: &[u8]) -> Result<Vec<Value>> {
    const BAD_HEADER: Error = Error::Corrupt("record header is cut short");

    let (header_len, used) = varint::read(record).ok_or(BAD_HEADER)?;
    let header_len = usize::try_from(header_len).map_err(|_| BAD_HEADER)?;
    if header_len > MAX_HEADER_LEN {
        return Err(Error::Corrupt(
            "a record header is longer than SQLite allows",
        ));
    }
    let mut types = record.get(used..header_len).ok_or(BAD_HEADER)?;
    let mut body = &record[header_len..];

    let mut values = Vec::new();
    while !types.is_empty() {
        let (code, used) = varint::read(types).ok_or(BAD_HEADER)?;
        types = &types[used..];

        let serial_type = SerialType::from_code(code)?;
        let (content, rest) = body
            .split_at_checked(serial_type.content_len())
            .ok_or(Error::Corrupt("record body is cut short"))?;
        body = rest;
        values.push(decode_value(serial_type, content)?);
    }

    if !body.is_empty() {
        return Err(Error::Corrupt("record body has bytes that no column uses"));
    }
    Ok(values)
}

fn decode_value(serial_type: SerialType, content: &[u8]) -> Result<Value> {
    Ok(match serial_type {
        SerialType::Null => Value::Null,
        SerialType::Zero => Value::Integer(0),
        SerialType::One => Value::Integer(1),
        SerialType::Int8
        | SerialType::Int16
        | SerialType::Int24
        | SerialType::Int32
        | SerialType::Int48
        | SerialType::Int64 => Value::Integer(decode_integer(content)),
        SerialType::Real => {
            // An IEEE 754 double has the same 8 bytes as the integer with its bits.
            let x = f64::from_bits(decode_integer(content).cast_unsigned());
            if x.is_nan() {
                Value::Null
            } else {
                Value::Real(x)
            }
        }
        SerialType::Blob(_) => Value::Blob(content.to_vec()),
        SerialType::Text(_) => {
            let text = str::from_utf8(content)
                .map_err(|_| Error::Unsupported("a text is not valid UTF-8"))?;
            Value::Text(text.to_owned())
        }
    })
}

/// Widens a big-endian signed integer of 1 to 8 bytes to 64 bits.
fn decode_integer(content: &[u8]) -> i64 {
    // The top bit is the sign. Copying it into the new high bytes keeps the value.
    let sign = if content[0] & 0x80 == 0 { 0x00 } else { 0xff };
    let mut wide = [sign; 8];
    wide[8 - content.len()..].copy_from_slice(content);
    i64::from_be_bytes(wide)
}

/// Encodes values into a record, with the same bytes that SQLite writes.
///
/// The database must use schema format 4, which SQLite has used by default since 2006.
/// Older formats do not have the types [`SerialType::Zero`] and [`SerialType::One`].
pub fn encode(values: &[Value]) -> Vec<u8> {
    let types: Vec<SerialType> = values.iter().map(SerialType::of).collect();
    let types_len = types.iter().map(|t| varint::len(t.code())).sum();
    let body_len: usize = types.iter().map(|t| t.content_len()).sum();
    let header_len = header_len(types_len);

    let mut record = Vec::with_capacity(header_len + body_len);
    varint::write(header_len as u64, &mut record);
    for serial_type in &types {
        varint::write(serial_type.code(), &mut record);
    }
    for (value, serial_type) in values.iter().zip(&types) {
        match value {
            Value::Null => {}
            Value::Integer(n) => {
                record.extend_from_slice(&n.to_be_bytes()[8 - serial_type.content_len()..]);
            }
            Value::Real(x) if x.is_nan() => {}
            Value::Real(x) => record.extend_from_slice(&x.to_be_bytes()),
            Value::Text(text) => record.extend_from_slice(text.as_bytes()),
            Value::Blob(bytes) => record.extend_from_slice(bytes),
        }
    }
    record
}

/// Returns the header length for types that use `types_len` bytes.
///
/// The length counts its own varint. Adding that varint can push the length
/// from 127 to 128, and then the varint itself needs one more byte.
fn header_len(types_len: usize) -> usize {
    let first_try = types_len + varint::len(types_len as u64);
    types_len + varint::len(first_try as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_row_from_lesson_0() {
        let record = b"\x04\x00\x17\x01grace\x55";
        let row = [Value::Null, Value::Text("grace".into()), Value::Integer(85)];
        assert_eq!(decode(record).unwrap(), row);
        assert_eq!(encode(&row), record);
    }

    #[test]
    fn nan_becomes_null() {
        assert_eq!(encode(&[Value::Real(f64::NAN)]), encode(&[Value::Null]));

        let mut stored_nan = vec![2, 7];
        stored_nan.extend_from_slice(&f64::NAN.to_be_bytes());
        assert_eq!(decode(&stored_nan).unwrap(), [Value::Null]);
    }

    #[test]
    fn rejects_broken_records() {
        let cases: [(&str, &[u8]); 8] = [
            ("no bytes", &[]),
            ("header length 0", &[0]),
            ("header longer than the record", &[5, 1]),
            (
                "type varint crosses the end of the header",
                &[&[2, 0x81, 0x00][..], &[0; 57]].concat(),
            ),
            ("reserved type 10", &[2, 10]),
            ("reserved type 11", &[2, 11]),
            ("body too short", &[2, 2, 0x01]),
            ("body too long", &[2, 1, 0x01, 0x02]),
        ];
        for (name, record) in cases {
            let result = decode(record);
            assert!(
                matches!(result, Err(Error::Corrupt(_))),
                "{name}: {result:?}"
            );
        }
    }

    #[test]
    fn text_must_be_utf8() {
        let result = decode(&[2, 15, 0xff]);
        assert!(matches!(result, Err(Error::Unsupported(_))), "{result:?}");
    }

    #[test]
    fn the_header_has_the_same_limit_as_in_sqlite() {
        let nulls = |header_len: usize| {
            let mut record = Vec::new();
            varint::write(header_len as u64, &mut record);
            record.resize(header_len, 0);
            record
        };
        assert_eq!(decode(&nulls(98_307)).unwrap().len(), 98_304);
        assert!(matches!(decode(&nulls(98_308)), Err(Error::Corrupt(_))));
    }

    #[test]
    fn a_huge_length_is_an_error_and_not_an_allocation() {
        let mut record = vec![10];
        varint::write(u64::MAX, &mut record);
        assert!(matches!(decode(&record), Err(Error::Corrupt(_))));
    }
}
