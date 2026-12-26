//! The planner, which chooses how to find the rows of a table.
//!
//! There are three ways:
//!
//! - **Scan:** read all rows, and test each one.
//! - **Search by rowid:** the table is sorted by it, so its own tree finds the rows.
//! - **Search in an index:** find the entries, and follow each rowid into the table. If the
//!   index has all columns that the statement needs, the table is not needed at all. The index
//!   is then a covering index.
//!
//! The planner estimates the cost of each way and takes the cheapest one. A wrong estimate makes
//! a query slow, but never wrong: the program still tests the whole `WHERE` for every row that it
//! finds.

use super::builder::Label;
use super::expression::{Operator, can_fail, has_column, truth_operand};
use super::index::{Index, IndexColumn};
use super::table::{ColumnRef, Table};
use super::{Compiler, Row, Scope};
use crate::sql::ast::{BinaryOp, Expr};
use crate::value::{Affinity, Collation};
use crate::vdbe::{CompareOp, Comparison, CursorId, Insn, Reg};
use crate::{Result, Value};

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

/// A condition that a sorted tree can use: a column, an operator, and a value that is the same
/// for all rows.
#[derive(Debug, Clone, Copy)]
struct Term<'sql> {
    column: ColumnRef,
    op: CompareOp,
    value: &'sql Expr,
    affinity: Affinity,
    collation: Collation,
}

/// One way to find the rows.
#[derive(Debug)]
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

impl<'sql> Path<'_, 'sql> {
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

    fn cost(&self, table: &Table) -> f64 {
        let rows = table.row_count.unwrap_or(DEFAULT_ROWS).max(1.0);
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
        search + matches.max(1.0) * row_cost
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
            Some(_) => table.name_of(term.column),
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
        if self.column != key.column {
            return false;
        }
        // The key is sorted by the stored values. If the comparison first converts them, the
        // order can be different: the texts '10' and '9' are sorted in another way than 10 and 9.
        let stored = table.affinity_of(self.column);
        let has_same_values = match self.affinity {
            Affinity::Blob => true,
            affinity if affinity.is_numeric() => stored.is_numeric(),
            affinity => stored == affinity,
        };
        // Rowids are never texts, so no rule for texts can change their order.
        let has_same_order = self.column == ColumnRef::Rowid || self.collation == key.collation;
        has_same_values && has_same_order
    }
}

impl<'a> Compiler<'a> {
    /// Repeats the code of `body` for each row of the current table that fulfills the condition.
    ///
    /// `used` are the columns that the body reads. `open` is a cursor for the table, if there is
    /// one already. The body can jump to its label to go on with the next row.
    pub(super) fn for_each_row(
        &mut self,
        filter: Option<&Expr>,
        mut used: Vec<ColumnRef>,
        open: Option<CursorId>,
        body: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        let scope = self.scope.expect("the statement has a table");
        let table = scope.table;
        let mut terms = Vec::new();
        if let Some(filter) = filter {
            self.used_columns(filter, &mut used);
            self.collect_terms(filter, &mut terms);
        }
        let path = choose_path(table, &terms, &used);
        self.code.add_to_plan(path.describe(table, scope.name));

        let end = self.code.label();
        let next = self.code.label();
        let rows = match open {
            Some(cursor) => Row::Cursor(cursor),
            None if path.is_covering => Row::Nowhere,
            None => {
                let cursor = self.code.cursor();
                let root = table.root;
                self.code.emit(Insn::OpenRead { cursor, root });
                Row::Cursor(cursor)
            }
        };
        let (row, repeat) = match path.index {
            Some(index) => self.loop_over_index(&path, index, rows, end)?,
            None => self.loop_over_table(&path, rows, end)?,
        };
        self.scope = Some(Scope { row, ..scope });
        if let Some(filter) = filter {
            self.jump_if(filter, false, true, next)?;
        }
        body(self, next)?;
        self.code.place(next);
        if let Some(repeat) = repeat {
            self.code.emit(repeat);
        }
        self.code.place(end);
        self.scope = None;
        Ok(())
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
        index: &'a Index,
        table_row: Row<'a>,
        end: Label,
    ) -> Result<(Row<'a>, Option<Insn>)> {
        let cursor = self.code.cursor();
        self.code.emit(Insn::OpenIndex {
            cursor,
            root: index.root,
            order: index.order(),
        });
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

    /// Finds the conditions that a tree could use. All of them are joined by `AND`.
    ///
    /// A search calculates the values before the loop. A scan of an empty table never does, and
    /// neither does `0 AND ...`. So a value that can fail stays out, or an index could turn an
    /// answer into an error.
    fn collect_terms<'sql>(&self, filter: &'sql Expr, terms: &mut Vec<Term<'sql>>) {
        let mut add = |(left, right): (&Expr, &Expr), column, op, value: &'sql Expr| {
            // An unknown name is an error, but the code for the whole condition finds it later.
            if let Some(column) = self.plain_column(column)
                && !has_column(value)
                && !can_fail(value)
                && let Ok((affinity, collation)) = self.comparison_rules(left, right)
            {
                terms.push(Term {
                    column,
                    op,
                    value,
                    affinity,
                    collation,
                });
            }
        };
        match filter {
            Expr::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => {
                self.collect_terms(left, terms);
                self.collect_terms(right, terms);
            }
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

    /// Returns the column if the expression is only a column, which can have a `COLLATE`.
    fn plain_column(&self, expr: &Expr) -> Option<ColumnRef> {
        match expr {
            Expr::Column { table, name } => self.resolve(table.as_deref(), name).ok(),
            Expr::Collate { value, .. } => self.plain_column(value),
            _ => None,
        }
    }
}

fn choose_path<'a, 'sql>(
    table: &'a Table,
    terms: &[Term<'sql>],
    used: &[ColumnRef],
) -> Path<'a, 'sql> {
    let path = |index: Option<&'a Index>| Path {
        index,
        is_covering: index
            .is_some_and(|index| used.iter().all(|column| index.position(*column).is_some())),
        equal: Vec::new(),
        lower: None,
        upper: None,
    };
    let rowid = IndexColumn {
        column: ColumnRef::Rowid,
        collation: Collation::Binary,
        descending: false,
    };
    let mut best = path(None);
    best.use_terms(table, &[rowid], terms);
    let mut best_cost = best.cost(table);
    for index in &table.indexes {
        let mut path = path(Some(index));
        path.use_terms(table, &index.columns, terms);
        // Without a condition or a covering index, a detour through the index has no use.
        let cost = path.cost(table);
        if cost < best_cost {
            (best, best_cost) = (path, cost);
        }
    }
    best
}
