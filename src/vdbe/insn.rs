//! The instructions of the machine.

use std::rc::Rc;

use super::aggregate::Aggregate;
use super::function::Function;
use super::operator::{Arithmetic, Comparison};
use super::pattern::PatternKind;
use crate::Value;
use crate::format::page::PageNo;
use crate::sorter::SortColumn;
use crate::value::{Affinity, Collation, KeyOrder, StrictType};

/// The number of a register. A register holds one value.
pub type Reg = usize;

/// The number of a cursor. A cursor stands on a row of a table, of a list, or of a sorter, or on an
/// index entry.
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
    /// The same for a table that the program changes. It is an error if the file cannot change.
    OpenWrite { cursor: CursorId, root: PageNo },
    /// Opens a cursor for an index. It reads and writes, but only after `OpenWrite` for the table.
    OpenIndex {
        cursor: CursorId,
        root: PageNo,
        order: Rc<KeyOrder>,
    },
    /// Opens a cursor for an empty list of rows in memory.
    OpenList { cursor: CursorId },
    /// Adds the values of `count` registers to the end of a list.
    Append {
        cursor: CursorId,
        start: Reg,
        count: usize,
    },
    /// Sorts a list of rowids.
    SortRowids { cursor: CursorId },
    /// Opens a cursor for a sorter without rows. The first `Rewind` sorts all rows.
    OpenSorter {
        cursor: CursorId,
        order: Rc<[SortColumn]>,
        /// The registers of `LIMIT` and `OFFSET`, if the sorter can drop all rows after them.
        limit: Option<Reg>,
        offset: Option<Reg>,
    },
    /// Adds the values of `count` registers to a sorter. The place of the row depends on the
    /// values of `key_count` other registers.
    SorterInsert {
        cursor: CursorId,
        key: Reg,
        key_count: usize,
        start: Reg,
        count: usize,
    },
    /// Moves to the first row or entry, or jumps if there is none.
    Rewind { cursor: CursorId, if_empty: Address },
    /// Moves to the next row and jumps, or goes on if there are no more rows.
    Next { cursor: CursorId, if_more: Address },
    /// Moves to the row with this rowid, or jumps if there is none.
    SeekRowid {
        cursor: CursorId,
        rowid: Reg,
        if_missing: Address,
    },
    /// Moves to the first row whose rowid is not smaller than a value of any type.
    ///
    /// `after` also skips an equal rowid. Jumps if there is no such row.
    SeekFrom {
        cursor: CursorId,
        rowid: Reg,
        after: bool,
        if_none: Address,
    },
    /// Moves to the first entry of an index that is not before the key.
    ///
    /// `after` also skips the entries that are equal to the key. Jumps if there is no such entry.
    SeekIndex {
        cursor: CursorId,
        key: Vec<Reg>,
        after: bool,
        if_none: Address,
    },
    /// Jumps if the current entry of an index is after the key.
    ///
    /// `or_equal` also jumps if it is equal to the key.
    JumpIfPast {
        cursor: CursorId,
        key: Vec<Reg>,
        or_equal: bool,
        target: Address,
    },
    /// Moves a table cursor to the row that the current entry of an index belongs to.
    FollowIndex { index: CursorId, table: CursorId },
    /// Reads a column of the current row, or a value of the current index entry.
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
    /// Stores the value of another register.
    Copy { from: Reg, dest: Reg },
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
    /// Jumps if the value is NULL.
    JumpIfNull { reg: Reg, target: Address },
    /// Jumps if the value is not NULL.
    JumpIfNotNull { reg: Reg, target: Address },
    /// Jumps if the comparison is true. If it is NULL, `or_null` decides.
    JumpIfCompare {
        comparison: Comparison,
        or_null: bool,
        target: Address,
    },

    /// Gives the values of a row to an aggregate function.
    AggStep {
        aggregate: &'static Aggregate,
        /// The place where the function keeps what it knows.
        accumulator: usize,
        start: Reg,
        count: usize,
        collation: Collation,
        /// Gets 1 if `min` or `max` has its result from this row now, and 0 if not.
        improved: Option<Reg>,
    },
    /// Stores the result of an aggregate function, which then starts again without rows.
    AggFinal {
        aggregate: &'static Aggregate,
        accumulator: usize,
        dest: Reg,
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

    /// Finds a rowid for a new row, which is usually the largest one plus 1.
    NewRowid { cursor: CursorId, dest: Reg },
    /// Converts the values of a new row to the types that their columns prefer.
    ApplyAffinity {
        start: Reg,
        affinities: Vec<Affinity>,
    },
    /// Ends the program with an error if a column of a `STRICT` table cannot hold the value.
    CheckType {
        reg: Reg,
        strict_type: StrictType,
        /// The names of the table and the column, for the error.
        column: String,
    },
    /// Turns 5.0 into the integer 5 to save space. `RealAffinity` is the opposite.
    ShrinkReal { reg: Reg },
    /// Stores the values of `count` registers as a row. A row with the same rowid is replaced.
    Insert {
        cursor: CursorId,
        rowid: Reg,
        start: Reg,
        count: usize,
        /// False if the row is not one that the user has asked for.
        is_counted: bool,
    },
    /// Deletes the row with this rowid, if there is one.
    Delete {
        cursor: CursorId,
        rowid: Reg,
        /// False if the row only moves to another rowid, so nobody counts it twice.
        is_counted: bool,
    },
    /// Jumps if no entry of an index has this key, or if one of its values is NULL.
    ///
    /// If it does not jump, the cursor is on the entry with the same key.
    JumpIfUnique {
        cursor: CursorId,
        key: Vec<Reg>,
        target: Address,
    },
    /// Adds an entry to an index. The last register has the rowid.
    IndexInsert { cursor: CursorId, entry: Vec<Reg> },
    /// Builds an empty index from the rows of a sorter, which are its entries.
    ///
    /// The last part of their keys is the rowid.
    FillIndex {
        cursor: CursorId,
        sorter: CursorId,
        /// The error if two entries have the same values, for a `UNIQUE` index.
        conflict: Option<String>,
    },
    /// Deletes an entry from an index. It is an error if there is no such entry.
    IndexDelete { cursor: CursorId, entry: Vec<Reg> },
    /// Creates an empty tree, opens a cursor for it, and stores the number of its root page.
    CreateTree {
        cursor: CursorId,
        /// The order of an index, or `None` for a table.
        order: Option<Rc<KeyOrder>>,
        dest: Reg,
    },
    /// Frees all pages of an index.
    DropTree { root: PageNo },
    /// Counts the rows of a table or an index, as a text for the table `sqlite_stat1`.
    ///
    /// The text is `rows a b ...`. Here, `a` is the average number of entries that have the same
    /// first value, `b` counts those with the same first two values, and so on. The result is
    /// NULL if there are no rows.
    Statistics { cursor: CursorId, dest: Reg },
    /// Notes that the list of tables has changed.
    ChangeSchema,
    /// Ends the program with an error, because a row breaks a rule.
    Fail {
        message: String,
        /// Which changes the error undoes.
        undo: Undo,
    },
    /// Ends the program.
    Halt,
}

/// How much an error undoes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Undo {
    /// The rows that are already changed stay. This is `OR FAIL`.
    Nothing,
    /// The changes of this statement are gone, but not those of the transaction.
    Statement,
    /// The whole transaction is gone and ends. This is `OR ROLLBACK`.
    Transaction,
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
            | Self::JumpIfNull { target, .. }
            | Self::JumpIfNotNull { target, .. }
            | Self::JumpIfPast { target, .. }
            | Self::JumpIfUnique { target, .. }
            | Self::SeekRowid {
                if_missing: target, ..
            }
            | Self::SeekFrom {
                if_none: target, ..
            }
            | Self::SeekIndex {
                if_none: target, ..
            }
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
            Self::OpenWrite { cursor, root } => (
                "OpenWrite",
                format!("cursor {cursor} = table at page {}", root.get()),
            ),
            Self::OpenIndex { cursor, root, .. } => (
                "OpenIndex",
                format!("cursor {cursor} = index at page {}", root.get()),
            ),
            Self::OpenList { cursor } => ("OpenList", format!("cursor {cursor} = empty list")),
            Self::Append {
                cursor,
                start,
                count,
            } => (
                "Append",
                format!("cursor {cursor} += {}", registers(*start, *count)),
            ),
            Self::SortRowids { cursor } => ("SortRowids", format!("cursor {cursor}")),
            Self::OpenSorter {
                cursor,
                limit,
                offset,
                ..
            } => {
                let limit = limit.map_or(String::new(), |reg| format!(", limit r{reg}"));
                let offset = offset.map_or(String::new(), |reg| format!(", offset r{reg}"));
                let text = format!("cursor {cursor} = empty sorter{limit}{offset}");
                ("OpenSorter", text)
            }
            Self::SorterInsert {
                cursor,
                key,
                key_count,
                start,
                count,
            } => (
                "SorterInsert",
                format!(
                    "cursor {cursor} += {}, key {}",
                    registers(*start, *count),
                    registers(*key, *key_count)
                ),
            ),
            Self::Rewind { cursor, if_empty } => (
                "Rewind",
                format!("cursor {cursor} to the first row, if empty goto {if_empty}"),
            ),
            Self::Next { cursor, if_more } => (
                "Next",
                format!("cursor {cursor} to the next row, if found goto {if_more}"),
            ),
            Self::SeekRowid {
                cursor,
                rowid,
                if_missing,
            } => (
                "SeekRowid",
                format!("cursor {cursor} to rowid r{rowid}, if missing goto {if_missing}"),
            ),
            Self::SeekFrom {
                cursor,
                rowid,
                after,
                if_none,
            } => (
                "SeekFrom",
                format!(
                    "cursor {cursor} to rowid {} r{rowid}, if none goto {if_none}",
                    if *after { ">" } else { ">=" }
                ),
            ),
            Self::SeekIndex {
                cursor,
                key,
                after,
                if_none,
            } => (
                "SeekIndex",
                format!(
                    "cursor {cursor} {} {}, if none goto {if_none}",
                    if *after { "after" } else { "to" },
                    key_text(key)
                ),
            ),
            Self::JumpIfPast {
                cursor,
                key,
                or_equal,
                target,
            } => (
                "JumpIfPast",
                format!(
                    "if cursor {cursor} is {} {} goto {target}",
                    if *or_equal { "at or after" } else { "after" },
                    key_text(key)
                ),
            ),
            Self::FollowIndex { index, table } => (
                "FollowIndex",
                format!("cursor {table} to the row of cursor {index}"),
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
            Self::Copy { from, dest } => ("Copy", format!("r{dest} = r{from}")),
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
            Self::JumpIfNull { reg, target } => {
                ("JumpIfNull", format!("if r{reg} is null goto {target}"))
            }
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
            Self::AggStep {
                aggregate,
                accumulator,
                start,
                count,
                improved,
                ..
            } => {
                let args: Vec<String> = (*start..start + count).map(|r| format!("r{r}")).collect();
                let improved = improved.map_or(String::new(), |reg| format!(", r{reg} = is new"));
                let text = format!(
                    "a{accumulator} += {}({}){improved}",
                    aggregate.name,
                    args.join(", ")
                );
                ("AggStep", text)
            }
            Self::AggFinal {
                aggregate,
                accumulator,
                dest,
            } => (
                "AggFinal",
                format!("r{dest} = {} of a{accumulator}", aggregate.name),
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
            Self::ResultRow { start, count } => ("ResultRow", registers(*start, *count)),
            Self::NewRowid { cursor, dest } => (
                "NewRowid",
                format!("r{dest} = new rowid for cursor {cursor}"),
            ),
            Self::ApplyAffinity { start, affinities } => {
                let names: Vec<_> = affinities.iter().map(|a| format!("{a:?}")).collect();
                let registers = registers(*start, affinities.len());
                (
                    "ApplyAffinity",
                    format!("{registers} as {}", names.join(", ")),
                )
            }
            Self::CheckType {
                reg, strict_type, ..
            } => (
                "CheckType",
                format!("r{reg} must be {}", strict_type.name()),
            ),
            Self::ShrinkReal { reg } => {
                ("ShrinkReal", format!("r{reg} = integer(r{reg}) if equal"))
            }
            Self::Insert {
                cursor,
                rowid,
                start,
                count,
                ..
            } => (
                "Insert",
                format!(
                    "cursor {cursor} rowid r{rowid} = {}",
                    registers(*start, *count)
                ),
            ),
            Self::Delete { cursor, rowid, .. } => {
                ("Delete", format!("cursor {cursor} rowid r{rowid}"))
            }
            Self::JumpIfUnique {
                cursor,
                key,
                target,
            } => (
                "JumpIfUnique",
                format!("if cursor {cursor} has no {} goto {target}", key_text(key)),
            ),
            Self::IndexInsert { cursor, entry } => (
                "IndexInsert",
                format!("cursor {cursor} += {}", key_text(entry)),
            ),
            Self::FillIndex { cursor, sorter, .. } => (
                "FillIndex",
                format!("cursor {cursor} = all rows of cursor {sorter}"),
            ),
            Self::IndexDelete { cursor, entry } => (
                "IndexDelete",
                format!("cursor {cursor} -= {}", key_text(entry)),
            ),
            Self::CreateTree { cursor, dest, .. } => (
                "CreateTree",
                format!("cursor {cursor} = new tree, r{dest} = its page"),
            ),
            Self::DropTree { root } => ("DropTree", format!("index at page {}", root.get())),
            Self::Statistics { cursor, dest } => {
                ("Statistics", format!("r{dest} = counts of cursor {cursor}"))
            }
            Self::ChangeSchema => ("ChangeSchema", String::new()),
            Self::Fail { message, .. } => ("Fail", message.clone()),
            Self::Halt => ("Halt", String::new()),
        }
    }
}

fn key_text(key: &[Reg]) -> String {
    let registers: Vec<String> = key.iter().map(|reg| format!("r{reg}")).collect();
    format!("({})", registers.join(", "))
}

fn registers(start: Reg, count: usize) -> String {
    match count {
        0 => "nothing".to_owned(),
        1 => format!("r{start}"),
        _ => format!("r{start} to r{}", start + count - 1),
    }
}
