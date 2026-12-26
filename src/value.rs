//! SQL values.

mod compare;
mod convert;
mod strict;

use std::fmt;

pub(crate) use compare::{Collation, KeyColumn, KeyOrder};
pub(crate) use convert::{Affinity, unquoted_type};
pub(crate) use strict::StrictType;

/// One SQL value. SQLite has exactly these five storage classes.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// A missing value.
    Null,
    /// A signed 64-bit integer.
    Integer(i64),
    /// A 64-bit floating-point number.
    Real(f64),
    /// UTF-8 text.
    Text(String),
    /// Raw bytes.
    Blob(Vec<u8>),
}

impl Value {
    /// Replaces the value with a copy of another one. A text keeps its memory for the new text.
    pub(crate) fn assign(&mut self, new: ValueRef<'_>) {
        match (self, new) {
            (Self::Text(text), ValueRef::Text(new)) => {
                text.clear();
                text.push_str(new);
            }
            (value, new) => *value = new.into(),
        }
    }

    /// Returns the name of the storage class, as the function `typeof` does.
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Integer(_) => "integer",
            Self::Real(_) => "real",
            Self::Text(_) => "text",
            Self::Blob(_) => "blob",
        }
    }
}

/// A value whose text or bytes stay where they are, for example on a page.
///
/// So a comparison needs no copy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ValueRef<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(&'a str),
    Blob(&'a [u8]),
}

impl<'a> From<&'a Value> for ValueRef<'a> {
    fn from(value: &'a Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Integer(n) => Self::Integer(*n),
            Value::Real(x) => Self::Real(*x),
            Value::Text(text) => Self::Text(text),
            Value::Blob(bytes) => Self::Blob(bytes),
        }
    }
}

impl From<ValueRef<'_>> for Value {
    fn from(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(n) => Self::Integer(n),
            ValueRef::Real(x) => Self::Real(x),
            ValueRef::Text(text) => Self::Text(text.to_owned()),
            ValueRef::Blob(bytes) => Self::Blob(bytes.to_vec()),
        }
    }
}

impl From<i64> for Value {
    fn from(n: i64) -> Self {
        Self::Integer(n)
    }
}

/// Writes the value as a SQL literal, such as `'it''s'` or `x'00ff'`.
///
/// SQL has no literal for text that contains a NUL character. Such text is written as it is.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("NULL"),
            Self::Integer(n) => write!(f, "{n}"),
            // SQL has no word for infinity. A literal that is too large becomes infinity.
            Self::Real(f64::INFINITY) => f.write_str("9e999"),
            Self::Real(f64::NEG_INFINITY) => f.write_str("-9e999"),
            // `{:?}` keeps the ".0" of 3.0, so a real never looks like an integer.
            Self::Real(x) => write!(f, "{x:?}"),
            Self::Text(text) => write!(f, "'{}'", text.replace('\'', "''")),
            Self::Blob(bytes) => {
                f.write_str("x'")?;
                for byte in bytes {
                    write!(f, "{byte:02x}")?;
                }
                f.write_str("'")
            }
        }
    }
}
