//! Code for aggregate functions and `GROUP BY`.
//!
//! The rows of a group must come one after the other. Then the program needs memory for only one
//! group at a time. If the loops do not give this order, a sorter does.

use std::mem;

use super::builder::Label;
use super::expression::{children, wrong_arg_count};
use super::plan::Plan;
use super::select::{Limits, Query};
use super::{ColumnRef, Compiler, Row, Scope, TableColumn};
use crate::sorter::SortColumn;
use crate::sql::ast::{Arguments, Expr};
use crate::value::{Affinity, Collation};
use crate::vdbe::{Aggregate, CompareOp, Comparison, Insn, Reg};
use crate::{Error, Result};

/// Returns true if the function looks at many rows. `max(a)` does, but `max(a, b)` does not.
pub(super) fn is_aggregate(name: &str, args: &Arguments) -> bool {
    let is_single = matches!(args, Arguments::List { values, .. } if values.len() == 1);
    Aggregate::find(&name.to_ascii_lowercase())
        .is_some_and(|aggregate| !aggregate.is_from_one_row() || is_single)
}

/// Finds the calls of aggregate functions in an expression, but not those inside of other ones.
pub(super) fn find_calls<'sql>(expr: &'sql Expr, calls: &mut Vec<&'sql Expr>) {
    if matches!(expr, Expr::Call { name, args } if is_aggregate(name, args)) {
        if !calls.contains(&expr) {
            calls.push(expr);
        }
        return;
    }
    for child in children(expr) {
        find_calls(child, calls);
    }
}

/// An aggregate function in a query. If two calls are equal, the function runs only once.
struct Call<'sql> {
    expr: &'sql Expr,
    aggregate: &'static Aggregate,
    args: &'sql [Expr],
    collation: Collation,
    accumulator: usize,
}

/// What a program must know about the current group.
struct Group<'a, 'sql> {
    calls: Vec<Call<'sql>>,
    /// The columns outside of aggregate functions, such as `a` in `SELECT a, count(*)`.
    columns: Vec<TableColumn>,
    /// The registers with these columns.
    rows: Vec<Scope<'a>>,
    /// The number of the function that chooses the row for the columns. Without one, they come
    /// from the first row of the group.
    chooser: Option<usize>,
    having: Option<&'sql Expr>,
}

impl<'a> Compiler<'a> {
    /// Repeats the code of `output` for each group that fulfills the condition after `HAVING`.
    ///
    /// `used` are the columns that the query reads, and `order` is the order of the groups.
    pub(super) fn for_each_group(
        &mut self,
        query: &Query,
        order: &[SortColumn],
        plan: Plan<'a, '_>,
        conditions: &[&Expr],
        used: Vec<TableColumn>,
        output: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        let group = self.group(query)?;
        if query.group_by.is_empty() {
            return self.single_group(&group, plan, conditions, output);
        }

        let sorter =
            (!plan.gives_order).then(|| self.open_sorter(order.to_vec(), Limits::default()));
        let keys = &query.group_by;
        let end = self.code.label();
        let finish = self.code.label();
        let is_open = self.code.register();
        let is_done = self.code.register();
        let body = |compiler: &mut Self, _| {
            let labels = (finish, end);
            compiler.group_row(&group, keys, order, (is_open, is_done), labels, output)
        };
        if let Some(sorter) = sorter {
            self.for_each_row(plan, conditions, |compiler, _| {
                compiler.sort_row(sorter, keys, used.len(), |compiler, start| {
                    for (column, dest) in used.iter().zip(start..) {
                        compiler.column_into(*column, dest);
                    }
                    Ok(())
                })
            })?;
            let detail = "USE TEMP B-TREE FOR GROUP BY";
            self.code.add_to_plan(detail.to_owned());
            for scope in &mut self.scopes {
                scope.row = Row::Sorted { cursor: sorter };
            }
            self.sorted_columns = used;
            self.for_each(sorter, body)?;
        } else {
            self.for_each_row(plan, conditions, body)?;
        }
        self.code.emit(Insn::JumpIf {
            reg: is_open,
            truth: false,
            or_null: true,
            target: end.address(),
        });
        self.code.load(1, is_done);
        self.code.emit(Insn::Goto {
            target: finish.address(),
        });
        self.code.place(end);
        Ok(())
    }

    /// Without `GROUP BY`, all rows are one group. It also exists if there are no rows.
    fn single_group(
        &mut self,
        group: &Group<'a, '_>,
        plan: Plan<'a, '_>,
        conditions: &[&Expr],
        output: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        let needs_first_row = group.chooser.is_none() && !group.columns.is_empty();
        let is_open = needs_first_row.then(|| self.code.register());
        self.for_each_row(plan, conditions, |compiler, _| {
            if let Some(is_open) = is_open {
                let skip = compiler.code.label();
                compiler.code.emit(Insn::JumpIf {
                    reg: is_open,
                    truth: true,
                    or_null: false,
                    target: skip.address(),
                });
                compiler.keep_columns(group);
                compiler.code.load(1, is_open);
                compiler.code.place(skip);
            }
            compiler.add_row(group)
        })?;
        let end = self.code.label();
        self.finish_group(group, end, output)?;
        self.code.place(end);
        Ok(())
    }

    /// Emits the code for one row, if the rows come in the order of the groups.
    ///
    /// ```text
    ///         calculate the key
    ///         JumpIf         jump to `start` for the first row
    ///         JumpIfCompare  jump to `step` if the key is the same
    /// finish: results of the old group, HAVING, output
    ///         JumpIf         jump to `end` after the last group
    /// start:  remember the key
    /// step:   AggStep
    /// ```
    ///
    /// The last group has no next row that ends it. So after the loop, the program sets `is_done`
    /// and jumps back to `finish`.
    fn group_row(
        &mut self,
        group: &Group<'a, '_>,
        keys: &[Expr],
        order: &[SortColumn],
        (is_open, is_done): (Reg, Reg),
        (finish, end): (Label, Label),
        output: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        let [start, step, next] = [(); 3].map(|()| self.code.label());
        let current = self.code.registers(keys.len());
        let new = self.code.registers(keys.len());
        for (key, dest) in keys.iter().zip(new..) {
            self.value_into(key, dest)?;
        }
        self.code.emit(Insn::JumpIf {
            reg: is_open,
            truth: false,
            or_null: true,
            target: start.address(),
        });
        for (i, column) in order.iter().enumerate() {
            // One difference is enough for a new group. Only the last part of the key can show
            // that there is none.
            let (op, target) = if i + 1 < keys.len() {
                (CompareOp::IsNot, finish)
            } else {
                (CompareOp::Is, step)
            };
            self.code.emit(Insn::JumpIfCompare {
                comparison: Comparison {
                    op,
                    left: new + i,
                    right: current + i,
                    affinity: Affinity::Blob,
                    collation: column.key.collation,
                },
                or_null: false,
                target: target.address(),
            });
        }

        self.code.place(finish);
        self.finish_group(group, next, output)?;
        self.code.place(next);
        self.code.emit(Insn::JumpIf {
            reg: is_done,
            truth: true,
            or_null: false,
            target: end.address(),
        });

        self.code.place(start);
        for i in 0..keys.len() {
            let (from, dest) = (new + i, current + i);
            self.code.emit(Insn::Copy { from, dest });
        }
        self.code.load(1, is_open);
        if group.chooser.is_none() {
            self.keep_columns(group);
        }
        self.code.place(step);
        self.add_row(group)
    }

    /// Finds the aggregate functions of a query, and gives out registers for a group.
    fn group<'sql>(&mut self, query: &'sql Query) -> Result<Group<'a, 'sql>> {
        let mut exprs = Vec::new();
        let mut columns = Vec::new();
        for expr in query.output() {
            find_calls(expr, &mut exprs);
            self.columns_outside_calls(expr, &mut columns);
        }
        let mut calls = Vec::new();
        for expr in exprs {
            let Expr::Call { name, args } = expr else {
                panic!("an aggregate function is a call");
            };
            let aggregate = find(name, args)?;
            let args = match args {
                Arguments::List { values, .. } => values.as_slice(),
                Arguments::Star => &[],
            };
            let collation = match args.first() {
                Some(arg) => self.collation(arg)?,
                None => None,
            };
            calls.push(Call {
                expr,
                aggregate,
                args,
                collation: collation.unwrap_or(Collation::Binary),
                accumulator: self.code.accumulator(),
            });
        }
        let mut rows = self.scopes.clone();
        for (table, scope) in rows.iter_mut().enumerate() {
            if columns.iter().any(|column| column.table == table) {
                scope.row = Row::Registers {
                    rowid: self.code.register(),
                    first: self.code.registers(scope.table.columns.len()),
                };
            }
        }
        let mut aggregates = calls.iter().map(|call| call.aggregate);
        Ok(Group {
            chooser: aggregates.rposition(Aggregate::is_from_one_row),
            calls,
            columns,
            rows,
            having: query.having.as_ref(),
        })
    }

    fn columns_outside_calls(&self, expr: &Expr, columns: &mut Vec<TableColumn>) {
        match expr {
            Expr::Call { name, args } if is_aggregate(name, args) => {}
            Expr::Column { .. } => self.used_columns(expr, columns),
            _ => {
                for child in children(expr) {
                    self.columns_outside_calls(child, columns);
                }
            }
        }
    }

    /// Copies the columns of the current row, which now belong to the group.
    fn keep_columns(&mut self, group: &Group<'a, '_>) {
        for column in &group.columns {
            let Row::Registers { rowid, first } = group.rows[column.table].row else {
                panic!("a table with such a column has registers");
            };
            let dest = match column.column {
                ColumnRef::Rowid => rowid,
                ColumnRef::Stored(column) => first + column,
            };
            self.column_into(*column, dest);
        }
    }

    /// Gives the current row to all functions.
    fn add_row(&mut self, group: &Group<'a, '_>) -> Result<()> {
        let is_needed = group.chooser.is_some() && !group.columns.is_empty();
        let improved = is_needed.then(|| self.code.register());
        for (i, call) in group.calls.iter().enumerate() {
            let start = self.code.registers(call.args.len());
            for (arg, dest) in call.args.iter().zip(start..) {
                self.value_into(arg, dest)?;
            }
            self.code.emit(Insn::AggStep {
                aggregate: call.aggregate,
                accumulator: call.accumulator,
                start,
                count: call.args.len(),
                collation: call.collation,
                improved: improved.filter(|_| group.chooser == Some(i)),
            });
        }
        if let Some(improved) = improved {
            let skip = self.code.label();
            self.code.emit(Insn::JumpIf {
                reg: improved,
                truth: false,
                or_null: false,
                target: skip.address(),
            });
            self.keep_columns(group);
            self.code.place(skip);
        }
        Ok(())
    }

    /// Calculates the results of a group, and jumps to `next` if `HAVING` refuses it.
    fn finish_group(
        &mut self,
        group: &Group<'a, '_>,
        next: Label,
        output: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        for call in &group.calls {
            let dest = self.code.register();
            self.code.emit(Insn::AggFinal {
                aggregate: call.aggregate,
                accumulator: call.accumulator,
                dest,
            });
            self.aggregates.push((call.expr.clone(), dest));
        }
        // From here on, a column means the one of the group, and not the one of the current row.
        let current_rows = mem::replace(&mut self.scopes, group.rows.clone());
        if let Some(having) = group.having {
            self.jump_if(having, false, true, next)?;
        }
        output(self, next)?;
        self.scopes = current_rows;
        self.aggregates.clear();
        Ok(())
    }
}

/// Finds an aggregate function, and checks the number of its arguments.
pub(super) fn find(name: &str, args: &Arguments) -> Result<&'static Aggregate> {
    let aggregate = Aggregate::find(&name.to_ascii_lowercase());
    let aggregate = aggregate.ok_or_else(|| Error::NoSuchFunction(name.to_owned()))?;
    let count = match args {
        Arguments::List { values, .. } => values.len(),
        Arguments::Star => 0,
    };
    if !aggregate.arg_count.contains(&count) {
        return Err(wrong_arg_count(name));
    }
    // The smallest value is the same with and without repeated values.
    if matches!(args, Arguments::List { distinct: true, .. }) && !aggregate.is_from_one_row() {
        return Err(Error::Unsupported("DISTINCT in an aggregate function"));
    }
    Ok(aggregate)
}
