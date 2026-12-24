//! Variable-length integers, which use 1 to 9 bytes for a `u64`.
//!
//! Each of the first 8 bytes holds 7 bits of the value, most significant first.
//! Its top bit says whether another byte follows. A 9th byte holds 8 bits.

/// The longest varint: 8 bytes of 7 bits and 1 byte of 8 bits make 64 bits.
pub const MAX_LEN: usize = 9;

const MORE: u8 = 0x80;
const PAYLOAD: u64 = 0x7f;

/// Reads the varint at the start of `bytes`.
///
/// Returns the value and the number of bytes it used, or `None` if `bytes`
/// ends before the varint does.
pub fn read(bytes: &[u8]) -> Option<(u64, usize)> {
    let mut value = 0;
    for (i, &byte) in bytes.iter().enumerate() {
        if i == MAX_LEN - 1 {
            return Some((value << 8 | u64::from(byte), MAX_LEN));
        }
        value = value << 7 | (u64::from(byte) & PAYLOAD);
        if byte & MORE == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

/// Returns the number of bytes that [`write()`] uses for `value`.
pub fn len(value: u64) -> usize {
    match u64::BITS - value.leading_zeros() {
        0 => 1,
        bits @ 1..=56 => bits.div_ceil(7) as usize,
        _ => MAX_LEN,
    }
}

/// Appends `value` to `out` in the shortest form.
pub fn write(value: u64, out: &mut Vec<u8>) {
    let len = len(value);
    let mut buf = [0; MAX_LEN];
    let mut rest = value;

    // Fill from the last byte to the first, because the last byte holds the low bits.
    for i in (0..len).rev() {
        if i == MAX_LEN - 1 {
            buf[i] = (rest & 0xff) as u8;
            rest >>= 8;
        } else {
            let more = if i == len - 1 { 0 } else { MORE };
            buf[i] = (rest & PAYLOAD) as u8 | more;
            rest >>= 7;
        }
    }
    out.extend_from_slice(&buf[..len]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write(value, &mut out);
        out
    }

    #[test]
    fn known_encodings() {
        let cases: [(u64, &[u8]); 9] = [
            (0, &[0x00]),
            (127, &[0x7f]),
            (128, &[0x81, 0x00]),
            (300, &[0x82, 0x2c]),
            (16_383, &[0xff, 0x7f]),
            (16_384, &[0x81, 0x80, 0x00]),
            // 56 bits are the most that fit in 8 bytes.
            (
                (1 << 56) - 1,
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f],
            ),
            (
                1 << 56,
                &[0x80, 0xc0, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00],
            ),
            (u64::MAX, &[0xff; 9]),
        ];
        for (value, bytes) in cases {
            assert_eq!(written(value), bytes, "write {value}");
            assert_eq!(read(bytes), Some((value, bytes.len())), "read {value}");
        }
    }

    #[test]
    fn round_trips_around_every_power_of_two() {
        for bit in 0..64 {
            let power = 1u64 << bit;
            for value in [power - 1, power, power + 1] {
                let bytes = written(value);
                assert_eq!(read(&bytes), Some((value, bytes.len())), "value {value}");
                assert_eq!(len(value), bytes.len(), "value {value}");
            }
        }
    }

    #[test]
    fn needs_all_of_its_bytes_and_ignores_the_rest() {
        let mut bytes = written(u64::MAX);
        for cut in 0..bytes.len() {
            assert_eq!(read(&bytes[..cut]), None, "cut to {cut} bytes");
        }
        bytes.push(0x55);
        assert_eq!(read(&bytes), Some((u64::MAX, MAX_LEN)));
    }
}
