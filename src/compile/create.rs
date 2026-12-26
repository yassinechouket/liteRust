//! Code for `CREATE`, `DROP`, and `ANALYZE`.

use std::rc::Rc;

use super::expression::has_column;
use super::index::{Index, IndexColumn, conflict_of, key_columns, order_of};
use super::plan::ROWID_KEY;
use super::select::Limits;
use super::table::{Table, type_name};
use super::{Compiler, Row, Scope};
use crate::format::page::PageNo;
use crate::schema::{
    OLD_SCHEMA_TABLE, ObjectKind, SAMPLES_TABLE, SCHEMA_TABLE, STATISTICS_TABLE, Schema,
};
use crate::sorter::SortColumn;
use crate::sql::ast::{
    BinaryOp, ColumnConstraint, CreateIndex, CreateTable, Expr, TableConstraint,
};
use crate::value::{KeyOrder, StrictType, unquoted_type};
use crate::vdbe::{CursorId, Insn, Program, Reg};
use crate::{Error, Result, Value};

/// SQLite has the same limit.
const MAX_COLUMNS: usize = 2000;

/// Compiles a `CREATE TABLE`.
///
/// A new table is an empty tree and a new row in `sqlite_schema`. This row has the text of the
/// statement, and every later statement reads the columns from there. Each `UNIQUE` or
/// `PRIMARY KEY` adds an index, which has no text of its own.
pub(super) fn create_table(create: &CreateTable, schema: &Schema) -> Result<Program> {
    let mut compiler = Compiler::default();
    if name_is_free(create, schema)? {
        let table = check_definition(create)?;
        let name = &create.name;
        let objects = compiler.open_schema();
        compiler.create_object(objects, "table", name, name, Some(&create.text), None);
        for (number, key) in (1..).zip(&table.unique_keys) {
            let index = format!("{AUTOMATIC_INDEX}{name}_{number}");
            compiler.create_object(objects, "index", &index, name, None, Some(order_of(key)));
        }
        compiler.code.emit(Insn::ChangeSchema);
    }
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

/// Compiles a `CREATE INDEX`: a new tree with one entry for each row that the table has now.
pub(super) fn create_index(create: &CreateIndex, schema: &Schema) -> Result<Program> {
    let mut compiler = Compiler::default();
    let table = table_to_index(create, schema)?;
    if index_name_is_free(create, schema)? {
        let key = key_columns(&table, &create.columns)?;
        if key.len() > MAX_COLUMNS {
            return Err(Error::Invalid("too many columns in index".to_owned()));
        }
        let objects = compiler.open_schema();
        let index = compiler.create_object(
            objects,
            "index",
            &create.name,
            &table.name,
            Some(&create.text),
            Some(order_of(&key)),
        );
        compiler.fill_index(index, &key, &table, create.unique)?;
        compiler.code.emit(Insn::ChangeSchema);
    }
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

/// Compiles a `DROP INDEX`. It also deletes what `ANALYZE` has counted.
pub(super) fn drop_index(name: &str, if_exists: bool, schema: &Schema) -> Result<Program> {
    let mut objects = schema.objects.iter();
    let index = objects
        .find(|object| object.kind == ObjectKind::Index && object.name.eq_ignore_ascii_case(name));
    let mut tables = Vec::new();
    let mut compiler = Compiler::default();
    if let Some(index) = index {
        if index.sql.is_none() {
            let message =
                "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped";
            return Err(Error::Invalid(message.to_owned()));
        }
        // An index can have the same name as a trigger, so the name alone is not enough.
        let is_index = Expr::Binary {
            op: BinaryOp::And,
            left: Box::new(equals("type", "index")),
            right: Box::new(equals("name", &index.name)),
        };
        tables.push((Table::find(schema, SCHEMA_TABLE)?, is_index));
        for name in [STATISTICS_TABLE, SAMPLES_TABLE] {
            if has_table(schema, name) {
                let table = Table::find_to_change(schema, name)?;
                tables.push((table, equals("idx", &index.name)));
            }
        }
        for (table, filter) in &tables {
            compiler.delete_rows(table, Some(filter), false)?;
        }
        let root = index.root.ok_or(Error::Corrupt("an index has no tree"))?;
        compiler.code.emit(Insn::DropTree { root });
        compiler.code.emit(Insn::ChangeSchema);
    } else if !if_exists {
        return Err(Error::Invalid(format!("no such index: {name}")));
    }
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

/// Compiles an `ANALYZE`, which writes one row for each index into `sqlite_stat1`.
///
/// A table without an index also has a row, but only with its number of rows.
pub(super) fn analyze(schema: &Schema) -> Result<Program> {
    let mut old = None;
    let mut tables = Vec::new();
    for object in &schema.objects {
        if object.kind == ObjectKind::Table && !is_reserved(&object.name) {
            match Table::find(schema, &object.name) {
                Ok(table) => tables.push(table),
                Err(Error::Unsupported(_)) => {}
                Err(error) => return Err(error),
            }
        }
    }
    let mut compiler = Compiler::default();
    let statistics = if has_table(schema, STATISTICS_TABLE) {
        let table = &*old.insert(Table::find_to_change(schema, STATISTICS_TABLE)?);
        compiler.delete_rows(table, None, false)?
    } else {
        let objects = compiler.open_schema();
        let (name, text) = (STATISTICS_TABLE, "CREATE TABLE sqlite_stat1(tbl,idx,stat)");
        let cursor = compiler.create_object(objects, "table", name, name, Some(text), None);
        compiler.code.emit(Insn::ChangeSchema);
        cursor
    };
    for table in &tables {
        for index in &table.indexes {
            let cursor = compiler.code.cursor();
            compiler.code.emit(Insn::OpenIndex {
                cursor,
                root: index.root,
                order: index.order(),
            });
            compiler.count(statistics, cursor, table, Some(index));
        }
        if table.indexes.is_empty() {
            let cursor = compiler.code.cursor();
            let root = table.root;
            compiler.code.emit(Insn::OpenRead { cursor, root });
            compiler.count(statistics, cursor, table, None);
        }
    }
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

impl<'a> Compiler<'a> {
    fn open_schema(&mut self) -> CursorId {
        let cursor = self.code.cursor();
        let root = PageNo::FIRST;
        self.code.emit(Insn::OpenWrite { cursor, root });
        cursor
    }

    /// Creates a tree and its row in `sqlite_schema`, and returns a cursor for the tree.
    ///
    /// The tree of an index has an order, and the tree of a table has none.
    fn create_object(
        &mut self,
        objects: CursorId,
        kind: &str,
        name: &str,
        table: &str,
        text: Option<&str>,
        order: Option<Rc<KeyOrder>>,
    ) -> CursorId {
        // The columns of `sqlite_schema`: type, name, tbl_name, rootpage, sql.
        let row = self.code.registers(5);
        self.code.load(Value::Text(kind.to_owned()), row);
        self.code.load(Value::Text(name.to_owned()), row + 1);
        self.code.load(Value::Text(table.to_owned()), row + 2);
        let cursor = self.code.cursor();
        self.code.emit(Insn::CreateTree {
            cursor,
            order,
            dest: row + 3,
        });
        let text = text.map_or(Value::Null, |text| Value::Text(text.to_owned()));
        self.code.load(text, row + 4);
        self.append_row(objects, row, 5);
        cursor
    }

    /// Adds a row to a table that has no indexes.
    fn append_row(&mut self, cursor: CursorId, start: Reg, count: usize) {
        let rowid = self.code.register();
        self.code.emit(Insn::NewRowid {
            cursor,
            dest: rowid,
        });
        self.code.emit(Insn::Insert {
            cursor,
            rowid,
            start,
            count,
            is_counted: false,
        });
    }

    /// Adds an entry for each row of the table to a new index.
    ///
    /// The entries are sorted first. Without this, each of them would need a search, and they
    /// would go to pages all over the tree.
    fn fill_index(
        &mut self,
        index: CursorId,
        key: &[IndexColumn],
        table: &'a Table,
        is_unique: bool,
    ) -> Result<()> {
        let entry: Vec<IndexColumn> = key.iter().copied().chain([ROWID_KEY]).collect();
        let order = entry.iter().map(|column| SortColumn {
            key: column.order(),
            nulls_first: !column.descending,
        });
        let sorter = self.open_sorter(order.collect(), Limits::default());
        let cursor = self.code.cursor();
        let root = table.root;
        self.code.emit(Insn::OpenRead { cursor, root });
        let first = self.code.registers(entry.len());
        self.for_each(cursor, |compiler, _| {
            let columns = entry.iter().map(|column| column.column);
            compiler.read_columns(table, cursor, columns.zip(first..));
            compiler.code.emit(Insn::SorterInsert {
                cursor: sorter,
                key: first,
                key_count: entry.len(),
                start: first,
                count: entry.len(),
            });
            Ok(())
        })?;
        self.code.emit(Insn::FillIndex {
            cursor: index,
            sorter,
            conflict: is_unique.then(|| conflict_of(key, table)),
        });
        Ok(())
    }

    /// Adds a row to `sqlite_stat1`, but not for an empty table.
    fn count(
        &mut self,
        statistics: CursorId,
        cursor: CursorId,
        table: &Table,
        index: Option<&Index>,
    ) {
        let row = self.code.registers(3);
        let is_empty = self.code.label();
        self.code.emit(Insn::Statistics {
            cursor,
            dest: row + 2,
        });
        self.code.emit(Insn::JumpIfNull {
            reg: row + 2,
            target: is_empty.address(),
        });
        self.code.load(Value::Text(table.name.clone()), row);
        let index = index.map_or(Value::Null, |index| Value::Text(index.name.clone()));
        self.code.load(index, row + 1);
        self.append_row(statistics, row, 3);
        self.code.place(is_empty);
    }
}

/// The start of the name of an index that belongs to a constraint.
const AUTOMATIC_INDEX: &str = "sqlite_autoindex_";

fn is_reserved(name: &str) -> bool {
    let prefix = name.as_bytes().get(..7).unwrap_or_default();
    prefix.eq_ignore_ascii_case(b"sqlite_")
}

fn check_not_reserved(name: &str) -> Result<()> {
    if is_reserved(name) {
        let message = format!("object name reserved for internal use: {name}");
        return Err(Error::Invalid(message));
    }
    Ok(())
}

fn has_table(schema: &Schema, name: &str) -> bool {
    let mut objects = schema.objects.iter();
    objects.any(|object| object.name.eq_ignore_ascii_case(name))
}

fn equals(column: &str, text: &str) -> Expr {
    Expr::Binary {
        op: BinaryOp::Equal,
        left: Box::new(Expr::Column {
            table: None,
            name: column.to_owned(),
        }),
        right: Box::new(Expr::Literal(Value::Text(text.to_owned()))),
    }
}

/// Finds the table of a new index.
fn table_to_index(create: &CreateIndex, schema: &Schema) -> Result<Table> {
    let name = &create.table;
    let mut objects = schema.objects.iter();
    let is_view = objects
        .any(|object| object.kind == ObjectKind::View && object.name.eq_ignore_ascii_case(name));
    if is_view {
        return Err(Error::Invalid("views may not be indexed".to_owned()));
    }
    let table = Table::find(schema, name).map_err(|error| match error {
        // SQLite adds the name of the database here, which is always `main` for us.
        Error::NoSuchTable(name) => Error::NoSuchTable(format!("main.{name}")),
        other => other,
    })?;
    if table.root == PageNo::FIRST || is_reserved(&table.name) {
        let name = if table.root == PageNo::FIRST {
            OLD_SCHEMA_TABLE
        } else {
            &table.name
        };
        return Err(Error::Invalid(format!("table {name} may not be indexed")));
    }
    Ok(table)
}

/// Returns false if the index exists and `IF NOT EXISTS` allows that.
fn index_name_is_free(create: &CreateIndex, schema: &Schema) -> Result<bool> {
    let name = &create.name;
    check_not_reserved(name)?;
    let mut objects = schema.objects.iter();
    let existing = objects.find(|object| {
        object.kind != ObjectKind::Trigger && object.name.eq_ignore_ascii_case(name)
    });
    let message = match existing.map(|object| object.kind) {
        None => return Ok(true),
        Some(ObjectKind::Index) if create.if_not_exists => return Ok(false),
        Some(ObjectKind::Index) => format!("index {name} already exists"),
        Some(_) => format!("there is already a table named {name}"),
    };
    Err(Error::Invalid(message))
}

/// Returns false if the table exists and `IF NOT EXISTS` allows that.
fn name_is_free(create: &CreateTable, schema: &Schema) -> Result<bool> {
    let name = &create.name;
    check_not_reserved(name)?;
    let mut objects = schema.objects.iter();
    let existing = objects.find(|object| {
        object.kind != ObjectKind::Trigger && object.name.eq_ignore_ascii_case(name)
    });
    let message = match existing.map(|object| object.kind) {
        None => return Ok(true),
        Some(ObjectKind::Index) => format!("there is already an index named {name}"),
        Some(_) if create.if_not_exists => return Ok(false),
        Some(ObjectKind::View) => format!("view {name} already exists"),
        Some(_) => format!("table {name} already exists"),
    };
    Err(Error::Invalid(message))
}

/// Finds mistakes that would make the table unusable, and returns the table without a tree.
fn check_definition(create: &CreateTable) -> Result<Table> {
    let invalid = |message| Err(Error::Invalid(message));
    let name = &create.name;
    if create.columns.len() > MAX_COLUMNS {
        return invalid(format!("too many columns on {name}"));
    }
    for (i, column) in create.columns.iter().enumerate() {
        let is_same = |other: &str| other.eq_ignore_ascii_case(&column.name);
        if create.columns[..i].iter().any(|other| is_same(&other.name)) {
            return invalid(format!("duplicate column name: {}", column.name));
        }
        for constraint in &column.constraints {
            if let ColumnConstraint::Default(default) = constraint
                && has_column(default)
            {
                return invalid(format!(
                    "default value of column [{}] is not constant",
                    column.name
                ));
            }
        }
        if create.strict {
            let Some(text) = &column.type_name else {
                return invalid(format!("missing datatype for {name}.{}", column.name));
            };
            if type_name(column).and_then(StrictType::from_name).is_none() {
                return invalid(format!(
                    "unknown datatype for {name}.{}: \"{}\"",
                    column.name,
                    unquoted_type(text)
                ));
            }
        }
    }

    // The tree does not exist yet, and nothing here looks at its page number.
    let table = Table::new(PageNo::FIRST, create)?;
    check_keys(create, &table)?;

    let compiler = Compiler {
        scopes: vec![Scope {
            table: &table,
            name: &table.name,
            row: Row::Registers { rowid: 0, first: 1 },
            after: 0,
        }],
        ..Compiler::default()
    };
    for check in &table.checks {
        compiler.check_names(check)?;
    }
    Ok(table)
}

/// Accepts only one primary key.
fn check_keys(create: &CreateTable, table: &Table) -> Result<()> {
    let columns = create.columns.iter().flat_map(|column| &column.constraints);
    let in_columns =
        columns.filter(|constraint| matches!(constraint, ColumnConstraint::PrimaryKey { .. }));
    let in_table = create
        .constraints
        .iter()
        .filter(|constraint| matches!(constraint, TableConstraint::PrimaryKey { .. }));
    let key_count = in_columns.count() + in_table.count();
    if key_count > 1 {
        let message = format!("table \"{}\" has more than one primary key", create.name);
        return Err(Error::Invalid(message));
    }
    if table.is_autoincrement {
        return Err(if table.rowid_column.is_some() {
            Error::Unsupported("AUTOINCREMENT")
        } else {
            let message = "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY";
            Error::Invalid(message.to_owned())
        });
    }
    Ok(())
}
