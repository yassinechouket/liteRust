//! Functions that make one value from many rows.

use std::ops::RangeInclusive;

use super::MAX_LENGTH;
use super::operator::too_big;
use crate::value::Collation;
use crate::{Error, Result, Value};

/// A function that gets the values of many rows and returns one value.
#[derive(Debug, PartialEq, Eq)]
pub struct Aggregate {
    /// The name in lower case.
    pub name: &'static str,
    /// How many arguments it takes for each row.
    pub arg_count: RangeInclusive<usize>,
    kind: Kind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Average,
    Concat,
    Count,
    Max,
    Min,
    Sum,
    Total,
}

/// All aggregate functions, in the order of their names.
static AGGREGATES: [Aggregate; 8] = [
    aggregate("avg", 1..=1, Kind::Average),
    aggregate("count", 0..=1, Kind::Count),
    aggregate("group_concat", 1..=2, Kind::Concat),
    aggregate("max", 1..=1, Kind::Max),
    aggregate("min", 1..=1, Kind::Min),
    aggregate("string_agg", 2..=2, Kind::Concat),
    aggregate("sum", 1..=1, Kind::Sum),
    aggregate("total", 1..=1, Kind::Total),
];

const fn aggregate(name: &'static str, arg_count: RangeInclusive<usize>, kind: Kind) -> Aggregate {
    Aggregate {
        name,
        arg_count,
        kind,
    }
}

/// What an aggregate function knows about the rows that it has seen.
#[derive(Debug, Default)]
pub(super) enum Accumulator {
    /// No row had a value yet.
    #[default]
    Empty,
    Count(i64),
    Sum(Sum),
    /// The smallest or the largest value.
    Best(Value),
    Text(String),
}

impl Aggregate {
    /// Finds a function by its name in lower case.
    pub(crate) fn find(name: &str) -> Option<&'static Self> {
        AGGREGATES.iter().find(|function| function.name == name)
    }

    /// Returns true for `min` and `max`, whose result comes from one of the rows.
    pub(crate) fn is_from_one_row(&self) -> bool {
        matches!(self.kind, Kind::Min | Kind::Max)
    }

    /// Adds the values of one row.
    ///
    /// Returns true if `min` or `max` now has its result from this row. As long as all values
    /// are NULL, this is always the last row.
    pub(super) fn step(
        &self,
        state: &mut Accumulator,
        args: &[Value],
        collation: Collation,
    ) -> Result<bool> {
        // `count(*)` has no argument, and also counts rows with NULL.
        if args.first() == Some(&Value::Null) {
            return Ok(matches!(state, Accumulator::Empty));
        }
        match self.kind {
            Kind::Count => match state {
                Accumulator::Count(count) => *count += 1,
                _ => *state = Accumulator::Count(1),
            },
            Kind::Sum | Kind::Total | Kind::Average => {
                if matches!(state, Accumulator::Empty) {
                    *state = Accumulator::Sum(Sum::default());
                }
                if let Accumulator::Sum(sum) = state {
                    sum.add(&args[0]);
                }
            }
            Kind::Min | Kind::Max => {
                if let Accumulator::Best(best) = state {
                    let order = args[0].compare(best, collation);
                    // The first one of several equal values wins.
                    let is_better = match self.kind {
                        Kind::Min => order.is_lt(),
                        _ => order.is_gt(),
                    };
                    if is_better {
                        best.assign((&args[0]).into());
                    }
                    return Ok(is_better);
                }
                *state = Accumulator::Best(args[0].clone());
                return Ok(true);
            }
            Kind::Concat => {
                let text = args[0].to_text()?.unwrap_or_default();
                if let Accumulator::Text(all) = state {
                    let separator = match args.get(1) {
                        Some(separator) => separator.to_text()?.unwrap_or_default(),
                        None => ",".into(),
                    };
                    if all.len() + separator.len() + text.len() > MAX_LENGTH {
                        return Err(too_big());
                    }
                    all.push_str(&separator);
                    all.push_str(&text);
                } else {
                    *state = Accumulator::Text(text.into_owned());
                }
            }
        }
        Ok(false)
    }

    /// Returns the result for all rows.
    pub(super) fn finish(&self, state: Accumulator) -> Result<Value> {
        Ok(match state {
            Accumulator::Empty => match self.kind {
                Kind::Count => Value::Integer(0),
                Kind::Total => Value::Real(0.0),
                _ => Value::Null,
            },
            Accumulator::Count(count) => Value::Integer(count),
            Accumulator::Best(value) => value,
            Accumulator::Text(text) => Value::Text(text),
            Accumulator::Sum(sum) => match self.kind {
                Kind::Sum => sum.exact()?,
                Kind::Total => real(sum.real()),
                _ => real(sum.real() / Value::Integer(sum.count).to_real()),
            },
        })
    }
}

/// SQL has no NaN, which is the sum of infinity and minus infinity.
fn real(x: f64) -> Value {
    if x.is_nan() {
        Value::Null
    } else {
        Value::Real(x)
    }
}

/// A sum of numbers.
///
/// It is an exact integer until there is a real number, or until it no longer fits.
#[derive(Debug, Default)]
pub(super) struct Sum {
    count: i64,
    integer: i64,
    /// The sum as a real number, which then replaces the integer.
    real: Option<RealSum>,
    /// There were only integers, but their sum is too large.
    is_overflow: bool,
}

impl Sum {
    fn add(&mut self, value: &Value) {
        self.count += 1;
        // The text '12' counts as an integer, and 'abc' as 0.0.
        let number = match value {
            Value::Text(_) => &value.clone().with_numeric_text(),
            value => value,
        };
        let integer = match number {
            Value::Integer(n) => Some(*n),
            _ => None,
        };
        if self.real.is_none() {
            if let Some(sum) = integer.and_then(|n| self.integer.checked_add(n)) {
                self.integer = sum;
                return;
            }
            self.is_overflow = integer.is_some();
        }
        let sum = self.real.get_or_insert_with(|| {
            let (sum, error) = split(self.integer);
            RealSum { sum, error }
        });
        if let Some(n) = integer {
            let (large, small) = split(n);
            sum.add(large);
            sum.add(small);
        } else {
            self.is_overflow = false;
            sum.add(number.to_real());
        }
    }

    /// Returns the result of `sum()`, which is an integer if all values were integers.
    fn exact(&self) -> Result<Value> {
        match &self.real {
            None => Ok(Value::Integer(self.integer)),
            Some(_) if self.is_overflow => Err(Error::Invalid("integer overflow".to_owned())),
            Some(sum) => Ok(real(sum.result())),
        }
    }

    fn real(&self) -> f64 {
        match &self.real {
            None => Value::Integer(self.integer).to_real(),
            Some(sum) => sum.result(),
        }
    }
}

/// A sum of real numbers that also collects its rounding errors.
///
/// `1e100 + 1.0` is `1e100`, because a real has only 53 bits for its digits. A normal sum loses
/// the 1.0 for ever. This one keeps it in `error`, so `1e100 + 1.0 - 1e100` is 1.0. This is the
/// algorithm of Kahan, Babuška, and Neumaier, which SQLite uses too.
#[derive(Debug)]
struct RealSum {
    sum: f64,
    error: f64,
}

impl RealSum {
    fn add(&mut self, x: f64) {
        let sum = self.sum + x;
        // The smaller number is the one that loses digits. What is left of it is the error.
        self.error += if self.sum.abs() > x.abs() {
            (self.sum - sum) + x
        } else {
            (x - sum) + self.sum
        };
        self.sum = sum;
    }

    fn result(&self) -> f64 {
        // After an infinity, there is no error to correct.
        if self.error.is_finite() {
            self.sum + self.error
        } else {
            self.sum
        }
    }
}

/// Splits an integer into two reals. A large one has too many digits for a single real.
fn split(n: i64) -> (f64, f64) {
    const LARGE: u64 = 1 << 52;
    let small = if n.unsigned_abs() < LARGE {
        0
    } else {
        n % 16384
    };
    let real = |n| Value::Integer(n).to_real();
    (real(n - small), real(small))
}
