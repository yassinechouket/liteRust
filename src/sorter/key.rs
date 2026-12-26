//! Keys that can be compared as bytes.
//!
//! SQL has many rules for the order of two rows: numbers come before texts, `NOCASE` ignores
//! the case, and `DESC` turns the order around. A sort compares each row about 17 times if there
//! are 100,000 of them. So we apply the rules only once, when we encode the key. Then the order
//! of the encoded keys, byte by byte, is the order of the rows.
//!
//! ```text
//! NULL    00                                         NULLS LAST: ff
//! 1       01  bf f0 00 00 00 00 00 00  00 00         the number as a real, and the rest
//! 'ab'    02  61 62  00 00                           the text, and its end
//! x'ab'   03  ab     00 00
//! ```
//!
//! Three rules make this work:
//!
//! - The first byte is the type, because all numbers come before all texts.
//! - No key is the start of another one. Otherwise, the next column of a short text would be
//!   compared with the end of a long text.
//! - For `DESC`, every bit of the column is changed. The largest key is then the smallest.

use super::SortColumn;
use crate::Value;
use crate::value::Collation;

const NULL_FIRST: u8 = 0;
const NUMBER: u8 = 1;
const TEXT: u8 = 2;
const BLOB: u8 = 3;
const NULL_LAST: u8 = 0xff;

/// The end of a text. A zero byte inside of it is encoded in another way.
const END: [u8; 2] = [0, 0];
const ZERO_BYTE: [u8; 2] = [0, 0xff];

/// The length of an encoded number.
pub(crate) const NUMBER_LEN: usize = 11;

/// Adds the encoded key to `out`.
pub(super) fn encode(values: &[Value], order: &[SortColumn], out: &mut Vec<u8>) {
    debug_assert_eq!(values.len(), order.len());
    for (value, column) in values.iter().zip(order) {
        let start = out.len();
        match value {
            Value::Null => {
                let nulls_first = column.nulls_first;
                out.push(if nulls_first { NULL_FIRST } else { NULL_LAST });
                continue; // DESC does not count here
            }
            Value::Integer(n) => {
                let (real, rest) = split_integer(*n);
                encode_number(real, rest, out);
            }
            Value::Real(x) => encode_number(*x, 0, out),
            Value::Text(text) => {
                out.push(TEXT);
                encode_text(text, column.key.collation, out);
            }
            Value::Blob(bytes) => {
                out.push(BLOB);
                encode_bytes(bytes, out);
            }
        }
        if column.key.descending {
            for byte in &mut out[start..] {
                *byte = !*byte;
            }
        }
    }
}

/// Splits an integer into the largest real that is not larger, and the rest.
///
/// A real has only 53 bits for its digits, so many large integers have the same real. The rest
/// makes them different again.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "every real near an i64 fits into an i128, and the rest is at most 1023"
)]
fn split_integer(n: i64) -> (f64, u16) {
    let mut real = n as f64;
    if real as i128 > i128::from(n) {
        real = real.next_down();
    }
    let rest = i128::from(n) - real as i128;
    (real, u16::try_from(rest).expect("neighbours are close"))
}

fn encode_number(real: f64, rest: u16, out: &mut Vec<u8>) {
    // -0.0 is equal to 0.0, and this makes it 0.0.
    let bits = (real + 0.0).to_bits();
    // The bits of positive reals are already in order. The sign is the first bit, so negative
    // reals must get a smaller one. Their order is the other way around, so all bits change.
    let sign = 1 << 63;
    let ordered = if bits & sign == 0 { bits | sign } else { !bits };
    out.push(NUMBER);
    out.extend_from_slice(&ordered.to_be_bytes());
    out.extend_from_slice(&rest.to_be_bytes());
}

fn encode_text(text: &str, collation: Collation, out: &mut Vec<u8>) {
    match collation {
        Collation::Binary => encode_bytes(text.as_bytes(), out),
        Collation::RTrim => encode_bytes(text.trim_end_matches(' ').as_bytes(), out),
        Collation::NoCase => {
            // After a zero byte, only the length of the text counts.
            let start = text.split('\0').next().unwrap_or_default();
            out.extend(start.bytes().map(|byte| byte.to_ascii_lowercase()));
            if start.len() == text.len() {
                out.extend_from_slice(&END);
            } else {
                out.extend_from_slice(&ZERO_BYTE);
                out.extend_from_slice(&(text.len() as u64).to_be_bytes());
            }
        }
    }
}

fn encode_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    for (i, part) in bytes.split(|&byte| byte == 0).enumerate() {
        if i > 0 {
            out.extend_from_slice(&ZERO_BYTE);
        }
        out.extend_from_slice(part);
    }
    out.extend_from_slice(&END);
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::*;
    use crate::value::KeyColumn;

    /// Values that are close to each other, or have something special.
    fn values() -> Vec<Value> {
        let integers = [
            0,
            1,
            -1,
            255,
            256,
            -256,
            (1 << 53) - 1,
            1 << 53,
            (1 << 53) + 1,
            (1 << 53) + 2,
            -(1 << 53) - 1,
            i64::MAX - 1024,
            i64::MAX - 1,
            i64::MAX,
            i64::MIN,
            i64::MIN + 1,
        ];
        let reals = [
            0.0,
            -0.0,
            0.5,
            -0.5,
            1.0,
            1.5,
            -1.0,
            255.5,
            9_007_199_254_740_992.0,
            9_007_199_254_740_994.0,
            9_223_372_036_854_775_808.0,
            -9_223_372_036_854_775_808.0,
            9_223_372_036_854_774_784.0,
            1e300,
            -1e300,
            f64::MIN_POSITIVE,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ];
        let texts = [
            "", " ", "  ", "a", "A", "a ", "A  ", "a b", "ab", "AB", "aB ", "b", "é", "É", "\0",
            "a\0", "A\0", "a\0b", "a\0c", "a\0bc", "ab\0", "a\0 ", "a\u{1}", "a\u{7f}", "[", "_",
        ];
        let blobs: [&[u8]; 9] = [
            b"", b"\0", b"\0\0", b"a", b"a\0", b"a\0b", b"a\x01", b"\xff", b"\xff\0",
        ];
        let mut values = vec![Value::Null];
        values.extend(integers.map(Value::Integer));
        values.extend(reals.map(Value::Real));
        values.extend(texts.map(|text| Value::Text(text.to_owned())));
        values.extend(blobs.map(|bytes| Value::Blob(bytes.to_vec())));
        values
    }

    fn columns() -> Vec<SortColumn> {
        let mut columns = Vec::new();
        for collation in [Collation::Binary, Collation::NoCase, Collation::RTrim] {
            for descending in [false, true] {
                for nulls_first in [false, true] {
                    let key = KeyColumn {
                        collation,
                        descending,
                    };
                    columns.push(SortColumn { key, nulls_first });
                }
            }
        }
        columns
    }

    /// The order without encoded keys.
    fn compare(left: &Value, right: &Value, column: SortColumn) -> Ordering {
        let null_order = if column.nulls_first {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        match (left, right) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => null_order,
            (_, Value::Null) => null_order.reverse(),
            _ => {
                let order = left.compare(right, column.key.collation);
                if column.key.descending {
                    order.reverse()
                } else {
                    order
                }
            }
        }
    }

    fn encoded(values: &[&Value], order: &[SortColumn]) -> Vec<u8> {
        let values: Vec<Value> = values.iter().map(|&value| value.clone()).collect();
        let mut key = Vec::new();
        encode(&values, order, &mut key);
        key
    }

    #[test]
    fn the_order_of_the_bytes_is_the_order_of_the_values() {
        let values = values();
        for column in columns() {
            let keys: Vec<Vec<u8>> = values.iter().map(|v| encoded(&[v], &[column])).collect();
            for (left, left_key) in values.iter().zip(&keys) {
                for (right, right_key) in values.iter().zip(&keys) {
                    assert_eq!(
                        left_key.cmp(right_key),
                        compare(left, right, column),
                        "{left} and {right} with {column:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_first_different_column_decides() {
        let values = values();
        let columns = columns();
        // Enough pairs of rows, but not all of them.
        for i in 0..200_000_usize {
            let pick = |step: usize| &values[i / step * 31 % values.len()];
            let order = [columns[i % columns.len()], columns[i / 5 % columns.len()]];
            let (left, right) = ([pick(1), pick(7)], [pick(3), pick(11)]);
            let expected = compare(left[0], right[0], order[0])
                .then_with(|| compare(left[1], right[1], order[1]));
            assert_eq!(
                encoded(&left, &order).cmp(&encoded(&right, &order)),
                expected,
                "{left:?} and {right:?} with {order:?}"
            );
        }
    }

    #[test]
    fn numbers_have_a_fixed_length() {
        for value in values() {
            if matches!(value, Value::Integer(_) | Value::Real(_)) {
                assert_eq!(encoded(&[&value], &columns()[..1]).len(), NUMBER_LEN);
            }
        }
    }
}
