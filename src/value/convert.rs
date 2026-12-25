//! Conversions between numbers and texts, with the same rules as SQLite.

use std::borrow::Cow;

use super::Value;
use crate::{Error, Result};

/// The type that a column or a `CAST` prefers.
///
/// A column in SQLite does not force a type. It only converts a value if nothing gets lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Affinity {
    /// No preference. Values stay as they are.
    Blob,
    /// Numbers become texts.
    Text,
    /// Texts that look like a number become one.
    Numeric,
    /// Like `Numeric`. Only a `CAST` treats them differently.
    Integer,
    /// Like `Numeric`, but integers become real numbers.
    Real,
}

impl Affinity {
    /// Finds the affinity of a type name. SQLite only looks for a few parts of words.
    pub fn of_type(name: &str) -> Self {
        let name = unquoted_type(name);
        let name = name.to_ascii_uppercase();
        let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
        if has(&["INT"]) {
            Self::Integer
        } else if has(&["CHAR", "CLOB", "TEXT"]) {
            Self::Text
        } else if has(&["BLOB"]) {
            Self::Blob
        } else if has(&["REAL", "FLOA", "DOUB"]) {
            Self::Real
        } else {
            Self::Numeric
        }
    }

    /// Returns true if texts become numbers.
    pub fn is_numeric(self) -> bool {
        matches!(self, Self::Numeric | Self::Integer | Self::Real)
    }
}

/// The number at the start of a text, such as `12.5` in `12.5 kg`.
struct NumberPrefix<'a> {
    /// Digits with a sign, a point, and an exponent. It is empty if there is no number.
    number: &'a str,
    /// True if the number has a point or an exponent.
    is_real: bool,
    /// True if nothing but white space is around the number.
    is_whole_text: bool,
}

/// Removes white space at the start.
fn without_space(text: &[u8]) -> &[u8] {
    let is_space = |byte: &&u8| matches!(**byte, b'\t'..=b'\r' | b' ');
    &text[text.iter().take_while(is_space).count()..]
}

fn number_prefix(text: &[u8]) -> NumberPrefix<'_> {
    let text = without_space(text);
    let digits = |at: usize| {
        let rest = text.get(at..).unwrap_or_default();
        rest.iter().take_while(|byte| byte.is_ascii_digit()).count()
    };

    let sign = usize::from(matches!(text.first(), Some(b'+' | b'-')));
    let whole_digits = digits(sign);
    let mut len = sign + whole_digits;
    let mut is_real = false;
    let mut has_digits = whole_digits > 0;
    if text.get(len) == Some(&b'.') {
        let fraction_digits = digits(len + 1);
        has_digits |= fraction_digits > 0;
        is_real = true;
        len += 1 + fraction_digits;
    }
    if !has_digits {
        len = 0;
        is_real = false;
    } else if matches!(text.get(len), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(text.get(len + 1), Some(b'+' | b'-')));
        let exponent_digits = digits(len + 1 + sign);
        if exponent_digits > 0 {
            is_real = true;
            len += 1 + sign + exponent_digits;
        }
    }
    NumberPrefix {
        number: str::from_utf8(&text[..len]).unwrap_or_default(),
        is_real,
        is_whole_text: has_digits && without_space(&text[len..]).is_empty(),
    }
}

impl NumberPrefix<'_> {
    /// Returns the number, or the integer 0 if there is none.
    fn value(&self) -> Value {
        if self.number.is_empty() {
            return Value::Integer(0);
        }
        match self.number.parse() {
            Ok(number) if !self.is_real => Value::Integer(number),
            _ => Value::Real(self.real()),
        }
    }

    fn real(&self) -> f64 {
        self.number.parse().unwrap_or(0.0)
    }
}

/// Reads `Inf` in any case. It is not a number for a column, but calculations accept it.
fn infinity(text: &[u8]) -> Option<f64> {
    let text = without_space(text);
    let (sign, word) = match text.first() {
        Some(b'-') => (-1.0, &text[1..]),
        Some(b'+') => (1.0, &text[1..]),
        _ => (1.0, text),
    };
    word.eq_ignore_ascii_case(b"inf")
        .then_some(sign * f64::INFINITY)
}

impl Value {
    /// Returns the bytes of a text or a blob.
    fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Text(text) => Some(text.as_bytes()),
            Self::Blob(bytes) => Some(bytes),
            _ => None,
        }
    }

    /// Converts the value for a calculation. The result is an integer, a real, or NULL.
    ///
    /// A text counts as the number at its start, and as 0 if there is none.
    pub(crate) fn to_number(&self) -> Self {
        match self.bytes() {
            None => self.clone(),
            Some(bytes) => match infinity(bytes) {
                Some(infinity) => Self::Real(infinity),
                None => number_prefix(bytes).value(),
            },
        }
    }

    /// Converts the value to a real number. NULL becomes 0.
    #[expect(
        clippy::cast_precision_loss,
        reason = "a large integer becomes the nearest real number, as in SQLite"
    )]
    pub(crate) fn to_real(&self) -> f64 {
        match self {
            Self::Null => 0.0,
            Self::Integer(n) => *n as f64,
            Self::Real(x) => *x,
            Self::Text(_) | Self::Blob(_) => {
                let bytes = self.bytes().unwrap_or_default();
                infinity(bytes).unwrap_or_else(|| number_prefix(bytes).real())
            }
        }
    }

    /// Converts the value to an integer. NULL becomes 0.
    ///
    /// Reals lose their fraction. In a text, only the digits before a point count, so
    /// `'1e3'` is 1. Numbers that are too large become the largest integer.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "`as` drops the fraction and stops at the limits, which is what SQLite does"
    )]
    pub(crate) fn to_integer(&self) -> i64 {
        match self {
            Self::Null => 0,
            Self::Integer(n) => *n,
            Self::Real(x) => *x as i64,
            Self::Text(_) | Self::Blob(_) => {
                let number = number_prefix(self.bytes().unwrap_or_default()).number;
                let digits = number.trim_start_matches(['+', '-']);
                let end = digits.find(|c: char| !c.is_ascii_digit());
                let digits = &digits[..end.unwrap_or(digits.len())];
                let is_negative = number.starts_with('-');
                match digits.parse::<i64>() {
                    Ok(n) if is_negative => -n,
                    Ok(n) => n,
                    Err(_) if digits.is_empty() => 0,
                    Err(_) if is_negative => i64::MIN,
                    Err(_) => i64::MAX,
                }
            }
        }
    }

    /// Converts the value to a text, or returns `None` for NULL.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Unsupported`] for a blob that is not valid UTF-8.
    pub fn to_text(&self) -> Result<Option<Cow<'_, str>>> {
        Ok(Some(match self {
            Self::Null => return Ok(None),
            Self::Integer(n) => n.to_string().into(),
            Self::Real(x) => real_to_text(*x).into(),
            Self::Text(text) => text.into(),
            Self::Blob(bytes) => str::from_utf8(bytes)
                .map_err(|_| Error::Unsupported("a text is not valid UTF-8"))?
                .into(),
        }))
    }

    /// Returns the value as a condition: true, false, or `None` for NULL.
    pub(crate) fn truth(&self) -> Option<bool> {
        match self {
            Self::Null => None,
            Self::Integer(n) => Some(*n != 0),
            _ => Some(self.to_real() != 0.0),
        }
    }

    /// Converts the value as `CAST` does, even if something gets lost.
    pub(crate) fn cast(self, affinity: Affinity) -> Result<Self> {
        if self == Self::Null {
            return Ok(self);
        }
        Ok(match affinity {
            Affinity::Integer => Self::Integer(self.to_integer()),
            Affinity::Real => Self::Real(self.to_real()),
            Affinity::Text => match self.to_text()? {
                Some(text) => Self::Text(text.into_owned()),
                None => Self::Null,
            },
            Affinity::Blob => match self {
                Self::Blob(bytes) => Self::Blob(bytes),
                other => match other.to_text()? {
                    Some(text) => Self::Blob(text.into_owned().into_bytes()),
                    None => Self::Null,
                },
            },
            Affinity::Numeric => match (&self, self.to_number()) {
                // `'1e3'` becomes the integer 1000, but the real 1000.0 stays a real.
                (Self::Text(_) | Self::Blob(_), Self::Real(x)) if x.abs() < 2_f64.powi(51) => {
                    integer_if_exact(x)
                }
                (_, number) => number,
            },
        })
    }

    /// Converts the value as a column does, and only if nothing gets lost.
    pub(crate) fn with_affinity(self, affinity: Affinity) -> Self {
        /// `i64::MIN` as a real number.
        const SMALLEST_INTEGER: f64 = -9_223_372_036_854_775_808.0;
        match (affinity, self) {
            (Affinity::Text, Self::Integer(n)) => Self::Text(n.to_string()),
            (Affinity::Text, Self::Real(x)) => Self::Text(real_to_text(x)),
            (Affinity::Blob | Affinity::Text, value) => value,
            (Affinity::Real, value) => match value.with_numeric_text() {
                Self::Integer(n) => Self::Real(Self::Integer(n).to_real()),
                value => value,
            },
            // SQLite has this exception only for a real number, and not for a text.
            (_, Self::Real(SMALLEST_INTEGER)) => Self::Integer(i64::MIN),
            (_, value) => match value.with_numeric_text() {
                Self::Real(x) if !is_negative_zero(x) => integer_if_exact(x),
                value => value,
            },
        }
    }

    /// Turns a real number into the same integer if this saves space in the file.
    ///
    /// An integer of up to 6 bytes is shorter than a real number, which always has 8 bytes.
    /// SQLite does this for `REAL` columns, and reads the value as a real number again.
    pub(crate) fn shrink_real(self) -> Self {
        const SIX_BYTES: std::ops::Range<i64> = -(1 << 47)..1 << 47;
        match self {
            Self::Real(x) if !is_negative_zero(x) => match integer_if_exact(x) {
                Self::Integer(n) if SIX_BYTES.contains(&n) => Self::Integer(n),
                _ => Self::Real(x),
            },
            value => value,
        }
    }

    /// Converts a text that is a complete number, and leaves all other values as they are.
    pub(crate) fn with_numeric_text(self) -> Self {
        let Self::Text(text) = &self else {
            return self;
        };
        let prefix = number_prefix(text.as_bytes());
        if prefix.is_whole_text {
            prefix.value()
        } else {
            self
        }
    }
}

/// Returns the part of a type that decides about its affinity, and that messages show.
///
/// If the first word has quotes, SQLite ignores all words after it.
pub(crate) fn unquoted_type(name: &str) -> String {
    let close = match name.chars().next() {
        Some('[') => ']',
        Some(quote @ ('"' | '\'' | '`')) => quote,
        _ => return name.to_owned(),
    };
    let mut unquoted = String::new();
    let mut rest = name[1..].chars();
    while let Some(c) = rest.next() {
        // Two quotes stand for one.
        if c == close && rest.next() != Some(close) {
            break;
        }
        unquoted.push(c);
    }
    unquoted
}

/// No integer can hold the sign of -0.0.
fn is_negative_zero(x: f64) -> bool {
    x == 0.0 && x.is_sign_negative()
}

/// Returns an integer if the number has no fraction and is inside the limits of `i64`.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::float_cmp,
    reason = "the comparison finds out whether the conversion was exact"
)]
fn integer_if_exact(x: f64) -> Value {
    let n = x as i64;
    if n as f64 == x && n != i64::MIN && n != i64::MAX {
        Value::Integer(n)
    } else {
        Value::Real(x)
    }
}

/// Writes a real number with up to 17 digits, like SQLite.
///
/// 17 digits are always enough to get the same number back, but 0.1 would become
/// 0.10000000000000001. So SQLite first tries a shorter text, and keeps it if it still
/// gives the same number.
fn real_to_text(x: f64) -> String {
    if x == 0.0 {
        return "0.0".to_owned();
    }
    let sign = if x < 0.0 { "-" } else { "" };
    let x = x.abs();
    if x.is_infinite() {
        return format!("{sign}Inf");
    }
    // SQLite looks at the power of two below the number, and scales it to 18 digits. The number
    // itself can then have 19 digits. It rounds here, and later again to 17 digits.
    let exponent_of = |x| scientific(x, 18).1;
    let is_long = exponent_of(x) > exponent_of(power_of_two_below(x));
    let len: u32 = if is_long { 19 } else { 18 };
    // The number is about `digits * 10^exponent`, with one digit before the point.
    let (digits, exponent) = scientific(x, if is_long { 18 } else { 17 });
    // The first digits as an integer, and the exponent that belongs to it.
    let first = |count: u32| digits / 10_u64.pow(len - count);
    let exponent_after = |count: u32| exponent + 1 - count.cast_signed();

    let shorter = if first(16) % 100 == 99 {
        // 0.29999999999999998 may be 0.3.
        Some((first(14) + 1, exponent_after(14)))
    } else if first(16).is_multiple_of(1_000) || exponent_after(len) >= 0 {
        // 0.10000000000000001 may be 0.1.
        Some((first(13), exponent_after(13)))
    } else {
        None
    };
    let (digits, exponent) = shorter
        .filter(|(digits, exponent)| format!("{digits}e{exponent}").parse() == Ok(x))
        .unwrap_or(((first(18) + 5) / 10, exponent_after(17)));

    let digits = digits.to_string();
    // How many digits are before the point.
    let point = i32::try_from(digits.len()).unwrap_or(0) + exponent;
    let digits = digits.trim_end_matches('0');
    if !(-3..=17).contains(&point) {
        let (first, rest) = digits.split_at(1);
        let rest = if rest.is_empty() { "0" } else { rest };
        return format!("{sign}{first}.{rest}e{:+03}", point - 1);
    }
    match usize::try_from(point) {
        Ok(point) if point >= digits.len() => format!("{sign}{digits:0<point$}.0"),
        Ok(point) if point > 0 => format!("{sign}{}.{}", &digits[..point], &digits[point..]),
        _ => format!(
            "{sign}0.{}{digits}",
            "0".repeat(point.unsigned_abs() as usize)
        ),
    }
}

/// Returns the digits of a number with this many of them after the first one, and the exponent of
/// the first one. For example, 1234.5 with 2 gives 123 and 3.
fn scientific(x: f64, after_first: usize) -> (u64, i32) {
    let text = format!("{x:.after_first$e}");
    let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let digits = digits.replace('.', "").parse().unwrap_or(0);
    (digits, exponent.parse().unwrap_or(0))
}

/// Returns the largest power of two that is not above a positive number.
fn power_of_two_below(x: f64) -> f64 {
    const EXPONENT_BITS: u64 = 0x7ff << 52;
    let bits = x.to_bits();
    f64::from_bits(match bits & EXPONENT_BITS {
        // Very small numbers have no exponent. Their first bit is the power of two.
        0 => 1 << bits.checked_ilog2().unwrap_or(0),
        exponent => exponent,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_counts_as_the_number_at_its_start() {
        for (text, number, is_whole_text) in [
            ("12", Value::Integer(12), true),
            (" -7 ", Value::Integer(-7), true),
            ("12 kg", Value::Integer(12), false),
            ("1.5e2x", Value::Real(150.0), false),
            ("5.", Value::Real(5.0), true),
            (".5", Value::Real(0.5), true),
            ("1e", Value::Integer(1), false),
            ("1e+", Value::Integer(1), false),
            ("", Value::Integer(0), false),
            (".", Value::Integer(0), false),
            ("-", Value::Integer(0), false),
            ("0x10", Value::Integer(0), false),
            (
                "9223372036854775808",
                Value::Real(9.223_372_036_854_776e18),
                true,
            ),
        ] {
            let prefix = number_prefix(text.as_bytes());
            assert_eq!(
                (prefix.value(), prefix.is_whole_text),
                (number, is_whole_text),
                "{text}"
            );
        }
    }

    #[test]
    fn type_names_give_the_affinity_of_the_first_matching_rule() {
        for (name, affinity) in [
            ("INTEGER", Affinity::Integer),
            ("varchar(20)", Affinity::Text),
            ("CHARINT", Affinity::Integer),
            ("REALBLOB", Affinity::Blob),
            ("double precision", Affinity::Real),
            ("DECIMAL(10, 2)", Affinity::Numeric),
            // SQLite finds the letters INT in this word.
            ("FLOATING POINT", Affinity::Integer),
        ] {
            assert_eq!(Affinity::of_type(name), affinity, "{name}");
        }
    }
}
