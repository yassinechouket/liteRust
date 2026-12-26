//! Code for `INSERT`, `UPDATE`, and `DELETE`.
//!
//! `UPDATE` and `DELETE` have two passes. The first pass only reads, and collects the rowids of
//! the right rows in a list. The second pass changes these rows. With one pass, a changed row
//! could move to a place that the scan reaches later, and the scan would change it again.
//!
//! Every change of a row also changes the indexes of the table. An entry has no link from its
//! row, so we find it by its key: we read the old values, and search for them in each index.

use super::builder::Label;
use super::expression::children;
use super::index::{Index, IndexColumn};
use super::select::{source_tables, split_conditions};
use super::table::{ColumnRef, Table};
use super::{Compiler, Row, Scope, TableColumn};
use crate::schema::Schema;
use crate::sql::ast::{Delete, Expr, Insert, InsertSource, OnConflict, Update};
use crate::value::{Affinity, Collation};
use crate::vdbe::{CompareOp, Comparison, CursorId, Insn, Program, Reg, Undo};
use crate::{Error, Result, Value};

/// The table that a statement changes, and the registers for one new row.
#[derive(Clone, Copy)]
struct Target<'a> {
    table: &'a Table,
    cursor: CursorId,
    /// The cursor of the first index. The others follow.
    first_index: CursorId,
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
}

/// The registers with the row that an `UPDATE` replaces.
///
/// Only the columns of the indexes have a value there, because nobody needs the others.
#[derive(Clone, Copy)]
struct OldRow {
    rowid: Reg,
    first: Reg,
}

/// Compiles an `INSERT`.
///
/// Each row of `VALUES` has its own code. The rows of a query first go into a list, because the
/// query can read the same table that the statement changes.
pub(super) fn insert(insert: &Insert, schema: &Schema) -> Result<Program> {
    let table = Table::find_to_change(schema, &insert.table)?;
    if table.is_autoincrement {
        return Err(Error::Unsupported("AUTOINCREMENT"));
    }
    let sources = match &insert.source {
        InsertSource::Select(select) => source_tables(select, schema)?,
        _ => Vec::new(),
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
            let columns = compiler.select(select, &sources, |start, count| Insn::Append {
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
pub(super) fn update(update: &Update, schema: &Schema) -> Result<Program> {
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
        let old = OldRow {
            rowid: compiler.code.register(),
            first: compiler.code.registers(table.columns.len()),
        };
        compiler.read_list(list, 0, old.rowid);
        // `OR REPLACE` can delete a row of the list before its turn.
        compiler.code.emit(Insn::SeekRowid {
            cursor: target.cursor,
            rowid: old.rowid,
            if_missing: next.address(),
        });
        let keys: Vec<IndexColumn> = target
            .changed_indexes()
            .flat_map(|(_, i)| &i.columns)
            .copied()
            .collect();
        compiler.read_row(&table, target.cursor, &keys, old.rowid, old.first);

        // All new values come from the old row, so `SET a = b, b = a` exchanges two values.
        compiler.scopes = vec![target.scope(Row::Cursor(target.cursor))];
        for column in 0..table.columns.len() {
            // The register of the rowid column stays NULL, because the key has its value.
            let is_rowid = table.rowid_column == Some(column);
            if !is_rowid && !target.changes(ColumnRef::Stored(column)) {
                compiler.target_column_into(ColumnRef::Stored(column), target.first + column);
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
        compiler.scopes.clear();

        if !target.changes(ColumnRef::Rowid) {
            compiler.code.emit(Insn::Copy {
                from: old.rowid,
                dest: target.rowid,
            });
            return compiler.store(target, Some(old), RowidState::Free, next);
        }
        compiler.code.emit(Insn::MustBeInt { reg: target.rowid });
        compiler.store(target, Some(old), RowidState::Unknown, next)
    })?;
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

/// Compiles a `DELETE`.
pub(super) fn delete(delete: &Delete, schema: &Schema) -> Result<Program> {
    let table = Table::find_to_change(schema, &delete.table)?;
    let mut compiler = Compiler::default();
    compiler.delete_rows(&table, delete.filter.as_ref(), true)?;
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

    /// Returns the indexes with their cursors, from the newest to the oldest.
    fn indexes(self) -> impl Iterator<Item = (CursorId, &'a Index)> {
        (self.first_index..).zip(&self.table.indexes)
    }

    /// Returns the indexes that need another entry for the new row.
    ///
    /// The rowid is in every entry, so a new rowid concerns all indexes.
    fn changed_indexes(self) -> impl Iterator<Item = (CursorId, &'a Index)> {
        self.indexes().filter(move |(_, index)| {
            self.changes(ColumnRef::Rowid)
                || index.columns.iter().any(|key| self.changes(key.column))
        })
    }

    fn scope(self, row: Row<'a>) -> Scope<'a> {
        Scope {
            table: self.table,
            name: &self.table.name,
            row,
            after: 0,
        }
    }
}

/// Parts that the statements share.
impl<'a> Compiler<'a> {
    fn open_target(&mut self, table: &'a Table, on_conflict: Option<OnConflict>) -> Target<'a> {
        let cursor = self.code.cursor();
        let root = table.root;
        self.code.emit(Insn::OpenWrite { cursor, root });
        for index in &table.indexes {
            let cursor = self.code.cursor();
            self.code.emit(Insn::OpenIndex {
                cursor,
                root: index.root,
                order: index.order(),
            });
        }
        Target {
            table,
            cursor,
            first_index: cursor + 1,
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

    pub(super) fn read_list(&mut self, list: CursorId, column: usize, dest: Reg) {
        self.code.emit(Insn::Column {
            cursor: list,
            column,
            default: Value::Null,
            dest,
        });
    }

    /// Reads the rowid and the columns of some keys into the registers of a whole row.
    pub(super) fn read_row(
        &mut self,
        table: &'a Table,
        cursor: CursorId,
        keys: &[IndexColumn],
        rowid: Reg,
        first: Reg,
    ) {
        let columns = (0..table.columns.len()).map(ColumnRef::Stored);
        let columns = columns.zip(first..);
        let is_used = |(column, _): &(ColumnRef, Reg)| keys.iter().any(|key| key.column == *column);
        let columns = columns.filter(is_used);
        let columns = [(ColumnRef::Rowid, rowid)].into_iter().chain(columns);
        self.read_columns(table, cursor, columns);
    }

    /// Reads columns of the current row. Each of them has its own register.
    pub(super) fn read_columns(
        &mut self,
        table: &'a Table,
        cursor: CursorId,
        columns: impl Iterator<Item = (ColumnRef, Reg)>,
    ) {
        self.scopes = vec![Scope {
            table,
            name: &table.name,
            row: Row::Cursor(cursor),
            after: 0,
        }];
        for (column, dest) in columns {
            self.target_column_into(column, dest);
        }
        self.scopes.clear();
    }

    /// Reads a column of the only table that the statement uses now.
    fn target_column_into(&mut self, column: ColumnRef, dest: Reg) {
        self.column_into(TableColumn { table: 0, column }, dest);
    }

    /// Deletes the rows that fulfill the condition, and returns the cursor of the table.
    pub(super) fn delete_rows(
        &mut self,
        table: &'a Table,
        filter: Option<&Expr>,
        is_counted: bool,
    ) -> Result<CursorId> {
        let target = self.open_target(table, None);
        let list = self.matching_rowids(target, filter)?;
        self.for_each(list, |compiler, next| {
            compiler.read_list(list, 0, target.rowid);
            if !table.indexes.is_empty() {
                compiler.code.emit(Insn::SeekRowid {
                    cursor: target.cursor,
                    rowid: target.rowid,
                    if_missing: next.address(),
                });
            }
            compiler.delete_row(target, target.rowid, is_counted);
            Ok(())
        })?;
        Ok(target.cursor)
    }

    /// Deletes a row and its entries in all indexes.
    ///
    /// If there are indexes, the cursor of the table must be on the row.
    fn delete_row(&mut self, target: Target<'a>, rowid: Reg, is_counted: bool) {
        if !target.table.indexes.is_empty() {
            let old = OldRow {
                rowid: self.code.register(),
                first: self.code.registers(target.table.columns.len()),
            };
            let keys = target.table.indexes.iter().flat_map(|index| &index.columns);
            let keys: Vec<IndexColumn> = keys.copied().collect();
            self.read_row(target.table, target.cursor, &keys, old.rowid, old.first);
            for (cursor, index) in target.indexes() {
                let entry = index.entry(old.rowid, old.first);
                self.code.emit(Insn::IndexDelete { cursor, entry });
            }
        }
        self.code.emit(Insn::Delete {
            cursor: target.cursor,
            rowid,
            is_counted,
        });
    }

    /// Repeats the code of `body` for each row of a list or a table.
    ///
    /// The body can jump to its label to go on with the next row.
    pub(super) fn for_each(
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
        self.scopes = vec![target.scope(Row::Cursor(target.cursor))];
        let mut conditions = Vec::new();
        if let Some(filter) = filter {
            split_conditions(filter, &mut conditions);
        }
        let rowid = TableColumn {
            table: 0,
            column: ColumnRef::Rowid,
        };
        let plan = self.plan(&conditions, &[rowid], &[])?;
        self.for_each_row(plan, &conditions, |compiler, _| {
            compiler.column_into(rowid, target.rowid);
            compiler.code.emit(Insn::Append {
                cursor: list,
                start: target.rowid,
                count: 1,
            });
            Ok(())
        })?;
        // An index gives the rows in its own order. The order of the table is better for the
        // second pass, because neighbours are on the same page.
        self.code.emit(Insn::SortRowids { cursor: list });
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
            self.store(target, None, RowidState::Unknown, skip)?;
        } else {
            self.code.emit(new_rowid);
            self.store(target, None, RowidState::Free, skip)?;
        }
        self.code.place(skip);
        Ok(())
    }

    /// Checks the rules of the table for the new row, and stores it.
    ///
    /// `old` is the row that it replaces. `OR IGNORE` jumps to `skip` if the row breaks a rule.
    /// All checks come before the first change, so a skipped row leaves no traces.
    fn store(
        &mut self,
        target: Target<'a>,
        old: Option<OldRow>,
        rowid: RowidState,
        skip: Label,
    ) -> Result<()> {
        self.check_not_null(target, skip)?;
        // A condition must see the values as the table will hold them.
        let has_checks = !target.table.checks.is_empty();
        if has_checks {
            self.apply_types(target);
            self.check_conditions(target, skip)?;
        }
        if let RowidState::Unknown = rowid {
            self.check_rowid(target, old, skip);
        }
        if !has_checks {
            self.apply_types(target);
        }

        for (i, column) in target.table.columns.iter().enumerate() {
            if column.affinity == Affinity::Real {
                let reg = target.first + i;
                self.code.emit(Insn::ShrinkReal { reg });
            }
        }
        self.check_unique(target, old, skip);
        if let Some(old) = old {
            for (cursor, index) in target.changed_indexes() {
                let entry = index.entry(old.rowid, old.first);
                self.code.emit(Insn::IndexDelete { cursor, entry });
            }
            if target.changes(ColumnRef::Rowid) {
                self.code.emit(Insn::Delete {
                    cursor: target.cursor,
                    rowid: old.rowid,
                    is_counted: false,
                });
            }
        }
        for (cursor, index) in target.changed_indexes() {
            let entry = index.entry(target.rowid, target.first);
            self.code.emit(Insn::IndexInsert { cursor, entry });
        }
        self.code.emit(Insn::Insert {
            cursor: target.cursor,
            rowid: target.rowid,
            start: target.first,
            count: target.table.columns.len(),
            is_counted: true,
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
        self.scopes = vec![target.scope(Row::Registers {
            rowid: target.rowid,
            first: target.first,
        })];
        let checks = target.table.checks.iter();
        for check in checks.filter(|check| target.changes_any_in(check)) {
            let is_valid = self.code.label();
            self.jump_if(check, true, true, is_valid)?;
            self.reject(target, skip, format!("CHECK constraint failed: {check}"));
            self.code.place(is_valid);
        }
        self.scopes.clear();
        Ok(())
    }

    /// Looks for another row with the same rowid.
    fn check_rowid(&mut self, target: Target<'a>, old: Option<OldRow>, skip: Label) {
        let replaces = target.on_conflict == OnConflict::Replace;
        if replaces && target.table.indexes.is_empty() {
            return; // `Insert` replaces a row with the same rowid
        }
        let is_free = self.code.label();
        self.jump_if_own_row(target.rowid, old, is_free);
        self.code.emit(Insn::SeekRowid {
            cursor: target.cursor,
            rowid: target.rowid,
            if_missing: is_free.address(),
        });
        if replaces {
            self.delete_row(target, target.rowid, false);
            self.code.place(is_free);
            return;
        }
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

    /// Looks in the unique indexes for another row with the same key.
    fn check_unique(&mut self, target: Target<'a>, old: Option<OldRow>, skip: Label) {
        let indexes = target.changed_indexes();
        for (cursor, index) in indexes.filter(|(_, index)| index.is_unique) {
            let is_free = self.code.label();
            let mut key = index.entry(target.rowid, target.first);
            key.pop(); // the rowid, which is always different
            self.code.emit(Insn::JumpIfUnique {
                cursor,
                key,
                target: is_free.address(),
            });
            let other = self.code.register();
            self.code.emit(Insn::Rowid {
                cursor,
                dest: other,
            });
            self.jump_if_own_row(other, old, is_free);
            if target.on_conflict == OnConflict::Replace {
                self.code.emit(Insn::FollowIndex {
                    index: cursor,
                    table: target.cursor,
                });
                self.delete_row(target, other, false);
            } else {
                self.reject(target, skip, index.conflict(target.table));
            }
            self.code.place(is_free);
        }
    }

    /// Jumps if a rowid is the one that the row has before an `UPDATE`.
    fn jump_if_own_row(&mut self, rowid: Reg, old: Option<OldRow>, is_own: Label) {
        if let Some(old) = old {
            self.code.emit(Insn::JumpIfCompare {
                comparison: Comparison {
                    op: CompareOp::Equal,
                    left: rowid,
                    right: old.rowid,
                    affinity: Affinity::Blob,
                    collation: Collation::Binary,
                },
                or_null: false,
                target: is_own.address(),
            });
        }
    }
}
