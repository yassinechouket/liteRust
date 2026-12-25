//! The functions that a query can call.

use std::cmp::Ordering;
use std::fmt::Write as _;
use std::ops::RangeInclusive;

use super::MAX_LENGTH;
use super::operator::too_big;
use super::pattern::until_nul;
use crate::value::Collation;
use crate::{Error, Result, Value};

/// A function that gets values and returns a value.
#[derive(Debug)]
pub struct Function {
    /// The name in lower case.
    pub name: &'static str,
    /// How many arguments it takes.
    pub arg_count: RangeInclusive<usize>,
    code: Code,
}

/// What a function does. The collation is the rule for functions that compare texts.
type Code = fn(&[Value], Collation) -> Result<Value>;

const ANY: usize = usize::MAX;

/// All functions, in the order of their names.
///
/// `coalesce`, `ifnull`, and `iif` are not here. They skip some of their arguments, so the
/// compiler makes jumps for them.
static FUNCTIONS: [Function; 16] = [
    function("abs", 1..=1, |args, _| abs(&args[0])),
    function("hex", 1..=1, |args, _| hex(&args[0])),
    function("instr", 2..=2, |args, _| instr(&args[0], &args[1])),
    function("length", 1..=1, |args, _| length(&args[0])),
    function("lower", 1..=1, |args, _| {
        with_text(&args[0], |text| Value::Text(text.to_ascii_lowercase()))
    }),
    function("ltrim", 1..=2, |args, _| trim(args, true, false)),
    function("max", 2..=ANY, |args, collation| {
        Ok(best(args, collation, Ordering::is_lt))
    }),
    function("min", 2..=ANY, |args, collation| {
        Ok(best(args, collation, Ordering::is_ge))
    }),
    function("nullif", 2..=2, |args, collation| {
        Ok(if args[0].compare(&args[1], collation).is_eq() {
            Value::Null
        } else {
            args[0].clone()
        })
    }),
    function("replace", 3..=3, |args, _| replace(args)),
    function("rtrim", 1..=2, |args, _| trim(args, false, true)),
    function("substr", 2..=3, |args, _| substr(args)),
    function("substring", 2..=3, |args, _| substr(args)),
    function("trim", 1..=2, |args, _| trim(args, true, true)),
    function("typeof", 1..=1, |args, _| {
        Ok(Value::Text(type_name(&args[0]).to_owned()))
    }),
    function("upper", 1..=1, |args, _| {
        with_text(&args[0], |text| Value::Text(text.to_ascii_uppercase()))
    }),
];

const fn function(name: &'static str, arg_count: RangeInclusive<usize>, code: Code) -> Function {
    Function {
        name,
        arg_count,
        code,
    }
}

impl Function {
    /// Finds a function by its name in lower case.
    pub(crate) fn find(name: &str) -> Option<&'static Self> {
        FUNCTIONS.iter().find(|function| function.name == name)
    }

    pub(super) fn call(&self, args: &[Value], collation: Collation) -> Result<Value> {
        (self.code)(args, collation)
    }
}

/// Calls `code` with the value as a text. NULL stays NULL.
fn with_text(value: &Value, code: impl FnOnce(&str) -> Value) -> Result<Value> {
    Ok(value.to_text()?.map_or(Value::Null, |text| code(&text)))
}

/// Converts a length or a position in memory. Both are far below the limit of `i64`.
fn integer(count: usize) -> Value {
    Value::Integer(i64::try_from(count).unwrap_or(i64::MAX))
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Integer(_) => "integer",
        Value::Real(_) => "real",
        Value::Text(_) => "text",
        Value::Blob(_) => "blob",
    }
}

fn abs(value: &Value) -> Result<Value> {
    Ok(match value {
        Value::Null => Value::Null,
        Value::Integer(n) => Value::Integer(
            n.checked_abs()
                .ok_or_else(|| Error::Invalid("integer overflow".to_owned()))?,
        ),
        other => Value::Real(other.to_real().abs()),
    })
}

fn hex(value: &Value) -> Result<Value> {
    let text;
    let bytes = match value {
        Value::Blob(bytes) => bytes.as_slice(),
        other => {
            text = other.to_text()?.unwrap_or_default();
            text.as_bytes()
        }
    };
    if bytes.len() > MAX_LENGTH / 2 {
        return Err(too_big());
    }
    let mut digits = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        // Writing to a `String` cannot fail.
        let _ = write!(digits, "{byte:02X}");
    }
    Ok(Value::Text(digits))
}

/// Returns the first place of `needle`. Texts count characters, and blobs count bytes.
fn instr(haystack: &Value, needle: &Value) -> Result<Value> {
    if let (Value::Blob(haystack), Value::Blob(needle)) = (haystack, needle) {
        let found = if needle.is_empty() {
            Some(0)
        } else {
            haystack
                .windows(needle.len())
                .position(|part| part == needle)
        };
        return Ok(integer(found.map_or(0, |bytes| bytes + 1)));
    }
    let (Some(haystack), Some(needle)) = (haystack.to_text()?, needle.to_text()?) else {
        return Ok(Value::Null);
    };
    let found = haystack.find(&*needle);
    Ok(integer(
        found.map_or(0, |bytes| haystack[..bytes].chars().count() + 1),
    ))
}

fn length(value: &Value) -> Result<Value> {
    match value {
        Value::Blob(bytes) => Ok(integer(bytes.len())),
        other => with_text(other, |text| integer(until_nul(text).chars().count())),
    }
}

/// Returns the best argument, or NULL if one of them is NULL.
fn best(args: &[Value], collation: Collation, is_better: fn(Ordering) -> bool) -> Value {
    if args.contains(&Value::Null) {
        return Value::Null;
    }
    let best = args.iter().reduce(|best, value| {
        if is_better(best.compare(value, collation)) {
            value
        } else {
            best
        }
    });
    best.cloned().unwrap_or(Value::Null)
}

fn replace(args: &[Value]) -> Result<Value> {
    let (Some(text), Some(from)) = (args[0].to_text()?, args[1].to_text()?) else {
        return Ok(Value::Null);
    };
    // SQLite looks at the third argument only after this, so it can even be NULL.
    if until_nul(&from).is_empty() {
        return Ok(Value::Text(text.into_owned()));
    }
    let Some(to) = args[2].to_text()? else {
        return Ok(Value::Null);
    };
    // `replace(x, 'a', x)` in itself again and again would fill the memory.
    let count = text.matches(&*from).count();
    let len = (text.len() - count * from.len()).saturating_add(count.saturating_mul(to.len()));
    if len > MAX_LENGTH {
        return Err(too_big());
    }
    Ok(Value::Text(text.replace(&*from, &to)))
}

/// Removes characters from the ends. Without a second argument, these are spaces.
fn trim(args: &[Value], at_start: bool, at_end: bool) -> Result<Value> {
    let Some(text) = args[0].to_text()? else {
        return Ok(Value::Null);
    };
    let unwanted = match args.get(1).map(Value::to_text).transpose()? {
        None => " ".into(),
        Some(Some(unwanted)) => unwanted,
        Some(None) => return Ok(Value::Null),
    };
    let is_unwanted = |c| until_nul(&unwanted).contains(c);
    let mut text = &*text;
    if at_start {
        text = text.trim_start_matches(is_unwanted);
    }
    if at_end {
        text = text.trim_end_matches(is_unwanted);
    }
    Ok(Value::Text(text.to_owned()))
}

/// Returns a part of a text or a blob. The first character has the number 1.
///
/// A negative start counts from the end. A negative length takes the characters before it.
fn substr(args: &[Value]) -> Result<Value> {
    if args.contains(&Value::Null) {
        return Ok(Value::Null);
    }
    let start = args[1].to_integer();
    let count = args.get(2).map(Value::to_integer);
    Ok(match &args[0] {
        Value::Blob(bytes) => {
            let (skip, take) = part(start, count, bytes.len());
            Value::Blob(bytes.iter().skip(skip).take(take).copied().collect())
        }
        other => {
            let text = other.to_text()?.unwrap_or_default();
            let text = until_nul(&text);
            let (skip, take) = part(start, count, text.chars().count());
            Value::Text(text.chars().skip(skip).take(take).collect())
        }
    })
}

/// Returns how many items to skip and how many to take.
///
/// The items have the numbers 1 to `len`. We cut the wanted numbers at both ends. The numbers
/// have 128 bits, because `start + count` can be too large for 64.
fn part(start: i64, count: Option<i64>, len: usize) -> (usize, usize) {
    let len = i128::try_from(len).unwrap_or(i128::MAX);
    let start = i128::from(start);
    let first = if start < 0 { len + 1 + start } else { start };
    let (first, end) = match count.map(i128::from) {
        None => (first, len + 1),
        Some(count) if count < 0 => (first + count, first),
        Some(count) => (first, first + count),
    };
    let first = first.clamp(1, len + 1);
    let end = end.clamp(first, len + 1);
    let size = |n: i128| usize::try_from(n).unwrap_or(0);
    (size(first - 1), size(end - first))
}
