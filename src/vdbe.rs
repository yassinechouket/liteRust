//! The machine that runs a compiled query.
//!
//! It is called the virtual database engine in SQLite, and VDBE for short. It has registers for
//! values, cursors for tables, and one loop that runs one instruction after the other. It does
//! not know SQL.

mod aggregate;
mod current;
mod function;
mod insn;
mod operator;
mod pattern;

pub use aggregate::Aggregate;
pub use function::Function;
pub use insn::{Address, CursorId, Insn, Reg, Undo};
pub use operator::{Arithmetic, CompareOp, Comparison};
pub use pattern::PatternKind;

use std::cmp::Ordering;
use std::iter;
use std::mem;
use std::rc::Rc;
use std::task::{Poll, ready};

use crate::btree::{self, Position};
use crate::format::cell::Payload;
use crate::format::page::PageNo;
use crate::format::record;
use crate::mvcc::{EntryPosition, Merged, Transaction, View};
use crate::pager::{Pager, Snapshot};
use crate::sorter::{NUMBER_LEN, Sorter};
use crate::value::{Affinity, KeyOrder, ValueRef};
use crate::{Error, Result, Value};
use aggregate::Accumulator;
use current::CurrentRecord;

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
    /// How many aggregate functions the program calculates at the same time.
    pub accumulator_count: usize,
    /// How the program finds its rows, with one text for each table that it reads.
    pub plan: Vec<String>,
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
        Self::printer(code, &["addr", "opcode", "operands"])
    }

    /// Returns a program that prints the plan of this one, for `EXPLAIN QUERY PLAN`.
    ///
    /// SQLite has the same columns. It uses the numbers to show which part belongs to which.
    #[must_use]
    pub fn explain_plan(&self) -> Self {
        let mut code = Vec::new();
        for (id, detail) in (1..).zip(&self.plan) {
            let row: [Value; 4] = [
                Value::Integer(id),
                Value::Integer(0),
                Value::Integer(0),
                Value::Text(detail.clone()),
            ];
            let count = row.len();
            for (dest, value) in row.into_iter().enumerate() {
                code.push(Insn::Load { value, dest });
            }
            code.push(Insn::ResultRow { start: 0, count });
        }
        Self::printer(code, &["id", "parent", "notused", "detail"])
    }

    fn printer(mut code: Vec<Insn>, columns: &[&str]) -> Self {
        code.push(Insn::Halt);
        Self {
            code,
            columns: columns.iter().map(|&name| name.to_owned()).collect(),
            register_count: columns.len(),
            accumulator_count: 0,
            plan: Vec::new(),
        }
    }
}

/// The rows of a running query.
///
/// The machine only works when somebody asks for the next row. It then runs until the next
/// `ResultRow` and pauses there. A large table never has to fit into memory.
///
/// The iterator waits for the disk when a page is missing. [`poll_next`](Self::poll_next) does
/// not, so one thread can run many queries in turns.
#[derive(Debug)]
pub struct Rows<'db> {
    /// All rows come from this state, even if another connection changes the table.
    snapshot: Snapshot<'db>,
    reader: Reader<'db>,
    machine: Machine,
}

/// The transaction of a version store that a query belongs to.
#[derive(Debug)]
pub(crate) enum Reader<'db> {
    /// The pages have everything. There is no store, or the transaction does not use it.
    None,
    /// The query is part of a longer transaction.
    Shared(&'db Transaction),
    /// The transaction ends with the last query that uses it.
    Owned(Rc<Transaction>),
}

impl Reader<'_> {
    fn transaction(&self) -> Option<&Transaction> {
        match self {
            Self::None => None,
            Self::Shared(transaction) => Some(transaction),
            Self::Owned(transaction) => Some(transaction),
        }
    }
}

impl<'db> Rows<'db> {
    /// Starts a program that does not change the database.
    pub(crate) fn new(snapshot: Snapshot<'db>, reader: Reader<'db>, program: Program) -> Self {
        Self {
            snapshot,
            reader,
            machine: Machine::new(program),
        }
    }

    /// Returns the names of the columns.
    pub fn columns(&self) -> &[String] {
        &self.machine.program.columns
    }

    /// Returns the next row, or [`Poll::Pending`] if the disk must first read a page.
    ///
    /// The read goes on in the background. Work on something else, or call
    /// [`Database::wait`](crate::Database::wait), and then call this function again.
    ///
    /// Only a scan of a table gives way like this, and only without a version store. A search, a
    /// scan of an index, and a large sort still wait for the disk here.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::task::Poll;
    ///
    /// let db = literust::Database::open("people.db")?;
    /// let mut running = vec![db.query("SELECT name FROM users")?, db.query("SELECT name FROM pets")?];
    /// loop {
    ///     let mut waiting = Vec::new();
    ///     for mut rows in running {
    ///         loop {
    ///             match rows.poll_next() {
    ///                 Poll::Ready(Some(row)) => println!("{}", row?[0]),
    ///                 Poll::Ready(None) => break,
    ///                 Poll::Pending => {
    ///                     waiting.push(rows);
    ///                     break;
    ///                 }
    ///             }
    ///         }
    ///     }
    ///     if waiting.is_empty() {
    ///         break;
    ///     }
    ///     running = waiting;
    ///     db.wait();
    /// }
    /// # Ok::<(), literust::Error>(())
    /// ```
    pub fn poll_next(&mut self) -> Poll<Option<Result<Vec<Value>>>> {
        let mut access = Access::Read(View {
            pager: self.snapshot.pager(),
            transaction: self.reader.transaction(),
        });
        self.machine.run(&mut access).map(Result::transpose)
    }
}

impl Iterator for Rows<'_> {
    type Item = Result<Vec<Value>>;

    fn next(&mut self) -> Option<Self::Item> {
        let pager = self.snapshot.pager();
        pager.wait_for(|| self.poll_next())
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
    let result = machine.run_to_end(&mut Access::Pages(pager));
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

/// Runs a program whose changes go into a transaction of a version store.
///
/// After an error, the transaction is as it was before the statement, except for `OR FAIL`. For
/// `OR ROLLBACK`, the caller must end it.
pub(crate) fn execute_concurrent(
    program: Program,
    pager: &Pager,
    transaction: &mut Transaction,
) -> (Result<u64>, Undo) {
    transaction.begin_statement();
    let mut machine = Machine::new(program);
    let result = machine.run_to_end(&mut Access::Versions(pager, transaction));
    if result.is_err() && machine.undo == Undo::Statement {
        transaction.undo();
    }
    (result, machine.undo)
}

/// What the machine may do with the database.
///
/// The machine borrows the pager only while it runs. So the compiler accepts many queries at the
/// same time, but no query next to a change.
#[derive(Debug)]
enum Access<'a> {
    Read(View<'a>),
    /// Changes go into the pages, and nobody else can write.
    Pages(&'a mut Pager),
    /// Changes stay in the transaction, and others can write too.
    Versions(&'a Pager, &'a mut Transaction),
}

impl Access<'_> {
    fn view(&self) -> View<'_> {
        match self {
            Self::Read(view) => *view,
            Self::Pages(pager) => View {
                pager,
                transaction: None,
            },
            Self::Versions(pager, transaction) => View {
                pager,
                transaction: Some(transaction),
            },
        }
    }

    fn pager(&self) -> &Pager {
        self.view().pager
    }

    /// Returns the pager for a change that the version store does not know, such as a new table.
    fn pages(&mut self) -> &mut Pager {
        match self {
            Self::Pages(pager) => pager,
            _ => panic!("this program needs `execute`"),
        }
    }

    fn begin_write(&mut self) -> Result<()> {
        match self {
            Self::Versions(..) => Ok(()), // there can be many writers
            _ => self.pages().begin_write(),
        }
    }

    fn insert(&mut self, root: PageNo, rowid: i64, record: Vec<u8>) -> Result<()> {
        match self {
            Self::Versions(_, transaction) => transaction.insert(root, rowid, record),
            _ => {
                btree::insert(self.pages(), root, rowid, &record)?;
            }
        }
        Ok(())
    }

    /// Deletes a row. Returns false if the tree does not have it.
    ///
    /// Programs only delete what they have just read. So the row is there, except in a damaged
    /// file. A transaction does not search for it again.
    fn delete(&mut self, root: PageNo, rowid: i64) -> Result<bool> {
        match self {
            Self::Versions(_, transaction) => transaction.delete(root, rowid),
            _ => return btree::delete(self.pages(), root, rowid),
        }
        Ok(true)
    }

    fn insert_entry(&mut self, root: PageNo, order: &KeyOrder, entry: &[Value]) -> Result<()> {
        match self {
            Self::Versions(_, transaction) => transaction.insert_entry(root, order, entry),
            _ => btree::insert_entry(self.pages(), root, order, entry)?,
        }
        Ok(())
    }

    /// The same as [`delete`](Self::delete) for an index entry.
    fn delete_entry(&mut self, root: PageNo, order: &KeyOrder, entry: &[Value]) -> Result<bool> {
        match self {
            Self::Versions(_, transaction) => transaction.delete_entry(root, order, entry),
            _ => return btree::delete_entry(self.pages(), root, order, entry),
        }
        Ok(true)
    }
}

/// The state of a running program.
#[derive(Debug)]
struct Machine {
    program: Program,
    /// The address of the next instruction. After the end, no instruction has it.
    next: Address,
    registers: Vec<Value>,
    accumulators: Vec<Accumulator>,
    cursors: Vec<Cursor>,
    changed_rows: u64,
    /// What an error undoes.
    undo: Undo,
}

/// A place in a table, in an index, or in a list of rows.
#[derive(Debug)]
enum Cursor {
    Table {
        position: Merged<Position>,
        record: CurrentRecord,
    },
    Index {
        position: Merged<EntryPosition>,
        record: CurrentRecord,
    },
    List {
        rows: Vec<Vec<Value>>,
        current: usize,
    },
    Sorter {
        sorter: Sorter,
        record: CurrentRecord,
    },
}

impl Cursor {
    fn table(root: PageNo) -> Self {
        Self::Table {
            position: Merged::table(root),
            record: CurrentRecord::default(),
        }
    }

    fn index(root: PageNo, order: &Rc<KeyOrder>) -> Self {
        Self::Index {
            position: Merged::index(root, order),
            record: CurrentRecord::default(),
        }
    }

    /// Returns the place in the table, and forgets the row there because the place will change.
    fn position(&mut self) -> &mut Merged<Position> {
        match self {
            Self::Table { position, record } => {
                record.forget();
                position
            }
            _ => panic!("this instruction needs a table"),
        }
    }

    /// The same as [`position`](Self::position) for an index.
    fn index_position(&mut self) -> &mut Merged<EntryPosition> {
        match self {
            Self::Index { position, record } => {
                record.forget();
                position
            }
            _ => panic!("this instruction needs an index"),
        }
    }

    fn sorter(&mut self) -> &mut Sorter {
        match self {
            Self::Sorter { sorter, record } => {
                record.forget();
                sorter
            }
            _ => panic!("this instruction needs a sorter"),
        }
    }

    /// Returns the root page, or `None` for rows that are not in the database.
    fn root(&self) -> Option<PageNo> {
        match self {
            Self::Table { position, .. } => Some(position.root()),
            Self::Index { position, .. } => Some(position.root()),
            Self::List { .. } | Self::Sorter { .. } => None,
        }
    }

    /// Leaves the current row or entry.
    fn leave(&mut self) {
        match self {
            Self::Table { .. } => self.position().reset(),
            Self::Index { .. } => self.index_position().reset(),
            Self::List { .. } | Self::Sorter { .. } => {}
        }
    }

    /// Moves to the first row. Returns false if there is none.
    ///
    /// Only a table returns [`Poll::Pending`]. The next call then goes on with the same move.
    fn poll_first(&mut self, view: View<'_>) -> Poll<Result<bool>> {
        Poll::Ready(match self {
            Self::Table { .. } => return self.position().poll_first(view),
            Self::Index { .. } => return self.index_position().poll_first(view),
            Self::List { rows, current } => {
                *current = 0;
                Ok(!rows.is_empty())
            }
            Self::Sorter { .. } => self.sorter().first(view.pager),
        })
    }

    /// Moves to the next row. Returns false if there is none. Waits like
    /// [`poll_first`](Self::poll_first).
    fn poll_advance(&mut self, view: View<'_>) -> Poll<Result<bool>> {
        Poll::Ready(match self {
            Self::Table { .. } => return self.position().poll_advance(view),
            Self::Index { .. } => return self.index_position().poll_advance(view),
            Self::List { rows, current } => {
                *current += 1;
                Ok(*current < rows.len())
            }
            Self::Sorter { .. } => self.sorter().advance(),
        })
    }

    /// Returns the current record, and what we know about it.
    fn record(&mut self) -> Result<(Payload<'_>, &mut CurrentRecord)> {
        let (payload, record) = match self {
            Self::Table { position, record } => (position.payload()?, record),
            Self::Index { position, record } => (position.payload()?, record),
            Self::Sorter { sorter, record } => (sorter.record().map(Payload::complete), record),
            Self::List { .. } => panic!("this instruction needs records"),
        };
        Ok((payload.ok_or_else(|| NO_ROW)?, record))
    }

    /// Returns one value of the current row or entry, or `None` if it has fewer values.
    fn poll_column(&mut self, pager: &Pager, column: usize) -> Poll<Result<Option<ValueRef<'_>>>> {
        if let Self::List { rows, current } = self {
            return Poll::Ready(Ok(rows[*current].get(column).map(ValueRef::from)));
        }
        let (payload, record) = self.record()?;
        record.poll_column(pager, &payload, column)
    }

    /// Returns the rowid of the current row, or the one at the end of an index entry.
    fn rowid(&mut self, pager: &Pager) -> Result<i64> {
        if let Self::Table { position, .. } = self {
            return position.rowid().ok_or_else(|| NO_ROW);
        }
        let (payload, record) = self.record()?;
        record.rowid(pager, &payload)
    }

    /// Compares the current entry of an index with a key.
    fn compare(&mut self, pager: &Pager, key: &[Value]) -> Result<Ordering> {
        match self {
            Self::Index { position, record } => {
                let payload = position.payload()?.ok_or_else(|| NO_ROW)?;
                let values = record.values(pager, &payload)?;
                position.order().compare(values, key)
            }
            _ => panic!("this instruction needs an index"),
        }
    }

    /// Returns all values of the current entry of an index.
    fn entry(&mut self, pager: &Pager) -> Result<Vec<Value>> {
        let (payload, record) = self.record()?;
        let values = record.values(pager, &payload)?;
        values.map(|value| value.map(Value::from)).collect()
    }
}

impl Machine {
    fn new(program: Program) -> Self {
        Self {
            next: 0,
            registers: vec![Value::Null; program.register_count],
            accumulators: iter::repeat_with(Accumulator::default)
                .take(program.accumulator_count)
                .collect(),
            cursors: Vec::new(),
            changed_rows: 0,
            undo: Undo::Statement,
            program,
        }
    }

    /// Runs until the end, and returns the number of changed rows.
    fn run_to_end(&mut self, access: &mut Access<'_>) -> Result<u64> {
        loop {
            match self.run(access) {
                Poll::Ready(Ok(Some(_))) => {} // nobody wants the rows
                Poll::Ready(Ok(None)) => return Ok(self.changed_rows),
                Poll::Ready(Err(error)) => return Err(error),
                Poll::Pending => access.pager().wait(),
            }
        }
    }

    /// Runs until the next row, or until the end. After an error, the program is at its end.
    ///
    /// Also stops when a page is not here yet. The next call then goes on.
    fn run(&mut self, access: &mut Access<'_>) -> Poll<Result<Option<Vec<Value>>>> {
        let result = ready!(self.run_to_row(access));
        if !matches!(result, Ok(Some(_))) {
            self.next = self.program.code.len();
        }
        Poll::Ready(result)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm for each instruction is easier to read than a function for each"
    )]
    fn run_to_row(&mut self, access: &mut Access<'_>) -> Poll<Result<Option<Vec<Value>>>> {
        let registers = &mut self.registers;
        while let Some(insn) = self.program.code.get(self.next) {
            // An instruction that jumps gives the new address here.
            //
            // The address changes only at the end. So an instruction that has to wait for the
            // disk runs again. What it has already done must not happen twice, so the cursor
            // remembers it.
            let mut jump = None;
            match insn {
                Insn::OpenRead { cursor, root } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    self.cursors.push(Cursor::table(*root));
                }
                Insn::OpenWrite { cursor, root } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    access.begin_write()?;
                    self.cursors.push(Cursor::table(*root));
                }
                Insn::OpenIndex {
                    cursor,
                    root,
                    order,
                } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    self.cursors.push(Cursor::index(*root, order));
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
                    _ => panic!("this instruction needs a list"),
                },
                Insn::SortRowids { cursor } => {
                    if let Cursor::List { rows, .. } = &mut self.cursors[*cursor] {
                        rows.sort_unstable_by_key(|row| row[0].to_integer());
                    }
                }
                Insn::OpenSorter {
                    cursor,
                    order,
                    limit,
                    offset,
                } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    let number = |reg: &Option<Reg>| reg.map(|reg| registers[reg].to_integer());
                    let keep = number(limit).filter(|limit| *limit >= 0);
                    let keep =
                        keep.map(|limit| limit.saturating_add(number(offset).unwrap_or(0).max(0)));
                    self.cursors.push(Cursor::Sorter {
                        sorter: Sorter::new(
                            Rc::clone(order),
                            keep.and_then(|keep| usize::try_from(keep).ok()),
                        ),
                        record: CurrentRecord::default(),
                    });
                }
                Insn::SorterInsert {
                    cursor,
                    key,
                    key_count,
                    start,
                    count,
                } => {
                    let key = &registers[*key..key + key_count];
                    let row = &registers[*start..start + count];
                    self.cursors[*cursor]
                        .sorter()
                        .push(access.pager(), key, row)?;
                }
                Insn::Rewind { cursor, if_empty } => {
                    if !ready!(self.cursors[*cursor].poll_first(access.view()))? {
                        jump = Some(*if_empty);
                    }
                }
                Insn::Next { cursor, if_more } => {
                    if ready!(self.cursors[*cursor].poll_advance(access.view()))? {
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
                        .seek(access.view(), rowid)?
                    {
                        jump = Some(*if_missing);
                    }
                }
                Insn::SeekFrom {
                    cursor,
                    rowid,
                    after,
                    if_none,
                } => {
                    let position = self.cursors[*cursor].position();
                    if let Some(rowid) = first_rowid(&registers[*rowid], *after) {
                        position.seek(access.view(), rowid)?;
                    } else {
                        position.reset();
                    }
                    if position.rowid().is_none() {
                        jump = Some(*if_none);
                    }
                }
                Insn::SeekIndex {
                    cursor,
                    key,
                    after,
                    if_none,
                } => {
                    let key = values_of(registers, key);
                    let position = self.cursors[*cursor].index_position();
                    if !position.seek(access.view(), &key, *after)? {
                        jump = Some(*if_none);
                    }
                }
                Insn::JumpIfPast {
                    cursor,
                    key,
                    or_equal,
                    target,
                } => {
                    let key = values_of(registers, key);
                    let order = self.cursors[*cursor].compare(access.pager(), &key)?;
                    if order.is_gt() || (*or_equal && order.is_eq()) {
                        jump = Some(*target);
                    }
                }
                Insn::FollowIndex { index, table } => {
                    let rowid = self.cursors[*index].rowid(access.pager())?;
                    let position = self.cursors[*table].position();
                    if !position.seek(access.view(), rowid)? {
                        return Poll::Ready(Err(WRONG_INDEX));
                    }
                }
                Insn::Column {
                    cursor,
                    column,
                    default,
                    dest,
                } => {
                    let value = self.cursors[*cursor].poll_column(access.pager(), *column);
                    let value = ready!(value)?;
                    registers[*dest].assign(value.unwrap_or_else(|| default.into()));
                }
                Insn::Rowid { cursor, dest } => {
                    let rowid = self.cursors[*cursor].rowid(access.pager())?;
                    registers[*dest] = Value::Integer(rowid);
                }
                Insn::RealAffinity { reg } => {
                    if let Value::Integer(_) = registers[*reg] {
                        registers[*reg] = Value::Real(registers[*reg].to_real());
                    }
                }

                Insn::Load { value, dest } => registers[*dest].assign(value.into()),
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
                Insn::JumpIfNull { reg, target } => {
                    if registers[*reg] == Value::Null {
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

                Insn::AggStep {
                    aggregate,
                    accumulator,
                    start,
                    count,
                    collation,
                    improved,
                } => {
                    let state = &mut self.accumulators[*accumulator];
                    let args = &registers[*start..start + count];
                    let is_improved = aggregate.step(state, args, *collation)?;
                    if let Some(improved) = improved {
                        registers[*improved] = truth_value(Some(is_improved));
                    }
                }
                Insn::AggFinal {
                    aggregate,
                    accumulator,
                    dest,
                } => {
                    let state = mem::take(&mut self.accumulators[*accumulator]);
                    registers[*dest] = aggregate.finish(state)?;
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
                        let message = "datatype mismatch".to_owned();
                        return Poll::Ready(Err(Error::Invalid(message)));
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
                    self.next += 1;
                    return Poll::Ready(Ok(Some(registers[*start..start + count].to_vec())));
                }

                Insn::NewRowid { cursor, dest } => {
                    let position = self.cursors[*cursor].position();
                    registers[*dest] = Value::Integer(new_rowid(position, access.view())?);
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
                        return Poll::Ready(Err(Error::Constraint(format!(
                            "cannot store {value_type} value in {} column {column}",
                            strict_type.name(),
                        ))));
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
                    is_counted,
                } => {
                    let rowid = registers[*rowid].to_integer();
                    let record = record::encode(&registers[*start..start + count]);
                    let root = leave_tree(&mut self.cursors, *cursor);
                    access.insert(root, rowid, record)?;
                    self.changed_rows += u64::from(*is_counted);
                }
                Insn::Delete {
                    cursor,
                    rowid,
                    is_counted,
                } => {
                    let rowid = registers[*rowid].to_integer();
                    let root = leave_tree(&mut self.cursors, *cursor);
                    let found = access.delete(root, rowid)?;
                    self.changed_rows += u64::from(found && *is_counted);
                }
                Insn::JumpIfUnique {
                    cursor,
                    key,
                    target,
                } => {
                    let key = values_of(registers, key);
                    let cursor = &mut self.cursors[*cursor];
                    let position = cursor.index_position();
                    if let Access::Versions(_, transaction) = access {
                        transaction.set_unique(position.root());
                    }
                    // NULL is not equal to anything, and not even to another NULL.
                    if key.contains(&Value::Null)
                        || !position.seek(access.view(), &key, false)?
                        || cursor.compare(access.pager(), &key)?.is_ne()
                    {
                        jump = Some(*target);
                    }
                }
                Insn::IndexInsert { cursor, entry } => {
                    let entry = values_of(registers, entry);
                    let root = leave_tree(&mut self.cursors, *cursor);
                    let order = self.cursors[*cursor].index_position().order();
                    access.insert_entry(root, order, &entry)?;
                }
                Insn::FillIndex {
                    cursor,
                    sorter,
                    conflict,
                } => {
                    let root = leave_tree(&mut self.cursors, *cursor);
                    let entries = self.cursors[*sorter].sorter();
                    fill_index(access.pages(), root, entries, conflict.as_deref())?;
                }
                Insn::IndexDelete { cursor, entry } => {
                    let entry = values_of(registers, entry);
                    let root = leave_tree(&mut self.cursors, *cursor);
                    let order = self.cursors[*cursor].index_position().order();
                    if !access.delete_entry(root, order, &entry)? {
                        return Poll::Ready(Err(WRONG_INDEX));
                    }
                }
                Insn::CreateTree {
                    cursor,
                    order,
                    dest,
                } => {
                    debug_assert_eq!(*cursor, self.cursors.len(), "cursors open in order");
                    let root = match order {
                        None => btree::create(access.pages())?,
                        Some(_) => btree::create_index(access.pages())?,
                    };
                    self.cursors.push(match order {
                        None => Cursor::table(root),
                        Some(order) => Cursor::index(root, order),
                    });
                    registers[*dest] = Value::Integer(root.get().into());
                }
                Insn::DropTree { root } => btree::drop_index(access.pages(), *root)?,
                Insn::Statistics { cursor, dest } => {
                    let statistics = statistics(&mut self.cursors[*cursor], access.view())?;
                    registers[*dest] = statistics.map_or(Value::Null, Value::Text);
                }
                Insn::ChangeSchema => access.pages().mark_schema_changed()?,
                Insn::Fail { message, undo } => {
                    self.undo = *undo;
                    return Poll::Ready(Err(Error::Constraint(message.clone())));
                }
                Insn::Halt => break,
            }
            self.next = jump.unwrap_or(self.next + 1);
        }
        Poll::Ready(Ok(None))
    }
}

const NO_ROW: Error = Error::Corrupt("a cursor is not on a row");

/// A row and its index entries always change together, so only a damaged file has this error.
const WRONG_INDEX: Error = Error::Corrupt("an index does not match its table");

/// Moves the cursors of a tree away from their rows, because a change can move the rows to other
/// pages.
///
/// Returns the root page of the tree that will change.
fn leave_tree(cursors: &mut [Cursor], changed: CursorId) -> PageNo {
    let root = cursors[changed].root().expect("only trees can change");
    for cursor in cursors.iter_mut() {
        if cursor.root() == Some(root) {
            cursor.leave();
        }
    }
    root
}

fn values_of(registers: &[Value], key: &[Reg]) -> Vec<Value> {
    key.iter().map(|&reg| registers[reg].clone()).collect()
}

/// Returns the smallest rowid that is not smaller than a value, or `None` if there is none.
///
/// `after` also excludes an equal rowid. Texts and blobs are larger than all numbers.
#[expect(
    clippy::cast_possible_truncation,
    reason = "the comparisons make sure that the real fits into an i64"
)]
fn first_rowid(value: &Value, after: bool) -> Option<i64> {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    match value {
        Value::Integer(n) if after => n.checked_add(1),
        Value::Integer(n) => Some(*n),
        Value::Real(x) if *x < -LIMIT => Some(i64::MIN),
        Value::Real(x) if *x < LIMIT => {
            let whole = x.floor() as i64;
            if after || x.fract() != 0.0 {
                whole.checked_add(1)
            } else {
                Some(whole)
            }
        }
        _ => None,
    }
}

/// Builds the tree of an empty index. `conflict` is the error if two entries have the same values.
fn fill_index(
    pager: &mut Pager,
    root: PageNo,
    entries: &mut Sorter,
    conflict: Option<&str>,
) -> Result<()> {
    let mut loader = btree::IndexLoader::new(root);
    let mut previous = Vec::new();
    entries.first(pager)?;
    while let (Some(key), Some(entry)) = (entries.key(), entries.record()) {
        if let Some(message) = conflict {
            // After sorting, equal values are neighbours. Only their rowids are different.
            let values = &key[..key.len() - NUMBER_LEN];
            // NULL is not equal to anything, and not even to another NULL.
            if values == previous && !record::decode(entry)?.contains(&Value::Null) {
                return Err(Error::Constraint(message.to_owned()));
            }
            previous.clear();
            previous.extend_from_slice(values);
        }
        loader.push(pager, entry)?;
        entries.advance()?;
    }
    loader.finish(pager)
}

/// Counts the entries, and how many different keys there are for each number of columns.
fn statistics(cursor: &mut Cursor, view: View<'_>) -> Result<Option<String>> {
    let pager = view.pager;
    let columns = match cursor {
        Cursor::Index { position, .. } => position.order().columns.len(),
        _ => 0, // only the number of rows matters
    };
    let mut rows: u64 = 0;
    // The first entry is always different from the one before it.
    let mut different = vec![1; columns];
    let mut previous = Vec::new();
    let mut found = pager.wait_for(|| cursor.poll_first(view))?;
    while found {
        rows += 1;
        if columns > 0 {
            for (i, count) in different.iter_mut().enumerate() {
                if rows > 1 && cursor.compare(pager, &previous[..=i])?.is_ne() {
                    *count += 1;
                }
            }
            previous = cursor.entry(pager)?;
            if previous.len() <= columns {
                return Err(Error::Corrupt("an index entry has too few values"));
            }
        }
        found = pager.wait_for(|| cursor.poll_advance(view))?;
    }
    if rows == 0 {
        return Ok(None);
    }
    let averages = different.into_iter().map(|count| {
        // SQLite rounds up, except if almost all keys are different.
        match rows.div_ceil(count) {
            2 if rows * 10 <= count * 11 => 1,
            average => average,
        }
    });
    let numbers = iter::once(rows).chain(averages);
    let numbers: Vec<String> = numbers.map(|number| number.to_string()).collect();
    Ok(Some(numbers.join(" ")))
}

/// Finds a rowid that no row has.
fn new_rowid(position: &mut Merged<Position>, view: View<'_>) -> Result<i64> {
    const ATTEMPTS: usize = 100;
    let largest = position.largest_in_tree(view.pager)?;
    let next = match view.transaction {
        Some(transaction) => transaction.new_rowid(position.root(), largest),
        None => largest.map_or(Some(1), |largest| largest.checked_add(1)),
    };
    if let Some(next) = next {
        return Ok(next);
    }
    // The largest possible rowid is in use, so SQLite looks for a gap at random places.
    for _ in 0..ATTEMPTS {
        let rowid = (view.pager.random() >> 2).cast_signed() + 1;
        if !position.seek(view, rowid)? {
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
