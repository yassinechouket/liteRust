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
pub use insn::{Address, CursorId, Insn, Reg, Undo};
pub use operator::{Arithmetic, CompareOp, Comparison};
pub use pattern::PatternKind;

use std::hash::{BuildHasher, Hasher, RandomState};
use std::mem;

use crate::btree::{self, Position};
use crate::format::page::PageNo;
use crate::format::record;
use crate::pager::{Pager, Snapshot};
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
    /// Returns true if the program can change the database.
    pub(crate) fn is_change(&self) -> bool {
        let mut code = self.code.iter();
        code.any(|insn| matches!(insn, Insn::OpenWrite { .. }))
    }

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

/// The rows of a running query.
///
/// The machine only works when somebody asks for the next row. It then runs until the next
/// `ResultRow` and pauses there. A large table never has to fit into memory.
#[derive(Debug)]
pub struct Rows<'db> {
    /// All rows come from this state, even if another connection changes the table.
    snapshot: Snapshot<'db>,
    machine: Machine,
}

impl<'db> Rows<'db> {
    /// Starts a program that does not change the database.
    pub(crate) fn new(snapshot: Snapshot<'db>, program: Program) -> Self {
        Self {
            snapshot,
            machine: Machine::new(program),
        }
    }

    /// Returns the names of the columns.
    pub fn columns(&self) -> &[String] {
        &self.machine.program.columns
    }
}

impl Iterator for Rows<'_> {
    type Item = Result<Vec<Value>>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut access = Access::Read(self.snapshot.pager());
        self.machine.run(&mut access).transpose()
    }
}

/// Runs a program to its end. Returns the number of changed rows.
///
/// Outside of a transaction, this also saves the changes. After an error, the database is as it
/// was before the statement, except for `OR FAIL` and `OR ROLLBACK`.
pub(crate) fn execute(program: Program, pager: &mut Pager) -> Result<u64> {
    let is_alone = !pager.in_transaction();
    if !is_alone {
        pager.begin_statement();
    }
    let mut machine = Machine::new(program);
    let result = loop {
        match machine.run(&mut Access::Write(pager)) {
            Ok(Some(_)) => {} // nobody wants the rows
            Ok(None) => break Ok(machine.changed_rows),
            Err(error) => break Err(error),
        }
    };
    if result.is_err() {
        match machine.undo {
            Undo::Nothing => {}
            Undo::Statement => pager.undo(),
            Undo::Transaction => pager.rollback(),
        }
    }
    pager.end_statement();
    if is_alone {
        pager.commit().inspect_err(|_| pager.rollback())?;
    }
    result
}

/// What the machine may do with the database.
///
/// The machine borrows the pager only while it runs. So the compiler accepts many queries at the
/// same time, but no query next to a change.
#[derive(Debug)]
enum Access<'a> {
    Read(&'a Pager),
    Write(&'a mut Pager),
}

impl Access<'_> {
    fn pager(&self) -> &Pager {
        match self {
            Self::Read(pager) => pager,
            Self::Write(pager) => pager,
        }
    }

    fn pager_mut(&mut self) -> &mut Pager {
        match self {
            Self::Read(_) => panic!("a program with changes needs `execute`"),
            Self::Write(pager) => pager,
        }
    }
}

/// The state of a running program.
#[derive(Debug)]
struct Machine {
    program: Program,
    /// The address of the next instruction. After the end, no instruction has it.
    next: Address,
    registers: Vec<Value>,
    cursors: Vec<Cursor>,
    changed_rows: u64,
    /// What an error undoes.
    undo: Undo,
}

/// A place in a table or in a list of rows.
#[derive(Debug)]
enum Cursor {
    Table {
        position: Position,
        /// The decoded row. We decode it when a program reads its first column.
        row: Option<Vec<Value>>,
    },
    List {
        rows: Vec<Vec<Value>>,
        current: usize,
    },
}

impl Cursor {
    fn table(root: PageNo) -> Self {
        Self::Table {
            position: Position::new(root),
            row: None,
        }
    }

    /// Returns the place in the table, and forgets the row there because the place will change.
    fn position(&mut self) -> &mut Position {
        match self {
            Self::Table { position, row } => {
                *row = None;
                position
            }
            Self::List { .. } => panic!("this instruction needs a table"),
        }
    }

    /// Moves to the first row. Returns false if there is none.
    fn first(&mut self, pager: &Pager) -> Result<bool> {
        match self {
            Self::Table { .. } => self.position().first(pager),
            Self::List { rows, current } => {
                *current = 0;
                Ok(!rows.is_empty())
            }
        }
    }

    /// Moves to the next row. Returns false if there is none.
    fn advance(&mut self, pager: &Pager) -> Result<bool> {
        match self {
            Self::Table { .. } => self.position().advance(pager),
            Self::List { rows, current } => {
                *current += 1;
                Ok(*current < rows.len())
            }
        }
    }

    fn column(&mut self, pager: &Pager, column: usize, default: &Value) -> Result<Value> {
        let row = match self {
            Self::List { rows, current } => &rows[*current],
            Self::Table { row: Some(row), .. } => row,
            Self::Table { position, row } => {
                let record = position
                    .record(pager)?
                    .ok_or(Error::Corrupt("a cursor is not on a row"))?;
                row.insert(record::decode(&record)?)
            }
        };
        Ok(row.get(column).unwrap_or(default).clone())
    }
}

impl Machine {
    fn new(program: Program) -> Self {
        Self {
            next: 0,
            registers: vec![Value::Null; program.register_count],
            cursors: Vec::new(),
            changed_rows: 0,
            undo: Undo::Statement,
            program,
        }
    }

    /// Runs until the next row, or until the end. After an error, the program is at its end.
    fn run(&mut self, access: &mut Access<'_>) -> Result<Option<Vec<Value>>> {
        let result = self.run_to_row(access);
        if !matches!(result, Ok(Some(_))) {
            self.next = self.program.code.len();
        }
        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm for each instruction is easier to read than a function for each"
    )]
    fn run_to_row(&mut self, access: &mut Access<'_>) -> Result<Option<Vec<Value>>> {
        let registers = &mut self.registers;
        while let Some(insn) = self.program.code.get(self.next) {
            self.next += 1;
            // An instruction that jumps gives the new address here.
            let mut jump = None;
            match insn {
                Insn::OpenRead { cursor, root } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    self.cursors.push(Cursor::table(*root));
                }
                Insn::OpenWrite { cursor, root } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    access.pager_mut().begin_write()?;
                    self.cursors.push(Cursor::table(*root));
                }
                Insn::OpenList { cursor } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    self.cursors.push(Cursor::List {
                        rows: Vec::new(),
                        current: 0,
                    });
                }
                Insn::Append {
                    cursor,
                    start,
                    count,
                } => match &mut self.cursors[*cursor] {
                    Cursor::List { rows, .. } => {
                        rows.push(registers[*start..start + count].to_vec());
                    }
                    Cursor::Table { .. } => panic!("this instruction needs a list"),
                },
                Insn::Rewind { cursor, if_empty } => {
                    if !self.cursors[*cursor].first(access.pager())? {
                        jump = Some(*if_empty);
                    }
                }
                Insn::Next { cursor, if_more } => {
                    if self.cursors[*cursor].advance(access.pager())? {
                        jump = Some(*if_more);
                    }
                }
                Insn::SeekRowid {
                    cursor,
                    rowid,
                    if_missing,
                } => {
                    let rowid = registers[*rowid].to_integer();
                    if !self.cursors[*cursor]
                        .position()
                        .seek(access.pager(), rowid)?
                    {
                        jump = Some(*if_missing);
                    }
                }
                Insn::Column {
                    cursor,
                    column,
                    default,
                    dest,
                } => {
                    let cursor = &mut self.cursors[*cursor];
                    registers[*dest] = cursor.column(access.pager(), *column, default)?;
                }
                Insn::Rowid { cursor, dest } => {
                    let rowid = match &self.cursors[*cursor] {
                        Cursor::Table { position, .. } => position.rowid(),
                        Cursor::List { .. } => None,
                    };
                    registers[*dest] = rowid.map_or(Value::Null, Value::Integer);
                }
                Insn::RealAffinity { reg } => {
                    if let Value::Integer(_) = registers[*reg] {
                        registers[*reg] = Value::Real(registers[*reg].to_real());
                    }
                }

                Insn::Load { value, dest } => registers[*dest] = value.clone(),
                Insn::Copy { from, dest } => registers[*dest] = registers[*from].clone(),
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
                    let value = mem::replace(&mut registers[*reg], Value::Null);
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
                    let value = match registers[*reg].clone().with_affinity(Affinity::Numeric) {
                        // Only this instruction accepts -0.0, and not the text '-0.0'.
                        Value::Real(0.0) if matches!(registers[*reg], Value::Real(_)) => {
                            Value::Integer(0)
                        }
                        value => value,
                    };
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

                Insn::NewRowid { cursor, dest } => {
                    let position = self.cursors[*cursor].position();
                    registers[*dest] = Value::Integer(new_rowid(position, access.pager())?);
                }
                Insn::ApplyAffinity { start, affinities } => {
                    for (reg, affinity) in registers[*start..].iter_mut().zip(affinities) {
                        *reg = mem::replace(reg, Value::Null).with_affinity(*affinity);
                    }
                }
                Insn::CheckType {
                    reg,
                    strict_type,
                    column,
                } => {
                    let value = &registers[*reg];
                    if !strict_type.accepts(value) {
                        let value_type = match value {
                            Value::Integer(_) => "INT".to_owned(),
                            _ => value.type_name().to_ascii_uppercase(),
                        };
                        return Err(Error::Constraint(format!(
                            "cannot store {value_type} value in {} column {column}",
                            strict_type.name(),
                        )));
                    }
                }
                Insn::ShrinkReal { reg } => {
                    registers[*reg] = mem::replace(&mut registers[*reg], Value::Null).shrink_real();
                }
                Insn::Insert {
                    cursor,
                    rowid,
                    start,
                    count,
                } => {
                    let rowid = registers[*rowid].to_integer();
                    let record = record::encode(&registers[*start..start + count]);
                    let root = leave_tables(&mut self.cursors, *cursor);
                    btree::insert(access.pager_mut(), root, rowid, &record)?;
                    // Page 1 has the list of tables, which are not rows of the user.
                    self.changed_rows += u64::from(root != PageNo::FIRST);
                }
                Insn::Delete {
                    cursor,
                    rowid,
                    is_counted,
                } => {
                    let rowid = registers[*rowid].to_integer();
                    let root = leave_tables(&mut self.cursors, *cursor);
                    let found = btree::delete(access.pager_mut(), root, rowid)?;
                    self.changed_rows += u64::from(found && *is_counted);
                }
                Insn::CreateTree { dest } => {
                    let root = btree::create(access.pager_mut())?;
                    registers[*dest] = Value::Integer(root.get().into());
                }
                Insn::ChangeSchema => access.pager_mut().mark_schema_changed()?,
                Insn::Fail { message, undo } => {
                    self.undo = *undo;
                    return Err(Error::Constraint(message.clone()));
                }
                Insn::Halt => break,
            }
            if let Some(address) = jump {
                self.next = address;
            }
        }
        Ok(None)
    }
}

/// Moves all cursors away from their rows, because a change can move the rows to other pages.
///
/// Returns the root page of the table that will change.
fn leave_tables(cursors: &mut [Cursor], changed: CursorId) -> PageNo {
    for cursor in cursors.iter_mut() {
        if let Cursor::Table { .. } = cursor {
            cursor.position().reset();
        }
    }
    cursors[changed].position().root()
}

/// Finds a rowid that no row has.
fn new_rowid(position: &mut Position, pager: &Pager) -> Result<i64> {
    const ATTEMPTS: usize = 100;
    let largest = if position.last(pager)? {
        position.rowid()
    } else {
        None
    };
    let Some(largest) = largest else {
        return Ok(1);
    };
    if let Some(next) = largest.checked_add(1) {
        return Ok(next);
    }
    // The largest possible rowid is in use, so SQLite looks for a gap at random places.
    for _ in 0..ATTEMPTS {
        // The standard library has no random numbers, but it chooses random keys for its hashes.
        let random = RandomState::new().build_hasher().finish();
        let rowid = (random >> 2).cast_signed() + 1;
        if !position.seek(pager, rowid)? {
            return Ok(rowid);
        }
    }
    Err(Error::Invalid("database or disk is full".to_owned()))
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
