//! `LIKE` and `GLOB`.

use crate::{Error, Result};

/// Which characters are special in a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatternKind {
    /// `%` and `_`. Upper and lower case are the same, but only for A to Z.
    Like,
    /// `*`, `?`, and `[...]`.
    Glob,
}

impl PatternKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Like => "Like",
            Self::Glob => "Glob",
        }
    }
}

/// The longest pattern in bytes, as in SQLite.
const MAX_PATTERN_LEN: usize = 50_000;

/// One part of a pattern.
#[derive(Debug, PartialEq)]
enum Part {
    /// Any number of characters.
    Many,
    /// One character.
    One,
    /// This character.
    Char(char),
    /// One of these ranges, or none of them if `inverted` is true.
    Set {
        ranges: Vec<(char, char)>,
        inverted: bool,
    },
    /// Nothing can match, because the pattern ends too early.
    Never,
}

/// Returns an error if the pattern is too long.
pub(super) fn check_length(pattern: &str) -> Result<()> {
    if pattern.len() > MAX_PATTERN_LEN {
        let message = "LIKE or GLOB pattern too complex";
        return Err(Error::Invalid(message.to_owned()));
    }
    Ok(())
}

/// Reads the text after `ESCAPE`, which must be one character.
pub(super) fn escape_char(text: &str) -> Result<char> {
    let mut chars = until_nul(text).chars();
    let (Some(escape), None) = (chars.next(), chars.next()) else {
        let message = "ESCAPE expression must be a single character";
        return Err(Error::Invalid(message.to_owned()));
    };
    Ok(escape)
}

/// Returns true if the whole text matches the pattern.
pub(super) fn matches(kind: PatternKind, text: &str, pattern: &str, escape: Option<char>) -> bool {
    let parts = match kind {
        PatternKind::Like => like_parts(until_nul(pattern), escape),
        PatternKind::Glob => glob_parts(until_nul(pattern)),
    };
    parts_match(kind, until_nul(text), &parts)
}

/// SQLite is written in C, where a zero byte ends a text.
pub(super) fn until_nul(text: &str) -> &str {
    text.split('\0').next().unwrap_or_default()
}

fn like_parts(pattern: &str, escape: Option<char>) -> Vec<Part> {
    let mut chars = pattern.chars();
    let mut parts = Vec::new();
    while let Some(c) = chars.next() {
        parts.push(match c {
            c if Some(c) == escape => chars.next().map_or(Part::Never, Part::Char),
            '%' => Part::Many,
            '_' => Part::One,
            c => Part::Char(c),
        });
    }
    parts
}

fn glob_parts(pattern: &str) -> Vec<Part> {
    let mut rest = pattern;
    let mut parts = Vec::new();
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        parts.push(match c {
            '*' => Part::Many,
            '?' => Part::One,
            '[' => {
                let (set, after) = set(rest);
                rest = after;
                set
            }
            c => Part::Char(c),
        });
    }
    parts
}

/// Reads a set such as `a-z]`, and returns the rest of the pattern.
fn set(pattern: &str) -> (Part, &str) {
    let (inverted, mut rest) = match pattern.strip_prefix('^') {
        Some(rest) => (true, rest),
        None => (false, pattern),
    };
    let mut ranges = Vec::new();
    // A `]` in the first place is a normal character.
    if let Some(after) = rest.strip_prefix(']') {
        ranges.push((']', ']'));
        rest = after;
    }
    // The start of a possible range.
    let mut previous = None;
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        let next = rest.chars().next();
        match (c, previous, next) {
            (']', ..) => return (Part::Set { ranges, inverted }, rest),
            ('-', Some(low), Some(high)) if high != ']' => {
                rest = &rest[high.len_utf8()..];
                ranges.push((low, high));
                previous = None;
            }
            _ => {
                ranges.push((c, c));
                previous = Some(c);
            }
        }
    }
    (Part::Never, rest)
}

/// Compares from left to right, and remembers only the last `Many`.
///
/// If a later part does not fit, the last `Many` takes one more character. The ones before it
/// never need to change: they already found the earliest possible place. So the time is at most
/// the length of the text times the length of the pattern.
fn parts_match(kind: PatternKind, text: &str, parts: &[Part]) -> bool {
    let mut rest = text.chars();
    let mut at = 0;
    let mut retry = None;
    loop {
        if parts.get(at) == Some(&Part::Many) {
            at += 1;
            retry = Some((at, rest.clone()));
            continue;
        }
        let mut after = rest.clone();
        match (parts.get(at), after.next()) {
            (None, None) => return true,
            (Some(part), Some(c)) if part.matches(kind, c) => {
                at += 1;
                rest = after;
            }
            _ => {
                let Some((after_many, start)) = &mut retry else {
                    return false;
                };
                if start.next().is_none() {
                    return false;
                }
                at = *after_many;
                rest = start.clone();
            }
        }
    }
}

impl Part {
    fn matches(&self, kind: PatternKind, c: char) -> bool {
        match self {
            Self::Many | Self::One => true,
            Self::Char(expected) => match kind {
                PatternKind::Like => c.eq_ignore_ascii_case(expected),
                PatternKind::Glob => c == *expected,
            },
            Self::Set { ranges, inverted } => {
                let found = ranges.iter().any(|(low, high)| (*low..=*high).contains(&c));
                found != *inverted
            }
            Self::Never => false,
        }
    }
}
