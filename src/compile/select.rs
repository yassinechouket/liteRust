//! Code for `SELECT`.
//!
//! A query is a line of stations, and each row goes through all of them:
//!
//! ```text
//! FROM + WHERE ──► GROUP BY + HAVING ──► result columns ──► ORDER BY ──► OFFSET + LIMIT ──► row
//!  the loops        a sorter and           registers         a sorter
//!  of `plan`        the aggregates
//! ```
//!
//! Only the loops are always there. A sorter is not needed if the loops already give the right
//! order.

use super::aggregate::find_calls;
use super::builder::Label;
use super::expression::{children_mut, has_column};
use super::plan::OrderTerm;
use super::table::Table;
use super::{Compiler, Row, Scope, TableColumn};
use crate::schema::Schema;
use crate::sorter::SortColumn;
use crate::sql::ast::{BinaryOp, Expr, ResultColumn, Select, UnaryOp};
use crate::value::{Collation, KeyColumn};
use crate::vdbe::{CursorId, Insn, Program, Reg};
use crate::{Error, Result, Value};

/// Compiles a query.
pub(super) fn select(select: &Select, schema: &Schema) -> Result<Program> {
    let tables = source_tables(select, schema)?;
    let mut compiler = Compiler::default();
    let on_row = |start, count| Insn::ResultRow { start, count };
    let names = compiler.select(select, &tables, on_row)?;
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(names))
}

/// Finds the tables after `FROM`.
pub(super) fn source_tables(select: &Select, schema: &Schema) -> Result<Vec<Table>> {
    if select.distinct {
        return Err(Error::Unsupported("DISTINCT"));
    }
    let tables = select.from.iter();
    tables.map(|from| Table::find(schema, &from.name)).collect()
}

/// A query without short forms: there is no `*`, no alias, and no number of a column.
pub(super) struct Query {
    columns: Vec<OutputColumn>,
    /// The condition after `WHERE`, and those after `ON`.
    filters: Vec<Expr>,
    pub(super) group_by: Vec<Expr>,
    pub(super) having: Option<Expr>,
    order_by: Vec<Expr>,
    /// The rows are put into groups. Without `GROUP BY`, there is only one.
    is_grouped: bool,
}

/// One column of the result.
struct OutputColumn {
    name: String,
    /// The name comes from `AS`, so the rest of the query can use it.
    is_alias: bool,
    value: Expr,
}

impl Query {
    /// Returns the expressions that need a value for each row of the result.
    ///
    /// Their order is important for the functions `min` and `max`.
    pub(super) fn output(&self) -> impl Iterator<Item = &Expr> {
        let columns = self.columns.iter().map(|column| &column.value);
        columns.chain(&self.order_by).chain(&self.having)
    }

    /// Returns true if the groups already come in the right order.
    ///
    /// They are sorted by the terms of `GROUP BY`. A single group needs no order at all.
    fn groups_give_order(&self) -> bool {
        self.is_grouped && (self.group_by.is_empty() || self.group_by.starts_with(&self.order_by))
    }
}

/// The registers for `LIMIT` and `OFFSET`, if the query has them.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Limits {
    limit: Option<Reg>,
    offset: Option<Reg>,
}

impl<'a> Compiler<'a> {
    /// Compiles a query, and returns the names of its columns.
    ///
    /// The program has this shape. The parts for `LIMIT` and `OFFSET` are only there if needed.
    /// `on_row` chooses the instruction for each row, which is usually `ResultRow`.
    ///
    /// ```text
    ///         calculate LIMIT and OFFSET
    ///         start of the loops, see `for_each_row`
    ///         SkipRow        jump to `next` for the first rows
    ///         read columns
    ///         on_row
    ///         CountRow       jump to `end` after the last row
    /// next:   end of the loops
    /// end:
    /// ```
    ///
    /// With a sorter, the loops only fill it. Then another loop reads it, and has the
    /// instructions from `SkipRow` to `CountRow`.
    pub(super) fn select(
        &mut self,
        select: &'a Select,
        tables: &'a [Table],
        on_row: impl Fn(Reg, usize) -> Insn,
    ) -> Result<Vec<String>> {
        let end = self.code.label();

        // There is no table yet, so a column in one of these is an error.
        let mut limits = Limits::default();
        if let Some(limit) = &select.limit {
            let counter = self.integer(limit)?;
            self.code.emit(Insn::JumpIf {
                reg: counter,
                truth: false,
                or_null: false,
                target: end.address(),
            });
            limits.limit = Some(counter);
        }
        if let Some(offset) = &select.offset {
            limits.offset = Some(self.integer(offset)?);
        }

        let mut after = 0;
        for (i, (from, table)) in select.from.iter().zip(tables).enumerate() {
            if from.is_cross {
                after = i;
            }
            self.scopes.push(Scope {
                table,
                name: from.alias.as_ref().unwrap_or(&from.name),
                row: Row::Nowhere,
                after,
            });
        }
        let query = self.query(select)?;
        let mut conditions = Vec::new();
        for filter in &query.filters {
            split_conditions(filter, &mut conditions);
        }
        let mut used = Vec::new();
        for expr in query.output().chain(&query.group_by) {
            self.used_columns(expr, &mut used);
        }

        let order = self.sort_columns(&query.order_by, |i| {
            let term = &select.order_by[i];
            (term.descending, term.nulls_first)
        })?;
        let mut group_order = self.sort_columns(&query.group_by, |_| (false, None))?;
        let groups_give_order = query.groups_give_order();
        if groups_give_order {
            // The direction of a group makes no difference for `GROUP BY`.
            for (group, term) in group_order.iter_mut().zip(&order) {
                *group = *term;
            }
        }
        let wanted = if query.is_grouped {
            self.order_terms(&query.group_by, &group_order)
        } else {
            self.order_terms(&query.order_by, &order)
        };
        let plan = self.plan(&conditions, &used, &wanted)?;
        let is_sorted = if query.is_grouped {
            groups_give_order
        } else {
            plan.gives_order
        };
        let sorter = (!order.is_empty() && !is_sorted).then(|| self.open_sorter(order, limits));

        let count = query.columns.len();
        let values = |compiler: &mut Self, start: Reg| {
            let mut columns = query.columns.iter().zip(start..);
            columns.try_for_each(|(column, dest)| compiler.value_into(&column.value, dest))
        };
        let output = |compiler: &mut Self, next: Label| {
            if let Some(sorter) = sorter {
                return compiler.sort_row(sorter, &query.order_by, count, values);
            }
            // Nobody needs the values for the order now, but they can still have a mistake.
            let mut terms = query.order_by.iter();
            terms.try_for_each(|term| compiler.check_names(term))?;
            let start = compiler.start_row(limits, count, next);
            values(compiler, start)?;
            compiler.end_row(limits, on_row(start, count), end);
            Ok(())
        };
        if query.is_grouped {
            self.for_each_group(&query, &group_order, plan, &conditions, used, output)?;
        } else {
            self.for_each_row(plan, &conditions, output)?;
        }

        if let Some(sorter) = sorter {
            let detail = "USE TEMP B-TREE FOR ORDER BY";
            self.code.add_to_plan(detail.to_owned());
            self.for_each(sorter, |compiler, next| {
                let start = compiler.start_row(limits, count, next);
                for column in 0..count {
                    compiler.read_list(sorter, column, start + column);
                }
                compiler.end_row(limits, on_row(start, count), end);
                Ok(())
            })?;
        }
        self.code.place(end);
        self.scopes.clear();
        let names = query.columns.into_iter().map(|column| column.name);
        Ok(names.collect())
    }

    /// Calculates an integer into a new register, or stops with an error.
    fn integer(&mut self, expr: &Expr) -> Result<Reg> {
        let reg = self.value(expr)?;
        self.code.emit(Insn::MustBeInt { reg });
        Ok(reg)
    }

    /// Skips the row if it belongs to `OFFSET`. Returns the registers for its values.
    fn start_row(&mut self, limits: Limits, count: usize, next: Label) -> Reg {
        if let Some(counter) = limits.offset {
            self.code.emit(Insn::SkipRow {
                counter,
                target: next.address(),
            });
        }
        self.code.registers(count)
    }

    /// Hands out the row, and ends the query if it was the last one.
    fn end_row(&mut self, limits: Limits, on_row: Insn, end: Label) {
        self.code.emit(on_row);
        if let Some(counter) = limits.limit {
            self.code.emit(Insn::CountRow {
                counter,
                if_done: end.address(),
            });
        }
    }

    /// Opens an empty sorter. With `limits`, it can drop the rows that nobody will read.
    pub(super) fn open_sorter(&mut self, order: Vec<SortColumn>, limits: Limits) -> CursorId {
        let cursor = self.code.cursor();
        self.code.emit(Insn::OpenSorter {
            cursor,
            order: order.into(),
            limit: limits.limit,
            offset: limits.offset,
        });
        cursor
    }

    /// Adds a row with `count` values to a sorter. `read_values` writes them into registers.
    pub(super) fn sort_row(
        &mut self,
        cursor: CursorId,
        keys: &[Expr],
        count: usize,
        read_values: impl FnOnce(&mut Self, Reg) -> Result<()>,
    ) -> Result<()> {
        let key = self.code.registers(keys.len());
        for (i, expr) in keys.iter().enumerate() {
            self.value_into(expr, key + i)?;
        }
        let start = self.code.registers(count);
        read_values(self, start)?;
        self.code.emit(Insn::SorterInsert {
            cursor,
            key,
            key_count: keys.len(),
            start,
            count,
        });
        Ok(())
    }

    /// Returns how to sort by some expressions.
    ///
    /// `direction` returns two things for each of them: whether there is a `DESC`, and what is
    /// after `NULLS`.
    fn sort_columns(
        &self,
        terms: &[Expr],
        direction: impl Fn(usize) -> (bool, Option<bool>),
    ) -> Result<Vec<SortColumn>> {
        let sort_column = |(i, term): (usize, &Expr)| {
            let (descending, nulls_first) = direction(i);
            Ok(SortColumn {
                key: KeyColumn {
                    collation: self.collation(term)?.unwrap_or(Collation::Binary),
                    descending,
                },
                // NULL is the smallest value.
                nulls_first: nulls_first.unwrap_or(!descending),
            })
        };
        terms.iter().enumerate().map(sort_column).collect()
    }

    /// Prepares an order for the planner. A term without a column is the same for all rows.
    fn order_terms(&self, terms: &[Expr], order: &[SortColumn]) -> Vec<OrderTerm> {
        let terms = terms.iter().zip(order);
        terms
            .filter(|(term, _)| has_column(term))
            .map(|(term, &sort)| OrderTerm {
                column: self.plain_column(term),
                sort,
            })
            .collect()
    }
}

/// Splits a condition at each `AND`. All parts of it must be true.
pub(super) fn split_conditions<'sql>(condition: &'sql Expr, parts: &mut Vec<&'sql Expr>) {
    match condition {
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split_conditions(left, parts);
            split_conditions(right, parts);
        }
        _ => parts.push(condition),
    }
}

/// Names.
impl Compiler<'_> {
    /// Finds out what all names in a query mean.
    fn query(&self, select: &Select) -> Result<Query> {
        let columns = self.result_columns(&select.columns)?;
        let resolved = |expr: &Expr, aliases: &[OutputColumn]| -> Result<Expr> {
            let mut expr = expr.clone();
            self.resolve_names(&mut expr, aliases)?;
            Ok(expr)
        };

        let on = select.from.iter().filter_map(|table| table.on.as_ref());
        let filters = on
            .chain(&select.filter)
            .map(|filter| resolved(filter, &columns))
            .collect::<Result<_>>()?;

        let mut group_by = select.group_by.clone();
        for (i, term) in group_by.iter_mut().enumerate() {
            if !replace_number(term, &columns, "GROUP", i)? {
                self.resolve_names(term, &columns)?;
            }
            if first_aggregate(term).is_some() {
                let message = "aggregate functions are not allowed in the GROUP BY clause";
                return Err(Error::Invalid(message.to_owned()));
            }
        }
        let mut order_by = Vec::new();
        for (i, term) in select.order_by.iter().enumerate() {
            let mut expr = term.expr.clone();
            if !replace_alias(&mut expr, &columns)
                && !replace_number(&mut expr, &columns, "ORDER", i)?
            {
                self.resolve_names(&mut expr, &columns)?;
            }
            order_by.push(expr);
        }

        let mut values = columns.iter().map(|column| &column.value);
        let has_group = values.any(|value| first_aggregate(value).is_some());
        let is_grouped = has_group || !group_by.is_empty();
        if select.having.is_some() && !is_grouped {
            let message = "HAVING clause on a non-aggregate query";
            return Err(Error::Invalid(message.to_owned()));
        }
        if !is_grouped && let Some(name) = order_by.iter().find_map(first_aggregate) {
            return Err(Error::Invalid(format!("misuse of aggregate: {name}()")));
        }
        let having = select.having.as_ref();
        Ok(Query {
            having: having
                .map(|having| resolved(having, &columns))
                .transpose()?,
            columns,
            filters,
            group_by,
            order_by,
            is_grouped,
        })
    }

    /// Finds the result columns, and replaces each `*` by the columns of the tables.
    fn result_columns(&self, columns: &[ResultColumn]) -> Result<Vec<OutputColumn>> {
        let mut output = Vec::new();
        for column in columns {
            let wanted_table = match column {
                ResultColumn::Expr { expr, alias } => {
                    let name = match alias {
                        Some(alias) => alias.clone(),
                        None => self.column_name(expr)?,
                    };
                    let mut value = expr.clone();
                    self.resolve_names(&mut value, &[])?;
                    output.push(OutputColumn {
                        name,
                        is_alias: alias.is_some(),
                        value,
                    });
                    continue;
                }
                ResultColumn::AllColumns => None,
                ResultColumn::TableColumns(name) => Some(name),
            };
            let old_len = output.len();
            for scope in &self.scopes {
                if wanted_table.is_some_and(|name| !name.eq_ignore_ascii_case(scope.name)) {
                    continue;
                }
                for column in &scope.table.columns {
                    let found = self.resolve(Some(scope.name), &column.name)?;
                    output.push(OutputColumn {
                        name: column.name.clone(),
                        is_alias: false,
                        value: self.full_name(found),
                    });
                }
            }
            if output.len() == old_len {
                return Err(match wanted_table {
                    Some(name) => Error::NoSuchTable(name.clone()),
                    None => Error::Invalid("no tables specified".to_owned()),
                });
            }
        }
        Ok(output)
    }

    /// Returns the name of a result column without `AS`.
    ///
    /// A column keeps the name from its table. SQLite uses the text of the query for all other
    /// expressions. We no longer have this text, so we print the tree.
    fn column_name(&self, expr: &Expr) -> Result<String> {
        let Expr::Column { table, name } = expr else {
            return Ok(expr.to_string());
        };
        let TableColumn { table, column } = self.resolve(table.as_deref(), name)?;
        Ok(self.scopes[table].table.name_of(column).to_owned())
    }

    /// Returns an expression for a column that is always the same.
    ///
    /// So `a`, `A`, and `t.a` become equal, and the function for one of them is also the function
    /// for the others.
    fn full_name(&self, source: TableColumn) -> Expr {
        let scope = self.scopes[source.table];
        Expr::Column {
            table: Some(scope.name.to_owned()),
            name: scope.table.unique_name(source.column).to_owned(),
        }
    }

    /// Gives all columns their full names. An alias becomes the value of its result column.
    ///
    /// If a table has a column with the name of an alias, the column wins.
    fn resolve_names(&self, expr: &mut Expr, aliases: &[OutputColumn]) -> Result<()> {
        if let Expr::Column { table, name } = expr {
            match self.resolve(table.as_deref(), name) {
                Ok(column) => *expr = self.full_name(column),
                Err(error) => {
                    if !matches!(error, Error::NoSuchColumn(_)) || !replace_alias(expr, aliases) {
                        return Err(error);
                    }
                }
            }
            return Ok(());
        }
        let mut children = children_mut(expr).into_iter();
        children.try_for_each(|child| self.resolve_names(child, aliases))
    }
}

/// Replaces an expression that is only an alias. A `COLLATE` around it stays.
fn replace_alias(expr: &mut Expr, columns: &[OutputColumn]) -> bool {
    let expr = inside_collate(expr);
    let Expr::Column { table: None, name } = &*expr else {
        return false;
    };
    let is_name =
        |column: &&OutputColumn| column.is_alias && column.name.eq_ignore_ascii_case(name);
    let Some(column) = columns.iter().find(is_name) else {
        return false;
    };
    *expr = column.value.clone();
    true
}

/// Replaces the number of a result column, as in `ORDER BY 2`. A `COLLATE` around it stays.
///
/// The term is number `i` of the clause, and is only important for the error.
fn replace_number(
    expr: &mut Expr,
    columns: &[OutputColumn],
    clause: &str,
    i: usize,
) -> Result<bool> {
    let expr = inside_collate(expr);
    let Some(number) = small_integer(expr) else {
        return Ok(false);
    };
    let index = usize::try_from(number).ok().and_then(|n| n.checked_sub(1));
    let Some(column) = index.and_then(|index| columns.get(index)) else {
        return Err(Error::Invalid(format!(
            "{} {clause} BY term out of range - should be between 1 and {}",
            ordinal(i + 1),
            columns.len()
        )));
    };
    *expr = column.value.clone();
    Ok(true)
}

fn inside_collate(expr: &mut Expr) -> &mut Expr {
    match expr {
        Expr::Collate { value, .. } => inside_collate(value),
        other => other,
    }
}

/// Returns the number if the expression is only an integer, which can have a sign.
///
/// For SQLite, an integer with more than 32 bits is a normal expression.
fn small_integer(expr: &Expr) -> Option<i32> {
    match expr {
        Expr::Literal(Value::Integer(n)) => i32::try_from(*n).ok(),
        Expr::Unary { op, operand } => match op {
            UnaryOp::Plus => small_integer(operand),
            UnaryOp::Negate => small_integer(operand).map(i32::wrapping_neg),
            _ => None,
        },
        _ => None,
    }
}

/// Returns `1st`, `2nd`, `3rd`, `4th`, and so on.
fn ordinal(n: usize) -> String {
    let ending = match (n % 10, n % 100) {
        (_, 11..=13) => "th",
        (1, _) => "st",
        (2, _) => "nd",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{ending}")
}

/// Returns the name of the first aggregate function in an expression.
fn first_aggregate(expr: &Expr) -> Option<&str> {
    let mut calls = Vec::new();
    find_calls(expr, &mut calls);
    match calls.first() {
        Some(Expr::Call { name, .. }) => Some(name),
        _ => None,
    }
}
