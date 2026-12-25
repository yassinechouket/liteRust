//! The instructions of the machine.

use super::function::Function;
use super::operator::{Arithmetic, Comparison};
use super::pattern::PatternKind;
use crate::Value;
use crate::format::page::PageNo;
use crate::value::{Affinity, Collation};

/// The number of a register. A register holds one value.
pub type Reg = usize;

/// The number of a cursor. A cursor stands on one row of a table.
pub type CursorId = usize;

/// The place of an instruction in the program.
///
/// While the compiler runs, it is the number of a label, because the place is not known yet.
pub type Address = usize;

/// One instruction.
///
/// SQLite has the same idea with five fields for every instruction, `P1` to `P5`. Here,
/// each instruction has its own fields with names.
#[derive(Debug, Clone)]
pub enum Insn {
    /// Opens a cursor for the table whose tree starts at `root`.
    OpenRead { cursor: CursorId, root: PageNo },
    /// Moves to the first row, or jumps if the table has no rows.
    Rewind { cursor: CursorId, if_empty: Address },
    /// Moves to the next row and jumps, or goes on if there are no more rows.
    Next { cursor: CursorId, if_more: Address },
    /// Reads a column of the current row.
    Column {
        cursor: CursorId,
        column: usize,
        /// The value for rows that are older than the column.
        default: Value,
        dest: Reg,
    },
    /// Reads the key of the current row.
    Rowid { cursor: CursorId, dest: Reg },
    /// Makes an integer real. A `REAL` column stores 5.0 as the integer 5 to save space.
    RealAffinity { reg: Reg },

    /// Stores a fixed value.
    Load { value: Value, dest: Reg },
    /// Calculates, for example `dest = left + right`.
    Arithmetic {
        op: Arithmetic,
        left: Reg,
        right: Reg,
        dest: Reg,
    },
    /// Changes every bit of an integer.
    BitNot { from: Reg, dest: Reg },
    /// Converts a value to a type.
    Cast { reg: Reg, affinity: Affinity },
    /// Tests a text with a pattern.
    Like {
        kind: PatternKind,
        value: Reg,
        pattern: Reg,
        escape: Option<Reg>,
        dest: Reg,
    },
    /// Calls a function with the values of `count` registers.
    Call {
        function: &'static Function,
        collation: Collation,
        start: Reg,
        count: usize,
        dest: Reg,
    },

    /// Stores 1, 0, or NULL.
    Compare { comparison: Comparison, dest: Reg },
    /// `NOT`, where NULL stays NULL.
    Not { from: Reg, dest: Reg },
    /// `AND` with three values.
    And { left: Reg, right: Reg, dest: Reg },
    /// `OR` with three values.
    Or { left: Reg, right: Reg, dest: Reg },
    /// `IS TRUE` or `IS FALSE`, which are never NULL.
    IsTruth { from: Reg, truth: bool, dest: Reg },

    /// Always jumps.
    Goto { target: Address },
    /// Jumps if the value is equal to `truth`. If the value is NULL, `or_null` decides.
    JumpIf {
        reg: Reg,
        truth: bool,
        or_null: bool,
        target: Address,
    },
    /// Jumps if the value is not NULL.
    JumpIfNotNull { reg: Reg, target: Address },
    /// Jumps if the comparison is true. If it is NULL, `or_null` decides.
    JumpIfCompare {
        comparison: Comparison,
        or_null: bool,
        target: Address,
    },

    /// Stops with an error if the value is not an integer.
    MustBeInt { reg: Reg },
    /// If the number is positive, subtracts 1 and jumps. This is `OFFSET`.
    SkipRow { counter: Reg, target: Address },
    /// Subtracts 1, and jumps if the number is now 0. This is `LIMIT`.
    ///
    /// A negative number never becomes 0, so it means that there is no limit.
    CountRow { counter: Reg, if_done: Address },
    /// Pauses the machine and hands out the values of `count` registers as one row.
    ResultRow { start: Reg, count: usize },
    /// Ends the program.
    Halt,
}

impl Insn {
    /// Returns the address that this instruction can jump to.
    pub(crate) fn target_mut(&mut self) -> Option<&mut Address> {
        match self {
            Self::Rewind {
                if_empty: target, ..
            }
            | Self::Next {
                if_more: target, ..
            }
            | Self::CountRow {
                if_done: target, ..
            }
            | Self::Goto { target }
            | Self::JumpIf { target, .. }
            | Self::JumpIfNotNull { target, .. }
            | Self::JumpIfCompare { target, .. }
            | Self::SkipRow { target, .. } => Some(target),
            _ => None,
        }
    }

    /// Returns the name of the instruction, and what it does with its operands.
    #[expect(
        clippy::too_many_lines,
        reason = "one arm for each instruction is easier to read than a function for each"
    )]
    pub(super) fn describe(&self) -> (&'static str, String) {
        let or_null = |or_null: &bool| if *or_null { " or null" } else { "" };
        match self {
            Self::OpenRead { cursor, root } => (
                "OpenRead",
                format!("cursor {cursor} = table at page {}", root.get()),
            ),
            Self::Rewind { cursor, if_empty } => (
                "Rewind",
                format!("cursor {cursor} to the first row, if empty goto {if_empty}"),
            ),
            Self::Next { cursor, if_more } => (
                "Next",
                format!("cursor {cursor} to the next row, if found goto {if_more}"),
            ),
            Self::Column {
                cursor,
                column,
                dest,
                ..
            } => (
                "Column",
                format!("r{dest} = cursor {cursor} column {column}"),
            ),
            Self::Rowid { cursor, dest } => ("Rowid", format!("r{dest} = cursor {cursor} rowid")),
            Self::RealAffinity { reg } => ("RealAffinity", format!("r{reg} = real(r{reg})")),
            Self::Load { value, dest } => ("Load", format!("r{dest} = {value}")),
            Self::Arithmetic {
                op,
                left,
                right,
                dest,
            } => (
                op.name(),
                format!("r{dest} = r{left} {} r{right}", op.symbol()),
            ),
            Self::BitNot { from, dest } => ("BitNot", format!("r{dest} = ~r{from}")),
            Self::Cast { reg, affinity } => ("Cast", format!("r{reg} = r{reg} as {affinity:?}")),
            Self::Like {
                kind,
                value,
                pattern,
                escape,
                dest,
            } => {
                let escape = escape.map_or(String::new(), |reg| format!(" escape r{reg}"));
                let text = format!("r{dest} = r{value} matches r{pattern}{escape}");
                (kind.name(), text)
            }
            Self::Call {
                function,
                start,
                count,
                dest,
                ..
            } => {
                let args: Vec<String> = (*start..start + count).map(|r| format!("r{r}")).collect();
                let text = format!("r{dest} = {}({})", function.name, args.join(", "));
                ("Call", text)
            }
            Self::Compare { comparison, dest } => ("Compare", format!("r{dest} = {comparison}")),
            Self::Not { from, dest } => ("Not", format!("r{dest} = not r{from}")),
            Self::And { left, right, dest } => ("And", format!("r{dest} = r{left} and r{right}")),
            Self::Or { left, right, dest } => ("Or", format!("r{dest} = r{left} or r{right}")),
            Self::IsTruth { from, truth, dest } => {
                ("IsTruth", format!("r{dest} = r{from} is {truth}"))
            }
            Self::Goto { target } => ("Goto", format!("goto {target}")),
            Self::JumpIf {
                reg,
                truth,
                or_null: null,
                target,
            } => (
                "JumpIf",
                format!("if r{reg} is {truth}{} goto {target}", or_null(null)),
            ),
            Self::JumpIfNotNull { reg, target } => (
                "JumpIfNotNull",
                format!("if r{reg} is not null goto {target}"),
            ),
            Self::JumpIfCompare {
                comparison,
                or_null: null,
                target,
            } => (
                "JumpIfCompare",
                format!("if {comparison}{} goto {target}", or_null(null)),
            ),
            Self::MustBeInt { reg } => ("MustBeInt", format!("r{reg}")),
            Self::SkipRow { counter, target } => (
                "SkipRow",
                format!("if r{counter} > 0 then r{counter} -= 1, goto {target}"),
            ),
            Self::CountRow { counter, if_done } => (
                "CountRow",
                format!("r{counter} -= 1, if r{counter} = 0 goto {if_done}"),
            ),
            Self::ResultRow { start, count } => {
                let last = start + count - 1;
                let text = if *count == 1 {
                    format!("r{start}")
                } else {
                    format!("r{start} to r{last}")
                };
                ("ResultRow", text)
            }
            Self::Halt => ("Halt", String::new()),
        }
    }
}
