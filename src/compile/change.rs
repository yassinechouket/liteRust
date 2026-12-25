//! Code for `INSERT`, `UPDATE`, and `DELETE`.
//!
//! `UPDATE` and `DELETE` have two passes. The first pass only reads, and collects the rowids of
//! the right rows in a list. The second pass changes these rows. With one pass, a changed row
//! could move to a place that the scan reaches later, and the scan would change it again.

use super::builder::Label;
use super::expression::children;
use super::table::{ColumnRef, Table};
use super::{Compiler, Row, Scope, source_table};
use crate::schema::SchemaObject;
use crate::sql::ast::{Delete, Expr, Insert, InsertSource, OnConflict, Update};
use crate::value::{Affinity, Collation};
use crate::vdbe::{CompareOp, Comparison, CursorId, Insn, Program, Reg, Undo};
use crate::{Error, Result, Value};

/// The table that a statement changes, and the registers for one new row.
#[derive(Clone, Copy)]
struct Target<'a> {
    table: &'a Table,
    cursor: CursorId,
    on_conflict: OnConflict,
    rowid: Reg,
    /// The register of the first column. The others follow.
    first: Reg,
    /// The columns that an `UPDATE` changes. SQLite does not check the others again.
    changed: Option<&'a [ColumnRef]>,
}

/// What we know about the rowid of a new row.
#[derive(Clone, Copy)]
enum RowidState {
    /// No other row has it.
    Free,
    /// Another row can have it.
    Unknown,
    /// Another row can have it, unless it is equal to the rowid in this register.
    MovedFrom(Reg),
}

/// Compiles an `INSERT`.
///
/// Each row of `VALUES` has its own code. The rows of a query first go into a list, because the
/// query can read the same table that the statement changes.
pub(super) fn insert(insert: &Insert, schema: &[SchemaObject]) -> Result<Program> {
    let table = Table::find_to_change(schema, &insert.table)?;
    if table.is_autoincrement {
        return Err(Error::Unsupported("AUTOINCREMENT"));
    }
    let source = match &insert.source {
        InsertSource::Select(select) => source_table(select, schema)?,
        _ => None,
    };
    let mut compiler = Compiler::default();
    let target = compiler.open_target(&table, insert.on_conflict);
    match &insert.source {
        InsertSource::DefaultValues => {
            if !insert.columns.is_empty() {
                Compiler::places(target, insert, 0)?;
            }
            compiler.insert_row(target, &[], |_| Ok(()))?;
        }
        InsertSource::Values(rows) => {
            let places = Compiler::places(target, insert, rows[0].len())?;
            for row in rows {
                compiler.insert_row(target, &places, |compiler| {
                    let mut pairs = row.iter().zip(&places);
                    pairs.try_for_each(|(value, place)| match place {
                        Some(place) => compiler.value_into(value, *place),
                        None => compiler.check_names(value),
                    })
                })?;
            }
        }
        InsertSource::Select(select) => {
            let list = compiler.open_list();
            let columns =
                compiler.select(select, source.as_ref(), |start, count| Insn::Append {
                    cursor: list,
                    start,
                    count,
                })?;
            let places = Compiler::places(target, insert, columns.len())?;
            compiler.for_each(list, |compiler, _| {
                compiler.insert_row(target, &places, |compiler| {
                    for (column, place) in places.iter().enumerate() {
                        if let Some(place) = place {
                            compiler.read_list(list, column, *place);
                        }
                    }
                    Ok(())
                })
            })?;
        }
    }
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

/// Compiles an `UPDATE`.
pub(super) fn update(update: &Update, schema: &[SchemaObject]) -> Result<Program> {
    let table = Table::find_to_change(schema, &update.table)?;
    let mut changed = Vec::new();
    for (name, _) in &update.changes {
        let column = table.resolve(name);
        changed.push(column.ok_or_else(|| Error::NoSuchColumn(name.clone()))?);
    }

    let mut compiler = Compiler::default();
    let target = Target {
        changed: Some(&changed),
        ..compiler.open_target(&table, update.on_conflict)
    };
    let list = compiler.matching_rowids(target, update.filter.as_ref())?;
    compiler.for_each(list, |compiler, next| {
        let old_rowid = compiler.code.register();
        compiler.read_list(list, 0, old_rowid);
        // Today every row in the list still exists. With a unique index, `OR REPLACE` will be
        // able to delete one before its turn.
        compiler.code.emit(Insn::SeekRowid {
            cursor: target.cursor,
            rowid: old_rowid,
            if_missing: next.address(),
        });

        // All new values come from the old row, so `SET a = b, b = a` exchanges two values.
        compiler.scope = Some(target.scope(Row::Cursor(target.cursor)));
        for column in 0..table.columns.len() {
            // The register of the rowid column stays NULL, because the key has its value.
            let is_rowid = table.rowid_column == Some(column);
            if !is_rowid && !target.changes(ColumnRef::Stored(column)) {
                compiler.column_into(ColumnRef::Stored(column), target.first + column);
            }
        }
        for (i, (_, value)) in update.changes.iter().enumerate() {
            // For a repeated column, SQLite uses the last value.
            if changed[i + 1..].contains(&changed[i]) {
                compiler.check_names(value)?;
            } else {
                compiler.value_into(value, target.place(changed[i]))?;
            }
        }
        compiler.scope = None;

        if !target.changes(ColumnRef::Rowid) {
            compiler.code.emit(Insn::Copy {
                from: old_rowid,
                dest: target.rowid,
            });
            return compiler.store(target, RowidState::Free, next);
        }
        compiler.code.emit(Insn::MustBeInt { reg: target.rowid });
        compiler.store(target, RowidState::MovedFrom(old_rowid), next)
    })?;
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

/// Compiles a `DELETE`.
pub(super) fn delete(delete: &Delete, schema: &[SchemaObject]) -> Result<Program> {
    let table = Table::find_to_change(schema, &delete.table)?;
    let mut compiler = Compiler::default();
    let target = compiler.open_target(&table, None);
    let list = compiler.matching_rowids(target, delete.filter.as_ref())?;
    compiler.for_each(list, |compiler, _| {
        compiler.read_list(list, 0, target.rowid);
        compiler.code.emit(Insn::Delete {
            cursor: target.cursor,
            rowid: target.rowid,
            is_counted: true,
        });
        Ok(())
    })?;
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

impl<'a> Target<'a> {
    /// Returns the register for the new value of a column.
    fn place(self, column: ColumnRef) -> Reg {
        match column {
            ColumnRef::Rowid => self.rowid,
            ColumnRef::Stored(column) => self.first + column,
        }
    }

    /// Returns false if an `UPDATE` keeps the value of this column.
    fn changes(self, column: ColumnRef) -> bool {
        self.changed.is_none_or(|changed| changed.contains(&column))
    }

    /// Returns false if an `UPDATE` changes none of the columns in this condition.
    fn changes_any_in(self, condition: &Expr) -> bool {
        let column = match condition {
            Expr::Column { name, .. } => self.table.resolve(name),
            _ => None,
        };
        self.changed.is_none()
            || column.is_some_and(|column| self.changes(column))
            || children(condition)
                .into_iter()
                .any(|child| self.changes_any_in(child))
    }

    fn scope(self, row: Row) -> Scope<'a> {
        Scope {
            table: self.table,
            name: &self.table.name,
            row,
        }
    }
}

/// Parts that the statements share.
impl<'a> Compiler<'a> {
    fn open_target(&mut self, table: &'a Table, on_conflict: Option<OnConflict>) -> Target<'a> {
        let cursor = self.code.cursor();
        let root = table.root;
        self.code.emit(Insn::OpenWrite { cursor, root });
        Target {
            table,
            cursor,
            on_conflict: on_conflict.unwrap_or(OnConflict::Abort),
            rowid: self.code.register(),
            first: self.code.registers(table.columns.len()),
            changed: None,
        }
    }

    fn open_list(&mut self) -> CursorId {
        let cursor = self.code.cursor();
        self.code.emit(Insn::OpenList { cursor });
        cursor
    }

    fn read_list(&mut self, list: CursorId, column: usize, dest: Reg) {
        self.code.emit(Insn::Column {
            cursor: list,
            column,
            default: Value::Null,
            dest,
        });
    }

    /// Repeats the code of `body` for each row of a list or a table.
    ///
    /// The body can jump to its label to go on with the next row.
    fn for_each(
        &mut self,
        cursor: CursorId,
        body: impl FnOnce(&mut Self, Label) -> Result<()>,
    ) -> Result<()> {
        let top = self.code.label();
        let next = self.code.label();
        let end = self.code.label();
        self.code.emit(Insn::Rewind {
            cursor,
            if_empty: end.address(),
        });
        self.code.place(top);
        body(self, next)?;
        self.code.place(next);
        self.code.emit(Insn::Next {
            cursor,
            if_more: top.address(),
        });
        self.code.place(end);
        Ok(())
    }

    /// The first pass: collects the rowids of all rows that fulfill the condition.
    fn matching_rowids(&mut self, target: Target<'a>, filter: Option<&Expr>) -> Result<CursorId> {
        let list = self.open_list();
        self.scope = Some(target.scope(Row::Cursor(target.cursor)));
        self.for_each(target.cursor, |compiler, next| {
            if let Some(filter) = filter {
                compiler.jump_if(filter, false, true, next)?;
            }
            compiler.column_into(ColumnRef::Rowid, target.rowid);
            compiler.code.emit(Insn::Append {
                cursor: list,
                start: target.rowid,
                count: 1,
            });
            Ok(())
        })?;
        self.scope = None;
        Ok(list)
    }

    /// Returns the register for each value of an `INSERT`, or `None` if nobody needs the value.
    fn places(target: Target<'_>, insert: &Insert, count: usize) -> Result<Vec<Option<Reg>>> {
        let (table, names) = (target.table, &insert.columns);
        if names.is_empty() {
            let expected = table.columns.len();
            if count != expected {
                return Err(Error::Invalid(format!(
                    "table {} has {expected} columns but {count} values were supplied",
                    insert.table
                )));
            }
            return Ok((0..count)
                .map(|column| match table.rowid_column {
                    Some(rowid) if rowid == column => Some(target.rowid),
                    _ => Some(target.first + column),
                })
                .collect());
        }
        let mut places = Vec::new();
        for name in names {
            let column = table.resolve(name).ok_or_else(|| {
                Error::Invalid(format!("table {} has no column named {name}", insert.table))
            })?;
            let place = Some(target.place(column));
            // For a repeated column, SQLite uses the first value, but the last one for a rowid.
            let earlier = places.iter().position(|earlier| *earlier == place);
            match earlier {
                Some(earlier) if column == ColumnRef::Rowid => {
                    places[earlier] = None;
                    places.push(place);
                }
                Some(_) => places.push(None),
                None => places.push(place),
            }
        }
        if count != names.len() {
            return Err(Error::Invalid(format!(
                "{count} values for {} columns",
                names.len()
            )));
        }
        Ok(places)
    }

    /// Stores one new row. `read_values` writes the values of the statement into `places`.
    fn insert_row(
        &mut self,
        target: Target<'a>,
        places: &[Option<Reg>],
        read_values: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        read_values(self)?;
        for (i, column) in target.table.columns.iter().enumerate() {
            let place = target.first + i;
            if places.contains(&Some(place)) {
                continue;
            }
            match &column.default_expr {
                Some(default) if target.table.rowid_column != Some(i) => {
                    self.value_into(default, place)?;
                }
                // The record has NULL for the rowid column, because the key has its value.
                _ => self.code.load(Value::Null, place),
            }
        }

        let new_rowid = Insn::NewRowid {
            cursor: target.cursor,
            dest: target.rowid,
        };
        let skip = self.code.label();
        if places.contains(&Some(target.rowid)) {
            let is_given = self.code.label();
            self.code.emit(Insn::JumpIfNotNull {
                reg: target.rowid,
                target: is_given.address(),
            });
            self.code.emit(new_rowid);
            self.code.place(is_given);
            self.code.emit(Insn::MustBeInt { reg: target.rowid });
            self.store(target, RowidState::Unknown, skip)?;
        } else {
            self.code.emit(new_rowid);
            self.store(target, RowidState::Free, skip)?;
        }
        self.code.place(skip);
        Ok(())
    }

    /// Checks the rules of the table for the new row, and stores it.
    ///
    /// `OR IGNORE` jumps to `skip` if the row breaks a rule.
    fn store(&mut self, target: Target<'a>, rowid: RowidState, skip: Label) -> Result<()> {
        self.check_not_null(target, skip)?;
        // A condition must see the values as the table will hold them.
        let has_checks = !target.table.checks.is_empty();
        if has_checks {
            self.apply_types(target);
            self.check_conditions(target, skip)?;
        }
        self.check_rowid(target, rowid, skip);
        if !has_checks {
            self.apply_types(target);
        }

        for (i, column) in target.table.columns.iter().enumerate() {
            if column.affinity == Affinity::Real {
                let reg = target.first + i;
                self.code.emit(Insn::ShrinkReal { reg });
            }
        }
        if let RowidState::MovedFrom(old_rowid) = rowid {
            self.code.emit(Insn::Delete {
                cursor: target.cursor,
                rowid: old_rowid,
                is_counted: false,
            });
        }
        self.code.emit(Insn::Insert {
            cursor: target.cursor,
            rowid: target.rowid,
            start: target.first,
            count: target.table.columns.len(),
        });
        Ok(())
    }

    /// Handles a row that breaks a rule: `OR IGNORE` skips it, and all others stop.
    fn reject(&mut self, target: Target<'_>, skip: Label, message: String) {
        self.code.emit(match target.on_conflict {
            OnConflict::Ignore => Insn::Goto {
                target: skip.address(),
            },
            on_conflict => Insn::Fail {
                message,
                undo: match on_conflict {
                    OnConflict::Fail => Undo::Nothing,
                    OnConflict::Rollback => Undo::Transaction,
                    _ => Undo::Statement,
                },
            },
        });
    }

    fn check_not_null(&mut self, target: Target<'_>, skip: Label) -> Result<()> {
        for (i, column) in target.table.columns.iter().enumerate() {
            let is_rowid = target.table.rowid_column == Some(i);
            if !column.is_not_null || is_rowid || !target.changes(ColumnRef::Stored(i)) {
                continue;
            }
            let reg = target.first + i;
            let is_valid = self.code.label();
            let jump = Insn::JumpIfNotNull {
                reg,
                target: is_valid.address(),
            };
            self.code.emit(jump.clone());
            if let (OnConflict::Replace, Some(default)) = (target.on_conflict, &column.default_expr)
            {
                self.value_into(default, reg)?;
                self.code.emit(jump);
            }
            let name = format!("{}.{}", target.table.name, column.name);
            self.reject(target, skip, format!("NOT NULL constraint failed: {name}"));
            self.code.place(is_valid);
        }
        Ok(())
    }

    /// Converts the values to the types of their columns.
    fn apply_types(&mut self, target: Target<'_>) {
        let columns = &target.table.columns;
        self.code.emit(Insn::ApplyAffinity {
            start: target.first,
            affinities: columns.iter().map(|column| column.affinity).collect(),
        });
        for (i, column) in columns.iter().enumerate() {
            if let Some(strict_type) = column.strict_type {
                self.code.emit(Insn::CheckType {
                    reg: target.first + i,
                    strict_type,
                    column: format!("{}.{}", target.table.name, column.name),
                });
            }
        }
    }

    /// `CHECK`: only a false condition is an error, and NULL is not.
    fn check_conditions(&mut self, target: Target<'a>, skip: Label) -> Result<()> {
        self.scope = Some(target.scope(Row::Registers {
            rowid: target.rowid,
            first: target.first,
        }));
        let checks = target.table.checks.iter();
        for check in checks.filter(|check| target.changes_any_in(check)) {
            let is_valid = self.code.label();
            self.jump_if(check, true, true, is_valid)?;
            self.reject(target, skip, format!("CHECK constraint failed: {check}"));
            self.code.place(is_valid);
        }
        self.scope = None;
        Ok(())
    }

    /// Looks for another row with the same rowid.
    fn check_rowid(&mut self, target: Target<'_>, rowid: RowidState, skip: Label) {
        // `Insert` replaces a row with the same rowid.
        if matches!(rowid, RowidState::Free) || target.on_conflict == OnConflict::Replace {
            return;
        }
        let is_free = self.code.label();
        if let RowidState::MovedFrom(old_rowid) = rowid {
            self.code.emit(Insn::JumpIfCompare {
                comparison: Comparison {
                    op: CompareOp::Equal,
                    left: target.rowid,
                    right: old_rowid,
                    affinity: Affinity::Blob,
                    collation: Collation::Binary,
                },
                or_null: false,
                target: is_free.address(),
            });
        }
        self.code.emit(Insn::SeekRowid {
            cursor: target.cursor,
            rowid: target.rowid,
            if_missing: is_free.address(),
        });
        let Table { name, columns, .. } = target.table;
        let column = target.table.rowid_column.map(|i| columns[i].name.as_str());
        let column = column.unwrap_or("rowid");
        self.reject(
            target,
            skip,
            format!("UNIQUE constraint failed: {name}.{column}"),
        );
        self.code.place(is_free);
    }
}
