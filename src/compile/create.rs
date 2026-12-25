//! Code for `CREATE TABLE`.

use super::expression::children;
use super::table::{Table, type_name};
use super::{Compiler, Row, Scope};
use crate::format::page::PageNo;
use crate::schema::{ObjectKind, SchemaObject};
use crate::sql::ast::{ColumnConstraint, CreateTable, Expr, TableConstraint};
use crate::value::{StrictType, unquoted_type};
use crate::vdbe::{Insn, Program};
use crate::{Error, Result, Value};

/// SQLite has the same limit.
const MAX_COLUMNS: usize = 2000;

/// Compiles a `CREATE TABLE`.
///
/// A new table is an empty tree and a new row in `sqlite_schema`. This row has the text of the
/// statement, and every later statement reads the columns from there.
pub(super) fn create_table(create: &CreateTable, schema: &[SchemaObject]) -> Result<Program> {
    let mut compiler = Compiler::default();
    if name_is_free(create, schema)? {
        check_definition(create)?;
        let cursor = compiler.code.cursor();
        compiler.code.emit(Insn::OpenWrite {
            cursor,
            root: PageNo::FIRST,
        });
        let rowid = compiler.code.register();
        // The columns of `sqlite_schema`: type, name, tbl_name, rootpage, sql.
        let row = compiler.code.registers(5);
        compiler.code.load(Value::Text("table".to_owned()), row);
        compiler
            .code
            .load(Value::Text(create.name.clone()), row + 1);
        compiler
            .code
            .load(Value::Text(create.name.clone()), row + 2);
        compiler.code.emit(Insn::CreateTree { dest: row + 3 });
        compiler
            .code
            .load(Value::Text(create.text.clone()), row + 4);
        compiler.code.emit(Insn::NewRowid {
            cursor,
            dest: rowid,
        });
        compiler.code.emit(Insn::Insert {
            cursor,
            rowid,
            start: row,
            count: 5,
        });
        compiler.code.emit(Insn::ChangeSchema);
    }
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(Vec::new()))
}

/// Returns false if the table exists and `IF NOT EXISTS` allows that.
fn name_is_free(create: &CreateTable, schema: &[SchemaObject]) -> Result<bool> {
    let name = &create.name;
    let prefix = name.as_bytes().get(..7).unwrap_or_default();
    if prefix.eq_ignore_ascii_case(b"sqlite_") {
        let message = format!("object name reserved for internal use: {name}");
        return Err(Error::Invalid(message));
    }
    let existing = schema.iter().find(|object| {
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

/// Finds mistakes that would make the table unusable.
fn check_definition(create: &CreateTable) -> Result<()> {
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
        scope: Some(Scope {
            table: &table,
            name: &table.name,
            row: Row::Registers { rowid: 0, first: 1 },
        }),
        ..Compiler::default()
    };
    for check in &table.checks {
        compiler.check_names(check)?;
    }
    Ok(())
}

/// Accepts only one primary key, which must be the rowid. Everything else needs an index.
fn check_keys(create: &CreateTable, table: &Table) -> Result<()> {
    let columns = create.columns.iter().flat_map(|column| &column.constraints);
    let in_columns = columns
        .clone()
        .filter(|constraint| matches!(constraint, ColumnConstraint::PrimaryKey { .. }));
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
    let has_unique = columns
        .clone()
        .any(|constraint| matches!(constraint, ColumnConstraint::Unique))
        || create
            .constraints
            .iter()
            .any(|constraint| matches!(constraint, TableConstraint::Unique(_)));
    if has_unique {
        return Err(Error::Unsupported("UNIQUE, which needs an index"));
    }
    if key_count == 1 && table.rowid_column.is_none() {
        return Err(Error::Unsupported(
            "a PRIMARY KEY that is not an INTEGER, which needs an index",
        ));
    }
    Ok(())
}

fn has_column(expr: &Expr) -> bool {
    matches!(expr, Expr::Column { .. }) || children(expr).into_iter().any(has_column)
}
