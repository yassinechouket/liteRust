//! The order of values.

use std::cmp::Ordering;

use super::Value;
use crate::{Error, Result};

/// A rule for the order of texts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Collation {
    /// Compares the bytes.
    Binary,
    /// The letters A to Z are equal to a to z. After a zero byte, only the length counts.
    NoCase,
    /// Spaces at the end do not count.
    RTrim,
}

impl Collation {
    /// Finds a rule by its name.
    pub fn from_name(name: &str) -> Result<Self> {
        match name.to_ascii_uppercase().as_str() {
            "BINARY" => Ok(Self::Binary),
            "NOCASE" => Ok(Self::NoCase),
            "RTRIM" => Ok(Self::RTrim),
            _ => Err(Error::Invalid(format!(
                "no such collation sequence: {name}"
            ))),
        }
    }

    fn compare(self, left: &str, right: &str) -> Ordering {
        match self {
            Self::Binary => left.cmp(right),
            Self::NoCase => {
                let key = |text: &str| {
                    let start = text.split('\0').next().unwrap_or_default();
                    (start.to_ascii_lowercase(), text.len())
                };
                key(left).cmp(&key(right))
            }
            Self::RTrim => left.trim_end_matches(' ').cmp(right.trim_end_matches(' ')),
        }
    }
}

/// How one column of an index is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyColumn {
    /// The rule for texts.
    pub collation: Collation,
    /// `DESC`: the largest value comes first.
    pub descending: bool,
}

/// The order of the entries of an index.
///
/// An entry has one more value than there are columns, which is the rowid. It is an integer, and
/// always ascending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyOrder {
    pub columns: Vec<KeyColumn>,
}

impl KeyOrder {
    /// Compares an entry with a key. The first different value decides.
    ///
    /// If the key has fewer values, only the start of the entry counts.
    pub(crate) fn compare(&self, entry: &[Value], key: &[Value]) -> Ordering {
        for (i, (value, other)) in entry.iter().zip(key).enumerate() {
            let column = self.columns.get(i);
            let collation = column.map_or(Collation::Binary, |column| column.collation);
            let order = value.compare(other, collation);
            if order.is_ne() {
                let descending = column.is_some_and(|column| column.descending);
                return if descending { order.reverse() } else { order };
            }
        }
        // A damaged entry can be too short.
        entry.len().min(key.len()).cmp(&key.len())
    }
}

impl Value {
    /// Compares two values of any type. This order is also the order of `ORDER BY`.
    ///
    /// NULL is the smallest value. Then come numbers, texts, and blobs.
    pub(crate) fn compare(&self, other: &Self, collation: Collation) -> Ordering {
        match (self, other) {
            (Self::Integer(left), Self::Integer(right)) => left.cmp(right),
            (Self::Real(left), Self::Real(right)) => compare_reals(*left, *right),
            (Self::Integer(left), Self::Real(right)) => compare_integer_with_real(*left, *right),
            (Self::Real(left), Self::Integer(right)) => {
                compare_integer_with_real(*right, *left).reverse()
            }
            (Self::Text(left), Self::Text(right)) => collation.compare(left, right),
            (Self::Blob(left), Self::Blob(right)) => left.cmp(right),
            _ => self.type_rank().cmp(&other.type_rank()),
        }
    }

    fn type_rank(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Integer(_) | Self::Real(_) => 1,
            Self::Text(_) => 2,
            Self::Blob(_) => 3,
        }
    }
}

/// Compares two reals. SQLite stores NULL instead of NaN, so there is always an answer.
fn compare_reals(left: f64, right: f64) -> Ordering {
    left.partial_cmp(&right).unwrap_or(Ordering::Equal)
}

/// Compares without rounding.
///
/// An `f64` has only 53 bits for its digits. 9007199254740993 would become
/// 9007199254740992.0, so a simple conversion would find wrong pairs equal.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "the first comparison makes sure that the real fits into an i64"
)]
fn compare_integer_with_real(integer: i64, real: f64) -> Ordering {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if real >= LIMIT {
        return Ordering::Less;
    }
    if real < -LIMIT {
        return Ordering::Greater;
    }
    let whole = real as i64;
    // If the whole parts are equal, the fraction decides.
    integer
        .cmp(&whole)
        .then_with(|| compare_reals(whole as f64, real))
}
