//! Calculations and comparisons.

use std::cmp::Ordering;
use std::fmt;

use super::MAX_LENGTH;
use super::insn::Reg;
use crate::value::{Affinity, Collation};
use crate::{Error, Result, Value};

/// An operator that calculates a new value. If one operand is NULL, the result is NULL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    BitAnd,
    BitOr,
    ShiftLeft,
    ShiftRight,
    Concat,
}

impl Arithmetic {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Add => "Add",
            Self::Subtract => "Subtract",
            Self::Multiply => "Multiply",
            Self::Divide => "Divide",
            Self::Remainder => "Remainder",
            Self::BitAnd => "BitAnd",
            Self::BitOr => "BitOr",
            Self::ShiftLeft => "ShiftLeft",
            Self::ShiftRight => "ShiftRight",
            Self::Concat => "Concat",
        }
    }

    pub(super) fn symbol(self) -> &'static str {
        match self {
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
            Self::Remainder => "%",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::ShiftLeft => "<<",
            Self::ShiftRight => ">>",
            Self::Concat => "||",
        }
    }

    pub(super) fn apply(self, left: &Value, right: &Value) -> Result<Value> {
        if *left == Value::Null || *right == Value::Null {
            return Ok(Value::Null);
        }
        Ok(match self {
            Self::BitAnd => Value::Integer(left.to_integer() & right.to_integer()),
            Self::BitOr => Value::Integer(left.to_integer() | right.to_integer()),
            Self::ShiftLeft => Value::Integer(shift_left(left.to_integer(), right.to_integer())),
            Self::ShiftRight => Value::Integer(shift_left(
                left.to_integer(),
                right.to_integer().saturating_neg(),
            )),
            Self::Concat => concat(left, right)?,
            Self::Add | Self::Subtract | Self::Multiply | Self::Divide | Self::Remainder => {
                self.calculate(left, right)
            }
        })
    }

    /// Calculates with integers if possible, and with real numbers if not.
    ///
    /// An integer that does not fit into 64 bits also becomes real. This loses digits, but it
    /// is not an error.
    fn calculate(self, left: &Value, right: &Value) -> Value {
        if let (Value::Integer(a), Value::Integer(b)) = (left.to_number(), right.to_number()) {
            if b == 0 && matches!(self, Self::Divide | Self::Remainder) {
                return Value::Null;
            }
            let exact = match self {
                Self::Add => a.checked_add(b),
                Self::Subtract => a.checked_sub(b),
                Self::Multiply => a.checked_mul(b),
                Self::Divide => a.checked_div(b),
                _ => Some(a.wrapping_rem(b)),
            };
            if let Some(exact) = exact {
                return Value::Integer(exact);
            }
        }
        let (a, b) = (left.to_real(), right.to_real());
        let result = match self {
            Self::Add => a + b,
            Self::Subtract => a - b,
            Self::Multiply => a * b,
            Self::Divide if b == 0.0 => return Value::Null,
            Self::Divide => a / b,
            // The remainder uses the integer parts, even of real numbers.
            _ => match right.to_integer() {
                0 => return Value::Null,
                b => Value::Integer(left.to_integer().wrapping_rem(b)).to_real(),
            },
        };
        // "Infinity minus infinity" has no result, and SQL has no NaN.
        if result.is_nan() {
            Value::Null
        } else {
            Value::Real(result)
        }
    }
}

/// Shifts the bits. A negative distance shifts to the right, which keeps the sign.
fn shift_left(bits: i64, distance: i64) -> i64 {
    let count = u32::try_from(distance.unsigned_abs()).unwrap_or(u32::MAX);
    if distance >= 0 {
        bits.checked_shl(count).unwrap_or(0)
    } else {
        bits.checked_shr(count)
            .unwrap_or(if bits < 0 { -1 } else { 0 })
    }
}

fn concat(left: &Value, right: &Value) -> Result<Value> {
    let (Some(left), Some(right)) = (left.to_text()?, right.to_text()?) else {
        return Ok(Value::Null);
    };
    if left.len() + right.len() > MAX_LENGTH {
        return Err(too_big());
    }
    Ok(Value::Text(format!("{left}{right}")))
}

pub(super) fn too_big() -> Error {
    Error::Invalid("string or blob too big".to_owned())
}

/// How to compare two values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    /// Like `Equal`, but NULL is equal to NULL.
    Is,
    IsNot,
}

impl CompareOp {
    /// Returns the operator with the opposite answer. NULL stays NULL.
    pub(crate) fn negate(self) -> Self {
        match self {
            Self::Equal => Self::NotEqual,
            Self::NotEqual => Self::Equal,
            Self::Less => Self::GreaterOrEqual,
            Self::LessOrEqual => Self::Greater,
            Self::Greater => Self::LessOrEqual,
            Self::GreaterOrEqual => Self::Less,
            Self::Is => Self::IsNot,
            Self::IsNot => Self::Is,
        }
    }

    /// Returns the operator for exchanged operands, so `a < b` becomes `b > a`.
    pub(crate) fn reverse(self) -> Self {
        match self {
            Self::Less => Self::Greater,
            Self::LessOrEqual => Self::GreaterOrEqual,
            Self::Greater => Self::Less,
            Self::GreaterOrEqual => Self::LessOrEqual,
            Self::Equal | Self::NotEqual | Self::Is | Self::IsNot => self,
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Self::Equal => "=",
            Self::NotEqual => "<>",
            Self::Less => "<",
            Self::LessOrEqual => "<=",
            Self::Greater => ">",
            Self::GreaterOrEqual => ">=",
            Self::Is => "is",
            Self::IsNot => "is not",
        }
    }
}

/// A complete comparison of two registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Comparison {
    /// The operator.
    pub op: CompareOp,
    /// The register before the operator.
    pub left: Reg,
    /// The register after the operator.
    pub right: Reg,
    /// The conversion before the comparison.
    pub affinity: Affinity,
    /// The rule for texts.
    pub collation: Collation,
}

impl Comparison {
    /// Returns the answer, or `None` for NULL.
    pub(super) fn test(&self, registers: &[Value]) -> Option<bool> {
        let (left, right) = (&registers[self.left], &registers[self.right]);
        if (*left == Value::Null || *right == Value::Null)
            && !matches!(self.op, CompareOp::Is | CompareOp::IsNot)
        {
            return None;
        }
        let is_text = |value: &Value| matches!(value, Value::Text(_));
        // The conversion only matters if one of the values is a text.
        let order = if self.affinity == Affinity::Blob || !(is_text(left) || is_text(right)) {
            left.compare(right, self.collation)
        } else if self.affinity.is_numeric() {
            let left = left.clone().with_numeric_text();
            left.compare(&right.clone().with_numeric_text(), self.collation)
        } else {
            let left = left.clone().with_affinity(Affinity::Text);
            left.compare(&right.clone().with_affinity(Affinity::Text), self.collation)
        };
        Some(match self.op {
            CompareOp::Equal | CompareOp::Is => order == Ordering::Equal,
            CompareOp::NotEqual | CompareOp::IsNot => order != Ordering::Equal,
            CompareOp::Less => order == Ordering::Less,
            CompareOp::LessOrEqual => order != Ordering::Greater,
            CompareOp::Greater => order == Ordering::Greater,
            CompareOp::GreaterOrEqual => order != Ordering::Less,
        })
    }
}

impl fmt::Display for Comparison {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "r{} {} r{}", self.left, self.op.symbol(), self.right)?;
        match self.affinity {
            Affinity::Blob => {}
            affinity if affinity.is_numeric() => write!(f, " as numbers")?,
            _ => write!(f, " as texts")?,
        }
        match self.collation {
            Collation::Binary => Ok(()),
            collation => write!(f, " with {collation:?}"),
        }
    }
}

/// `AND`: one false is enough for false, even next to NULL.
pub(super) fn and(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// `OR`: one true is enough for true, even next to NULL.
pub(super) fn or(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}
