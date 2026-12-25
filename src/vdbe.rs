//! The machine that runs a compiled query.
//!
//! It is called the virtual database engine in SQLite, and VDBE for short. It has registers for
//! values, cursors for tables, and one loop that runs one instruction after the other. It does
//! not know SQL.

mod function;
mod insn;
mod operator;
mod pattern;

pub use function::Function;
pub use insn::{Address, Insn, Reg};
pub use operator::{Arithmetic, CompareOp, Comparison};
pub use pattern::PatternKind;

use crate::btree::TableCursor;
use crate::format::record;
use crate::pager::Pager;
use crate::value::Affinity;
use crate::{Error, Result, Value};

/// The longest text or blob in bytes, as in SQLite.
const MAX_LENGTH: usize = 1_000_000_000;

/// A compiled statement.
#[derive(Debug, Clone)]
pub struct Program {
    /// The instructions. The first one has the address 0.
    pub code: Vec<Insn>,
    /// The names of the columns in the result.
    pub columns: Vec<String>,
    /// How many registers the program needs.
    pub register_count: usize,
}

impl Program {
    /// Returns a program that prints this one, with one row for each instruction.
    ///
    /// So the machine needs no special case for `EXPLAIN`.
    #[must_use]
    pub fn explain(&self) -> Self {
        let mut code = Vec::new();
        for (address, insn) in self.code.iter().enumerate() {
            let address = i64::try_from(address).unwrap_or(i64::MAX);
            let (opcode, operands) = insn.describe();
            let row = [
                Value::Integer(address),
                Value::Text(opcode.to_owned()),
                Value::Text(operands),
            ];
            let count = row.len();
            for (dest, value) in row.into_iter().enumerate() {
                code.push(Insn::Load { value, dest });
            }
            code.push(Insn::ResultRow { start: 0, count });
        }
        code.push(Insn::Halt);
        Self {
            code,
            columns: ["addr", "opcode", "operands"].map(str::to_owned).to_vec(),
            register_count: 3,
        }
    }
}

/// The rows of a running statement.
///
/// The machine only works when somebody asks for the next row. It then runs until the next
/// `ResultRow` and pauses there. A large table never has to fit into memory.
#[derive(Debug)]
pub struct Rows<'db> {
    pager: &'db Pager,
    program: Program,
    /// The address of the next instruction. After the end, no instruction has it.
    next: Address,
    registers: Vec<Value>,
    cursors: Vec<Cursor<'db>>,
}

/// A place in a table, with the values of its row.
#[derive(Debug)]
struct Cursor<'db> {
    tree: TableCursor<'db>,
    /// The decoded row. We decode it when a program reads its first column.
    row: Option<Vec<Value>>,
}

impl Cursor<'_> {
    fn column(&mut self, column: usize, default: &Value) -> Result<Value> {
        if self.row.is_none() {
            let record = self
                .tree
                .record()?
                .ok_or(Error::Corrupt("a cursor is not on a row"))?;
            self.row = Some(record::decode(&record)?);
        }
        let value = self.row.as_ref().and_then(|row| row.get(column));
        Ok(value.unwrap_or(default).clone())
    }
}

impl Iterator for Rows<'_> {
    type Item = Result<Vec<Value>>;

    fn next(&mut self) -> Option<Self::Item> {
        let row = self.run();
        if row.is_err() {
            self.next = self.program.code.len();
        }
        row.transpose()
    }
}

impl<'db> Rows<'db> {
    pub(crate) fn new(pager: &'db Pager, program: Program) -> Self {
        Self {
            pager,
            next: 0,
            registers: vec![Value::Null; program.register_count],
            cursors: Vec::new(),
            program,
        }
    }

    /// Returns the names of the columns.
    pub fn columns(&self) -> &[String] {
        &self.program.columns
    }

    /// Runs until the next row, or until the end.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm for each instruction is easier to read than a function for each"
    )]
    fn run(&mut self) -> Result<Option<Vec<Value>>> {
        let registers = &mut self.registers;
        while let Some(insn) = self.program.code.get(self.next) {
            self.next += 1;
            // An instruction that jumps gives the new address here.
            let mut jump = None;
            match insn {
                Insn::OpenRead { cursor, root } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    self.cursors.push(Cursor {
                        tree: TableCursor::new(self.pager, *root),
                        row: None,
                    });
                }
                Insn::Rewind { cursor, if_empty } => {
                    let cursor = &mut self.cursors[*cursor];
                    cursor.row = None;
                    if !cursor.tree.first()? {
                        jump = Some(*if_empty);
                    }
                }
                Insn::Next { cursor, if_more } => {
                    let cursor = &mut self.cursors[*cursor];
                    cursor.row = None;
                    if cursor.tree.advance()? {
                        jump = Some(*if_more);
                    }
                }
                Insn::Column {
                    cursor,
                    column,
                    default,
                    dest,
                } => registers[*dest] = self.cursors[*cursor].column(*column, default)?,
                Insn::Rowid { cursor, dest } => {
                    let rowid = self.cursors[*cursor].tree.rowid();
                    registers[*dest] = rowid.map_or(Value::Null, Value::Integer);
                }
                Insn::RealAffinity { reg } => {
                    if let Value::Integer(_) = registers[*reg] {
                        registers[*reg] = Value::Real(registers[*reg].to_real());
                    }
                }

                Insn::Load { value, dest } => registers[*dest] = value.clone(),
                Insn::Arithmetic {
                    op,
                    left,
                    right,
                    dest,
                } => registers[*dest] = op.apply(&registers[*left], &registers[*right])?,
                Insn::BitNot { from, dest } => {
                    registers[*dest] = match &registers[*from] {
                        Value::Null => Value::Null,
                        value => Value::Integer(!value.to_integer()),
                    };
                }
                Insn::Cast { reg, affinity } => {
                    let value = std::mem::replace(&mut registers[*reg], Value::Null);
                    registers[*reg] = value.cast(*affinity)?;
                }
                Insn::Like {
                    kind,
                    value,
                    pattern,
                    escape,
                    dest,
                } => {
                    let escape = escape.map(|escape| &registers[escape]);
                    registers[*dest] =
                        like(*kind, &registers[*value], &registers[*pattern], escape)?;
                }
                Insn::Call {
                    function,
                    collation,
                    start,
                    count,
                    dest,
                } => {
                    let args = &registers[*start..start + count];
                    registers[*dest] = function.call(args, *collation)?;
                }

                Insn::Compare { comparison, dest } => {
                    registers[*dest] = truth_value(comparison.test(registers));
                }
                Insn::Not { from, dest } => {
                    registers[*dest] = truth_value(registers[*from].truth().map(|truth| !truth));
                }
                Insn::And { left, right, dest } => {
                    let (left, right) = (registers[*left].truth(), registers[*right].truth());
                    registers[*dest] = truth_value(operator::and(left, right));
                }
                Insn::Or { left, right, dest } => {
                    let (left, right) = (registers[*left].truth(), registers[*right].truth());
                    registers[*dest] = truth_value(operator::or(left, right));
                }
                Insn::IsTruth { from, truth, dest } => {
                    let is_truth = registers[*from].truth() == Some(*truth);
                    registers[*dest] = truth_value(Some(is_truth));
                }

                Insn::Goto { target } => jump = Some(*target),
                Insn::JumpIf {
                    reg,
                    truth,
                    or_null,
                    target,
                } => {
                    let found = registers[*reg].truth();
                    if found.map_or(*or_null, |found| found == *truth) {
                        jump = Some(*target);
                    }
                }
                Insn::JumpIfNotNull { reg, target } => {
                    if registers[*reg] != Value::Null {
                        jump = Some(*target);
                    }
                }
                Insn::JumpIfCompare {
                    comparison,
                    or_null,
                    target,
                } => {
                    if comparison.test(registers).unwrap_or(*or_null) {
                        jump = Some(*target);
                    }
                }

                Insn::MustBeInt { reg } => {
                    let value = registers[*reg].clone().with_affinity(Affinity::Numeric);
                    if !matches!(value, Value::Integer(_)) {
                        return Err(Error::Invalid("datatype mismatch".to_owned()));
                    }
                    registers[*reg] = value;
                }
                Insn::SkipRow { counter, target } => {
                    let count = registers[*counter].to_integer();
                    if count > 0 {
                        registers[*counter] = Value::Integer(count - 1);
                        jump = Some(*target);
                    }
                }
                Insn::CountRow { counter, if_done } => {
                    let count = registers[*counter].to_integer().saturating_sub(1);
                    registers[*counter] = Value::Integer(count);
                    if count == 0 {
                        jump = Some(*if_done);
                    }
                }
                Insn::ResultRow { start, count } => {
                    return Ok(Some(registers[*start..start + count].to_vec()));
                }
                Insn::Halt => break,
            }
            if let Some(address) = jump {
                self.next = address;
            }
        }
        self.next = self.program.code.len();
        Ok(None)
    }
}

/// SQL has no type for true and false. It uses 1, 0, and NULL.
fn truth_value(truth: Option<bool>) -> Value {
    truth.map_or(Value::Null, |truth| Value::Integer(i64::from(truth)))
}

fn like(
    kind: PatternKind,
    value: &Value,
    pattern: &Value,
    escape: Option<&Value>,
) -> Result<Value> {
    // The pattern and the escape character must be right even if another operand is NULL.
    let pattern = pattern.to_text()?;
    pattern::check_length(pattern.as_deref().unwrap_or_default())?;
    let escape = match escape.map(Value::to_text).transpose()? {
        None => None,
        Some(Some(escape)) => Some(pattern::escape_char(&escape)?),
        Some(None) => return Ok(Value::Null),
    };
    let found = match (value.to_text()?, pattern) {
        (Some(text), Some(pattern)) => Some(pattern::matches(kind, &text, &pattern, escape)),
        _ => None,
    };
    Ok(truth_value(found))
}
