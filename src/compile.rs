//! Turns a syntax tree into a program for the machine.
//!
//! The compiler walks over the tree once and emits instructions on the way. A jump often goes
//! to an instruction that does not exist yet. The jump then gets a label, and the label gets its
//! address later.

mod aggregate;
mod builder;
mod change;
mod create;
mod expression;
mod index;
mod plan;
mod select;
mod table;

use builder::Builder;
use index::Index;
pub(crate) use index::key_order;
use table::{ColumnRef, Table};

use crate::schema::Schema;
use crate::sql::ast::{ExplainMode, Expr, Statement};
use crate::vdbe::{CursorId, Program, Reg};
use crate::{Error, Result};

/// Compiles a statement.
///
/// # Errors
///
/// Returns [`Error::Unsupported`] if liteRust cannot run this statement yet, and other errors if
/// a name is unknown.
pub(crate) fn compile(statement: &Statement, schema: &Schema) -> Result<Program> {
    match statement {
        Statement::Select(select) => select::select(select, schema),
        Statement::Insert(insert) => change::insert(insert, schema),
        Statement::Update(update) => change::update(update, schema),
        Statement::Delete(delete) => change::delete(delete, schema),
        Statement::CreateTable(create) => create::create_table(create, schema),
        Statement::CreateIndex(create) => create::create_index(create, schema),
        Statement::DropIndex { name, if_exists } => create::drop_index(name, *if_exists, schema),
        Statement::Analyze => create::analyze(schema),
        Statement::DropTable { .. } => Err(Error::Unsupported("DROP TABLE")),
        Statement::Begin(_) | Statement::Commit | Statement::Rollback => {
            Err(Error::Unsupported("EXPLAIN for a transaction"))
        }
        Statement::Explain {
            mode: ExplainMode::Bytecode,
            statement,
        } => Ok(compile(statement, schema)?.explain()),
        Statement::Explain {
            mode: ExplainMode::QueryPlan,
            statement,
        } => Ok(compile(statement, schema)?.explain_plan()),
    }
}

/// The state while one statement is compiled.
#[derive(Default)]
struct Compiler<'a> {
    code: Builder,
    /// The rows whose columns an expression can use. A join has one for each table.
    scopes: Vec<Scope<'a>>,
    /// The columns in each row of the sorter for `GROUP BY`.
    sorted_columns: Vec<TableColumn>,
    /// The aggregate functions that have a result, and the registers with the results.
    aggregates: Vec<(Expr, Reg)>,
}

/// A row that expressions can use.
#[derive(Debug, Clone, Copy)]
struct Scope<'a> {
    table: &'a Table,
    /// The name of the table in this statement, which can be an alias.
    name: &'a str,
    row: Row<'a>,
    /// This many of the first tables must have their loops outside of the loop for this one.
    after: usize,
}

/// A column of one of the tables in a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TableColumn {
    /// The number of the table in the statement.
    table: usize,
    column: ColumnRef,
}

/// Where the values of a row are.
#[derive(Debug, Clone, Copy)]
enum Row<'a> {
    /// There is no row yet, but the names of its columns are known.
    Nowhere,
    /// The current row of a cursor.
    Cursor(CursorId),
    /// The current entry of an index that has all needed columns.
    Entry { cursor: CursorId, index: &'a Index },
    /// The registers with a new row, or with a row of the current group. The first column is in
    /// the register `first`.
    Registers { rowid: Reg, first: Reg },
    /// The current row of the sorter for `GROUP BY`.
    Sorted { cursor: CursorId },
}
