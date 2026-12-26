//! The planner, which chooses how to find the rows of a statement.
//!
//! For each table, there are three ways:
//!
//! - **Scan:** read all rows, and test each one.
//! - **Search by rowid:** the table is sorted by it, so its own tree finds the rows.
//! - **Search in an index:** find the entries, and follow each rowid into the table. If the
//!   index has all columns that the statement needs, the table is not needed at all. The index
//!   is then a covering index.
//!
//! A join is a loop inside of another loop. For each row of the outer table, the program looks for
//! the rows of the inner table that belong to it. This is fast if the inner table has an index for
//! the condition. So the order of the loops is important, and the planner chooses it too:
//!
//! ```text
//! for each row of a                 1,000 rows
//!     for each row of b             1,000 scans of b, or 1,000 searches in an index of b
//!         output
//! ```
//!
//! The planner estimates the cost of each way and takes the cheapest one. A wrong estimate makes
//! a query slow, but never wrong: the program still tests the whole `WHERE` for every row that it
//! finds.

use super::builder::Label;
use super::expression::{Operator, can_fail, truth_operand};
use super::index::{Index, IndexColumn};
use super::table::{ColumnRef, Table};
use super::{Compiler, Row, TableColumn};
use crate::sorter::SortColumn;
use crate::sql::ast::Expr;
use crate::value::{Affinity, Collation};
use crate::vdbe::{CompareOp, Comparison, CursorId, Insn, Reg};
use crate::{Error, Result, Value};

/// The cost of reading one row of a table. The unit is one comparison in a search.
///
/// SQLite uses the same number for the next row of a scan and for a row that an index points to.
const ROW_COST: f64 = 3.0;

/// SQLite expects this many rows in a table that `ANALYZE` has not counted.
const DEFAULT_ROWS: f64 = 1_048_576.0;

/// How many rows SQLite expects for one fixed value, two of them, and so on.
const DEFAULT_MATCHES: [f64; 5] = [10.0, 9.0, 8.0, 7.0, 6.0];
const DEFAULT_MATCHES_WITH_MORE: f64 = 5.0;

/// The part of the rows that SQLite expects between two limits, and with only one limit.
const BETWEEN_LIMITS: f64 = 1.0 / 64.0;
const BESIDE_LIMIT: f64 = 1.0 / 4.0;

/// The part of the rows that SQLite expects after another condition, which no tree can use.
const AFTER_CONDITION: f64 = 15.0 / 16.0;
/// At most this part of a table is left after a condition with `=`.
const AFTER_EQUAL: f64 = 1.0 / 4.0;

/// Sorting `n` rows costs this much for each of them, times `log2(n)`.
const SORT_COST: f64 = 2.0;

/// How many tables a join can have. SQLite has the same limit.
const MAX_TABLES: usize = 64;

/// How many partial plans survive each round of the search. SQLite keeps as many for most joins.
const MAX_PLANS: usize = 12;

/// Some tables of a statement, with one bit for each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct TableSet(u64);

impl TableSet {
    fn first(count: usize) -> Self {
        (0..count).fold(Self::default(), Self::with)
    }

    fn with(self, table: usize) -> Self {
        Self(self.0 | 1 << table)
    }

    fn has(self, table: usize) -> bool {
        self.0 & 1 << table != 0
    }

    fn has_all(self, others: Self) -> bool {
        self.0 & others.0 == others.0
    }
}

/// One part of the order that a query wants.
#[derive(Debug, Clone, Copy)]
pub(super) struct OrderTerm {
    /// The column, or `None` for another expression. No tree is sorted by those.
    pub(super) column: Option<TableColumn>,
    pub(super) sort: SortColumn,
}

/// How to find the rows of a statement.
#[derive(Debug, Clone, Default)]
pub(super) struct Plan<'a, 'sql> {
    /// The loops, from the outermost to the innermost.
    loops: Vec<TableLoop<'a, 'sql>>,
    tables: TableSet,
    /// The rows come in the order that the query wants.
    pub(super) gives_order: bool,
    cost: f64,
    /// How many rows we expect.
    rows: f64,
}

/// A plan with one more loop.
///
/// Most of them do not survive their round, so the other loops are only copied at its end.
struct LongerPlan<'plan, 'a, 'sql> {
    outer: &'plan Plan<'a, 'sql>,
    inner: TableLoop<'a, 'sql>,
    tables: TableSet,
    cost: f64,
    rows: f64,
    /// See [`order_left`].
    order_left: Option<usize>,
}

/// The loop over the rows of one table.
#[derive(Debug, Clone)]
struct TableLoop<'a, 'sql> {
    /// The number of the table in the statement.
    table: usize,
    path: Path<'a, 'sql>,
}

/// A condition that a sorted tree can use: a column, an operator, and a value from somewhere else.
///
/// The value is the same for all rows of the table. In a join, it can come from another table.
#[derive(Debug, Clone, Copy)]
struct Term<'sql> {
    column: TableColumn,
    op: CompareOp,
    value: &'sql Expr,
    /// The tables whose current rows are needed for the value.
    needs: TableSet,
    affinity: Affinity,
    collation: Collation,
    /// The number of the condition that this term is a part of.
    condition: usize,
}

/// One way to find the rows of a table.
#[derive(Debug, Clone)]
struct Path<'a, 'sql> {
    /// The index, or `None` for the tree of the table.
    index: Option<&'a Index>,
    is_covering: bool,
    /// The fixed values for the first columns of the key.
    equal: Vec<Term<'sql>>,
    /// The limits for the next column of the key.
    lower: Option<Term<'sql>>,
    upper: Option<Term<'sql>>,
}

/// The register with a limit, and whether the limit itself is outside.
type Limit = (Reg, bool);

impl<'a, 'sql> Path<'a, 'sql> {
    fn new(
        number: usize,
        table: &Table,
        index: Option<&'a Index>,
        terms: &[Term<'sql>],
        used: &[TableColumn],
    ) -> Self {
        let has_column = |index: &Index| {
            let mut used = used.iter().filter(|column| column.table == number);
            used.all(|column| index.position(column.column).is_some())
        };
        let mut path = Self {
            index,
            is_covering: index.is_some_and(has_column),
            equal: Vec::new(),
            lower: None,
            upper: None,
        };
        path.use_terms(
            table,
            index.map_or(&[ROWID_KEY], |index| &index.columns),
            terms,
        );
        path
    }

    /// Finds the conditions that fit to the start of a key.
    ///
    /// In a list that is sorted by `(a, b, c)`, all rows with `a = 1 AND b > 5` are neighbours.
    /// This is not so for `b > 5` alone. So each column can only help if all columns before it
    /// have a fixed value.
    fn use_terms(&mut self, table: &Table, key: &[IndexColumn], terms: &[Term<'sql>]) {
        for column in key {
            let find = |ops: &[CompareOp]| {
                let mut terms = terms.iter().copied();
                terms.find(|term| ops.contains(&term.op) && term.fits(table, column))
            };
            if let Some(term) = find(&[CompareOp::Equal, CompareOp::Is]) {
                self.equal.push(term);
                continue;
            }
            self.lower = find(&[CompareOp::Greater, CompareOp::GreaterOrEqual]);
            self.upper = find(&[CompareOp::Less, CompareOp::LessOrEqual]);
            break;
        }
    }

    fn is_search(&self) -> bool {
        !self.equal.is_empty() || self.lower.is_some() || self.upper.is_some()
    }

    /// Returns true if the path can never find a second row.
    fn has_one_row(&self) -> bool {
        // NULL is not equal to NULL, so a unique index can have it many times. `IS` finds them all.
        let is_equal = self.equal.iter().all(|term| term.op == CompareOp::Equal);
        match self.index {
            None => !self.equal.is_empty(),
            Some(index) => index.is_unique && is_equal && self.equal.len() == index.columns.len(),
        }
    }

    /// Returns the columns that the rows of this path are sorted by.
    ///
    /// The first columns of the key are missing if they have the same value in all rows.
    fn order(&self) -> impl Iterator<Item = IndexColumn> {
        let columns = self.index.map_or(&[][..], |index| &index.columns);
        let columns = columns.iter().skip(self.equal.len()).copied();
        columns.chain([ROWID_KEY])
    }

    /// Returns true if all rows of this path have the same value in the column.
    fn has_fixed(&self, column: ColumnRef, collation: Collation) -> bool {
        let mut fixed = self.equal.iter();
        fixed.any(|term| {
            let is_same = term.collation == collation || column == ColumnRef::Rowid;
            term.column.column == column && is_same
        })
    }

    /// Estimates the cost of one run through the loop, and how many rows it finds.
    fn estimate(&self, table: &Table) -> (f64, f64) {
        let rows = row_count(table);
        let fixed = self.equal.len();
        let mut matches = match self.index {
            _ if fixed == 0 => rows,
            None => 1.0,
            Some(index) if index.is_unique && fixed == index.columns.len() => 1.0,
            Some(index) => match index.matches.get(fixed - 1) {
                Some(counted) => *counted,
                None => *DEFAULT_MATCHES
                    .get(fixed - 1)
                    .unwrap_or(&DEFAULT_MATCHES_WITH_MORE),
            },
        };
        matches *= match (self.lower, self.upper) {
            (None, None) => 1.0,
            (Some(_), Some(_)) => BETWEEN_LIMITS,
            _ => BESIDE_LIMIT,
        };
        let row_cost = match self.index {
            None => ROW_COST,
            Some(index) => {
                // An entry has fewer values than a row, so more of them fit on a page.
                let count = |values: usize| f64::from(u32::try_from(values).unwrap_or(u32::MAX));
                let rowid = usize::from(table.rowid_column.is_none());
                let width = count(index.columns.len() + 1) / count(table.columns.len() + rowid);
                let lookup = if self.is_covering { 0.0 } else { ROW_COST };
                ROW_COST * width.min(1.0) + lookup
            }
        };
        let search = if self.is_search() { rows.log2() } else { 0.0 };
        let matches = matches.max(1.0);
        (search + matches * row_cost, matches)
    }

    /// Describes the path with the words of SQLite.
    fn describe(&self, table: &Table, name: &str) -> String {
        let verb = if self.is_search() { "SEARCH" } else { "SCAN" };
        let using = match self.index {
            Some(index) => {
                let covering = if self.is_covering { "COVERING " } else { "" };
                format!(" USING {covering}INDEX {}", index.name)
            }
            None if self.is_search() => " USING INTEGER PRIMARY KEY".to_owned(),
            None => String::new(),
        };
        let column = |term: &Term<'_>| match self.index {
            None => "rowid",
            Some(_) => table.name_of(term.column.column),
        };
        let equal = self.equal.iter().map(|term| (column(term), '='));
        let lower = self.lower.iter().map(|term| (column(term), '>'));
        let upper = self.upper.iter().map(|term| (column(term), '<'));
        let terms = equal.chain(lower).chain(upper);
        let terms: Vec<String> = terms.map(|(name, op)| format!("{name}{op}?")).collect();
        let terms = match terms.join(" AND ") {
            terms if terms.is_empty() => terms,
            terms => format!(" ({terms})"),
        };
        format!("{verb} {name}{using}{terms}")
    }
}

impl Term<'_> {
    /// Returns true if the order of this key column is also the order of the comparison.
    fn fits(&self, table: &Table, key: &IndexColumn) -> bool {
        if self.column.column != key.column {
            return false;
        }
        // The key is sorted by the stored values. If the comparison first converts them, the
        // order can be different: the texts '10' and '9' are sorted in another way than 10 and 9.
        let stored = table.affinity_of(key.column);
        let has_same_values = match self.affinity {
            Affinity::Blob => true,
            affinity if affinity.is_numeric() => stored.is_numeric(),
            affinity => stored == affinity,
        };
        // Rowids are never texts, so no rule for texts can change their order.
        let has_same_order = key.column == ColumnRef::Rowid || self.collation == key.collation;
        has_same_values && has_same_order
    }
}

/// The key of a table.
pub(super) const ROWID_KEY: IndexColumn = IndexColumn {
    column: ColumnRef::Rowid,
    collation: Collation::Binary,
    descending: false,
};

fn row_count(table: &Table) -> f64 {
    table.row_count.unwrap_or(DEFAULT_ROWS).max(1.0)
}

/// Chooses the loops.
impl<'a> Compiler<'a> {
    /// Finds the cheapest way to read the rows of all tables.
    ///
    /// All `conditions` must be true. `used` are the columns that the rest of the statement reads,
    /// and `order` is the order that it wants.
    ///
    /// A join of 10 tables has more than 3 million orders of its loops. So the search starts with
    /// one loop, adds a loop in each round, and only goes on with the best plans of the round.
    pub(super) fn plan<'sql>(
        &self,
        conditions: &[&'sql Expr],
        used: &[TableColumn],
        order: &[OrderTerm],
    ) -> Result<Plan<'a, 'sql>> {
        if self.scopes.len() > MAX_TABLES {
            let message = format!("at most {MAX_TABLES} tables in a join");
            return Err(Error::Invalid(message));
        }
        let mut used = used.to_vec();
        let mut terms = Vec::new();
        for (i, condition) in conditions.iter().enumerate() {
            self.used_columns(condition, &mut used);
            self.collect_terms(i, condition, &mut terms);
        }
        let needs: Vec<_> = conditions.iter().map(|c| self.tables_of(c)).collect();

        let mut plans = vec![Plan {
            gives_order: order.is_empty(),
            rows: 1.0,
            ..Plan::default()
        }];
        for _ in &self.scopes {
            let mut longer = Vec::new();
            for plan in &plans {
                for (table, scope) in self.scopes.iter().enumerate() {
                    if plan.tables.has(table) || !plan.tables.has_all(TableSet::first(scope.after))
                    {
                        continue;
                    }
                    for path in self.paths(table, plan.tables, &terms, &used) {
                        let inner = TableLoop { table, path };
                        longer.push(self.add_loop(plan, inner, &needs, &terms, order));
                    }
                }
            }
            // For equal costs, the first table of the query stays first.
            longer.sort_by(|a, b| a.cost.total_cmp(&b.cost));
            let mut best: Vec<LongerPlan<'_, 'a, 'sql>> = Vec::new();
            for plan in longer {
                // A more expensive plan is only interesting if it saves the sort.
                let is_worse = best.iter().any(|better| {
                    better.tables == plan.tables
                        && (plan.order_left.is_none() || better.order_left == plan.order_left)
                });
                if !is_worse && best.len() < MAX_PLANS {
                    best.push(plan);
                }
            }
            plans = best.into_iter().map(LongerPlan::finish).collect();
        }

        let total = |plan: &Plan<'_, '_>| {
            let sort = SORT_COST * plan.rows * plan.rows.max(2.0).log2();
            plan.cost + if plan.gives_order { 0.0 } else { sort }
        };
        let plans = plans.into_iter();
        let best = plans.min_by(|a, b| total(a).total_cmp(&total(b)));
        Ok(best.expect("each round keeps at least one plan"))
    }

    /// Returns all ways to find the rows of a table, if `outer` are the tables of the outer loops.
    fn paths<'sql>(
        &self,
        table: usize,
        outer: TableSet,
        terms: &[Term<'sql>],
        used: &[TableColumn],
    ) -> impl Iterator<Item = Path<'a, 'sql>> {
        let description = self.scopes[table].table;
        let usable = terms.iter().copied();
        let usable = usable.filter(|term| term.column.table == table && outer.has_all(term.needs));
        let usable: Vec<Term<'sql>> = usable.collect();
        let indexes = description.indexes.iter().map(Some);
        let paths = [None].into_iter().chain(indexes);
        paths.map(move |index| Path::new(table, description, index, &usable, used))
    }

    /// Puts another loop into a plan. `needs` has the tables for each condition.
    fn add_loop<'plan, 'sql>(
        &self,
        outer: &'plan Plan<'a, 'sql>,
        inner: TableLoop<'a, 'sql>,
        needs: &[TableSet],
        terms: &[Term<'sql>],
        order: &[OrderTerm],
    ) -> LongerPlan<'plan, 'a, 'sql> {
        let path = &inner.path;
        let table = self.scopes[inner.table].table;
        let (cost, mut rows) = path.estimate(table);
        let tables = outer.tables.with(inner.table);
        let is_new = |set: TableSet| tables.has_all(set) && !outer.tables.has_all(set);
        for (condition, _) in needs.iter().enumerate().filter(|(_, set)| is_new(**set)) {
            let is_this = |term: &&Term<'_>| term.condition == condition;
            let limits = path.lower.iter().chain(&path.upper);
            if path.equal.iter().chain(limits).any(|term| is_this(&term)) {
                continue; // the path already finds fewer rows because of it
            }
            rows *= AFTER_CONDITION;
            let mut terms = terms.iter().filter(is_this);
            if terms.any(|term| matches!(term.op, CompareOp::Equal | CompareOp::Is)) {
                rows = rows.min(row_count(table) * AFTER_EQUAL);
            }
        }
        LongerPlan {
            order_left: order_left(outer.loops.iter().chain([&inner]), order),
            outer,
            inner,
            tables,
            cost: outer.cost + outer.rows * cost,
            rows: outer.rows * rows.max(1.0),
        }
    }
}

impl<'a, 'sql> LongerPlan<'_, 'a, 'sql> {
    fn finish(self) -> Plan<'a, 'sql> {
        let mut loops = self.outer.loops.clone();
        loops.push(self.inner);
        Plan {
            loops,
            tables: self.tables,
            gives_order: self.order_left == Some(0),
            cost: self.cost,
            rows: self.rows,
        }
    }
}

/// Compares the order of the rows from some loops with the order that the query wants.
///
/// Returns how many of the last terms are still open, or `None` if the order is wrong.
fn order_left<'plan, 'a: 'plan, 'sql: 'plan>(
    loops: impl Iterator<Item = &'plan TableLoop<'a, 'sql>>,
    order: &[OrderTerm],
) -> Option<usize> {
    let mut order = order;
    let mut outer = TableSet::default();
    for TableLoop { table, path } in loops {
        let mut key = path.order();
        // Is there only one row of this table with the values of the terms until now?
        let mut has_one_row = path.has_one_row();
        while let Some((term, rest)) = order.split_first() {
            let column = term.column?;
            let collation = term.sort.key.collation;
            let is_here = column.table == *table;
            let is_fixed = outer.has(column.table)
                || is_here && (has_one_row || path.has_fixed(column.column, collation));
            if !is_fixed {
                if !is_here
                    || key
                        .next()
                        .is_none_or(|key| !gives(&key, column.column, term))
                {
                    break;
                }
                has_one_row |= column.column == ColumnRef::Rowid;
            }
            order = rest;
        }
        if order.is_empty() {
            return Some(0);
        }
        if !has_one_row {
            return None;
        }
        outer = outer.with(*table);
    }
    Some(order.len())
}

/// Returns true if rows that are sorted by `key` are also sorted by `term`.
fn gives(key: &IndexColumn, column: ColumnRef, term: &OrderTerm) -> bool {
    // A rowid is never a text and never NULL.
    let is_rowid = column == ColumnRef::Rowid;
    let sort = term.sort;
    key.column == column
        && key.descending == sort.key.descending
        && (is_rowid || key.collation == sort.key.collation)
        && (is_rowid || sort.nulls_first != sort.key.descending)
}

/// Emits the loops.
impl<'a> Compiler<'a> {
    /// Repeats the code of `body` for each combination of rows that fulfills the conditions.
    ///
    /// The conditions must be those of the plan. The body can jump to its label to go on with the
    /// next row. A table whose cursor is already open keeps it.
    ///
    /// ```text
    ///         open all cursors
    ///         conditions without a table: jump to `end`
    ///         start of the loop for table a
    ///         conditions for a: jump to `next a`
    ///             start of the loop for table b
    ///             conditions for b, or for a and b: jump to `next b`
    ///                 body
    /// next b:     end of the loop
    /// next a: end of the loop
    /// end:
    /// ```
    ///
    /// Each condition is tested as early as possible. If a row of `a` is wrong, there is no loop
    /// over `b` at all.
    pub(super) fn for_each_row(
        &mut self,
        plan: Plan<'a, '_>,
        conditions: &[&Expr],
        body: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        let mut cursors = Vec::new();
        for TableLoop { table, path } in &plan.loops {
            cursors.push(self.open(*table, path));
        }
        if plan.loops.is_empty() {
            self.code.add_to_plan("SCAN CONSTANT ROW".to_owned());
        }

        let done = self.code.label();
        let mut next = done;
        let mut open_loops = Vec::new();
        let mut waiting: Vec<_> = conditions.iter().map(|c| (self.tables_of(c), *c)).collect();
        let mut tables = TableSet::default();
        let mut loops = plan.loops.into_iter().zip(cursors);
        loop {
            let is_ready = |(needs, _): &mut (TableSet, &Expr)| tables.has_all(*needs);
            for (_, condition) in waiting.extract_if(.., is_ready).collect::<Vec<_>>() {
                self.jump_if(condition, false, true, next)?;
            }
            let Some((TableLoop { table, path }, (rows, entries))) = loops.next() else {
                break;
            };
            let end = self.code.label();
            next = self.code.label();
            let (row, repeat) = match (path.index, entries) {
                (Some(index), Some(cursor)) => {
                    self.loop_over_index(&path, (cursor, index), rows, end)?
                }
                _ => self.loop_over_table(&path, rows, end)?,
            };
            self.scopes[table].row = row;
            tables = tables.with(table);
            open_loops.push((next, repeat, end));
        }
        body(self, next)?;
        for (next, repeat, end) in open_loops.into_iter().rev() {
            self.code.place(next);
            if let Some(repeat) = repeat {
                self.code.emit(repeat);
            }
            self.code.place(end);
        }
        self.code.place(done);
        Ok(())
    }

    /// Opens the cursors for a table and its index. Returns where the rows of the table are, and
    /// the cursor of the index.
    fn open(&mut self, table: usize, path: &Path<'a, '_>) -> (Row<'a>, Option<CursorId>) {
        let scope = self.scopes[table];
        self.code
            .add_to_plan(path.describe(scope.table, scope.name));
        let rows = match scope.row {
            Row::Cursor(cursor) => Row::Cursor(cursor),
            _ if path.is_covering => Row::Nowhere,
            _ => {
                let cursor = self.code.cursor();
                let root = scope.table.root;
                self.code.emit(Insn::OpenRead { cursor, root });
                Row::Cursor(cursor)
            }
        };
        let entries = path.index.map(|index| {
            let cursor = self.code.cursor();
            self.code.emit(Insn::OpenIndex {
                cursor,
                root: index.root,
                order: index.order(),
            });
            cursor
        });
        (rows, entries)
    }

    /// Emits the start of a loop over the rows of the table.
    ///
    /// Returns the place of the row, and the instruction for the end of the loop. A single row
    /// needs no loop.
    fn loop_over_table(
        &mut self,
        path: &Path<'a, '_>,
        row: Row<'a>,
        end: Label,
    ) -> Result<(Row<'a>, Option<Insn>)> {
        let Row::Cursor(cursor) = row else {
            panic!("a table needs its own cursor");
        };
        let equal = path.equal.first();
        let equal = equal.map(|term| self.limit(term, end)).transpose()?;
        let lower = path.lower.map(|term| self.limit(&term, end)).transpose()?;
        let upper = path.upper.map(|term| self.limit(&term, end)).transpose()?;
        self.code.emit(match equal.or(lower) {
            Some((rowid, after)) => Insn::SeekFrom {
                cursor,
                rowid,
                after,
                if_none: end.address(),
            },
            None => Insn::Rewind {
                cursor,
                if_empty: end.address(),
            },
        });
        let top = self.code.label();
        self.code.place(top);
        if let Some((right, or_equal)) = equal.or(upper) {
            let left = self.code.register();
            self.code.emit(Insn::Rowid { cursor, dest: left });
            self.code.emit(Insn::JumpIfCompare {
                comparison: Comparison {
                    op: if or_equal {
                        CompareOp::GreaterOrEqual
                    } else {
                        CompareOp::Greater
                    },
                    left,
                    right,
                    affinity: Affinity::Blob,
                    collation: Collation::Binary,
                },
                or_null: false,
                target: end.address(),
            });
        }
        let next = Insn::Next {
            cursor,
            if_more: top.address(),
        };
        Ok((row, equal.is_none().then_some(next)))
    }

    /// Emits the start of a loop over the entries of an index. It has this shape:
    ///
    /// ```text
    ///         calculate the values of the key
    ///         SeekIndex      jump to `end` if there is no such entry
    /// top:    JumpIfPast     jump to `end` after the last entry
    ///         FollowIndex    only if the index is not covering
    /// ```
    fn loop_over_index(
        &mut self,
        path: &Path<'a, '_>,
        (cursor, index): (CursorId, &'a Index),
        table_row: Row<'a>,
        end: Label,
    ) -> Result<(Row<'a>, Option<Insn>)> {
        let mut from = Vec::new();
        for term in &path.equal {
            from.push(self.limit(term, end)?.0);
        }
        let mut to = from.clone();
        let lower = path.lower.map(|term| self.limit(&term, end)).transpose()?;
        let upper = path.upper.map(|term| self.limit(&term, end)).transpose()?;
        let (mut after, mut or_equal) = (false, false);
        if lower.is_some() || upper.is_some() {
            // A comparison with NULL is never true. NULL is the smallest value, so it takes the
            // place of a missing lower limit.
            let lower = lower.unwrap_or_else(|| (self.null(), true));
            let (first, last) = if index.columns[from.len()].descending {
                (upper, Some(lower))
            } else {
                (Some(lower), upper)
            };
            if let Some((reg, is_outside)) = first {
                from.push(reg);
                after = is_outside;
            }
            if let Some((reg, is_outside)) = last {
                to.push(reg);
                or_equal = is_outside;
            }
        }

        self.code.emit(if from.is_empty() {
            Insn::Rewind {
                cursor,
                if_empty: end.address(),
            }
        } else {
            Insn::SeekIndex {
                cursor,
                key: from,
                after,
                if_none: end.address(),
            }
        });
        let top = self.code.label();
        self.code.place(top);
        if !to.is_empty() {
            self.code.emit(Insn::JumpIfPast {
                cursor,
                key: to,
                or_equal,
                target: end.address(),
            });
        }
        let row = match table_row {
            Row::Cursor(table) if !path.is_covering => {
                let index = cursor;
                self.code.emit(Insn::FollowIndex { index, table });
                table_row
            }
            _ => Row::Entry { cursor, index },
        };
        let next = Insn::Next {
            cursor,
            if_more: top.address(),
        };
        Ok((row, Some(next)))
    }

    /// Calculates the value of a condition once, before the loop.
    fn limit(&mut self, term: &Term<'_>, end: Label) -> Result<Limit> {
        let reg = self.value(term.value)?;
        let affinity = match term.affinity {
            // An integer must not lose digits here.
            affinity if affinity.is_numeric() => Affinity::Numeric,
            affinity => affinity,
        };
        if affinity != Affinity::Blob {
            self.code.emit(Insn::ApplyAffinity {
                start: reg,
                affinities: vec![affinity],
            });
        }
        if term.op != CompareOp::Is {
            self.code.emit(Insn::JumpIfNull {
                reg,
                target: end.address(),
            });
        }
        Ok((reg, matches!(term.op, CompareOp::Greater | CompareOp::Less)))
    }

    fn null(&mut self) -> Reg {
        let reg = self.code.register();
        self.code.load(Value::Null, reg);
        reg
    }

    /// Finds the parts of a condition that a tree could use. `number` is the one of the condition.
    ///
    /// A search calculates the values before the loop. A scan of an empty table never does, and
    /// neither does `0 AND ...`. So a value that can fail stays out, or an index could turn an
    /// answer into an error.
    fn collect_terms<'sql>(
        &self,
        number: usize,
        condition: &'sql Expr,
        terms: &mut Vec<Term<'sql>>,
    ) {
        let mut add = |(left, right): (&Expr, &Expr), column, op, value: &'sql Expr| {
            // An unknown name is an error, but the code for the whole condition finds it later.
            if let Some(column) = self.plain_column(column)
                && let needs = self.tables_of(value)
                && !needs.has(column.table)
                && !can_fail(value)
                && let Ok((affinity, collation)) = self.comparison_rules(left, right)
            {
                terms.push(Term {
                    column,
                    op,
                    value,
                    needs,
                    affinity,
                    collation,
                    condition: number,
                });
            }
        };
        match condition {
            Expr::Binary { op, left, right } => {
                if let Some(op) = Operator::comparison(*op)
                    && truth_operand(op, right).is_none()
                {
                    add((left, right), left, op, right);
                    add((left, right), right, op.reverse(), left);
                }
            }
            Expr::Between { value, low, high } => {
                add((value, low), value, CompareOp::GreaterOrEqual, low);
                add((value, high), value, CompareOp::LessOrEqual, high);
                add((value, low), low, CompareOp::LessOrEqual, value);
                add((value, high), high, CompareOp::GreaterOrEqual, value);
            }
            _ => {}
        }
    }

    /// Returns the tables whose columns an expression reads.
    fn tables_of(&self, expr: &Expr) -> TableSet {
        let mut used = Vec::new();
        self.used_columns(expr, &mut used);
        let tables = used.iter().map(|column| column.table);
        tables.fold(TableSet::default(), TableSet::with)
    }

    /// Returns the column if the expression is only a column, which can have a `COLLATE`.
    pub(super) fn plain_column(&self, expr: &Expr) -> Option<TableColumn> {
        match expr {
            Expr::Column { table, name } => self.resolve(table.as_deref(), name).ok(),
            Expr::Collate { value, .. } => self.plain_column(value),
            _ => None,
        }
    }
}
