//! The types of the columns in a `STRICT` table.

use super::Value;

/// The type of a column in a `STRICT` table. Other tables accept any value in any column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictType {
    Any,
    Blob,
    Int,
    Integer,
    Real,
    Text,
}

impl StrictType {
    const ALL: [Self; 6] = [
        Self::Any,
        Self::Blob,
        Self::Int,
        Self::Integer,
        Self::Real,
        Self::Text,
    ];

    /// Returns `None` for a type that a `STRICT` table cannot have.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|known| known.name().eq_ignore_ascii_case(name))
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Any => "ANY",
            Self::Blob => "BLOB",
            Self::Int => "INT",
            Self::Integer => "INTEGER",
            Self::Real => "REAL",
            Self::Text => "TEXT",
        }
    }

    /// Returns true if a column of this type can hold the value.
    pub fn accepts(self, value: &Value) -> bool {
        match value {
            Value::Null => true,
            Value::Integer(_) => matches!(self, Self::Any | Self::Int | Self::Integer),
            Value::Real(_) => matches!(self, Self::Any | Self::Real),
            Value::Text(_) => matches!(self, Self::Any | Self::Text),
            Value::Blob(_) => matches!(self, Self::Any | Self::Blob),
        }
    }
}
