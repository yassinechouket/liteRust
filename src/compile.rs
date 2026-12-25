//! Turns a syntax tree into a program for the machine.
//!
//! The compiler walks over the tree once and emits instructions on the way. A jump often goes
//! to an instruction that does not exist yet. The jump then gets a label, and the label gets its
//! address later.

mod builder;
mod change;
mod create;
mod expression;
mod table;

use builder::Builder;
use table::{ColumnRef, Table};

use crate::schema::SchemaObject;
use crate::sql::ast::{ExplainMode, Expr, ResultColumn, Select, Statement};
use crate::vdbe::{CursorId, Insn, Program, Reg};
use crate::{Error, Result};

/// Compiles a statement.
///
/// # Errors
///
/// Returns [`Error::Unsupported`] if liteRust cannot run this statement yet, and other errors if
/// a name is unknown.
pub fn compile(statement: &Statement, schema: &[SchemaObject]) -> Result<Program> {
    match statement {
        Statement::Select(select) => select_program(select, schema),
        Statement::Insert(insert) => change::insert(insert, schema),
        Statement::Update(update) => change::update(update, schema),
        Statement::Delete(delete) => change::delete(delete, schema),
        Statement::CreateTable(create) => create::create_table(create, schema),
        Statement::CreateIndex(_) | Statement::DropIndex { .. } => {
            Err(Error::Unsupported("indexes"))
        }
        Statement::DropTable { .. } => Err(Error::Unsupported("DROP TABLE")),
        Statement::Begin(_) | Statement::Commit | Statement::Rollback => Err(Error::Unsupported(
            "transactions with more than one statement",
        )),
        Statement::Explain {
            mode: ExplainMode::Bytecode,
            statement,
        } => Ok(compile(statement, schema)?.explain()),
        Statement::Explain {
            mode: ExplainMode::QueryPlan,
            ..
        } => Err(Error::Unsupported("EXPLAIN QUERY PLAN")),
    }
}

/// The state while one statement is compiled.
#[derive(Default)]
struct Compiler<'a> {
    code: Builder,
    /// The row whose columns an expression can use, if there is one.
    scope: Option<Scope<'a>>,
}

/// A row that expressions can use.
#[derive(Debug, Clone, Copy)]
struct Scope<'a> {
    table: &'a Table,
    /// The name of the table in this statement, which can be an alias.
    name: &'a str,
    row: Row,
}

/// Where the values of a row are.
#[derive(Debug, Clone, Copy)]
enum Row {
    /// The current row of a cursor.
    Cursor(CursorId),
    /// A new row that is not stored yet. The first column is in the register `first`.
    Registers { rowid: Reg, first: Reg },
}

fn check_supported(select: &Select) -> Result<()> {
    let unsupported = [
        (select.distinct, "DISTINCT"),
        (select.from.len() > 1, "a query with more than one table"),
        (!select.group_by.is_empty(), "GROUP BY"),
        (select.having.is_some(), "HAVING"),
        (!select.order_by.is_empty(), "ORDER BY"),
    ];
    match unsupported.iter().find(|(is_used, _)| *is_used) {
        Some((_, what)) => Err(Error::Unsupported(what)),
        None => Ok(()),
    }
}

/// Finds the table after `FROM`, if there is one.
fn source_table(select: &Select, schema: &[SchemaObject]) -> Result<Option<Table>> {
    check_supported(select)?;
    let from = select.from.first();
    from.map(|from| Table::find(schema, &from.name)).transpose()
}

fn select_program(select: &Select, schema: &[SchemaObject]) -> Result<Program> {
    let table = source_table(select, schema)?;
    let mut compiler = Compiler::default();
    let names = compiler.select(select, table.as_ref(), |start, count| Insn::ResultRow {
        start,
        count,
    })?;
    compiler.code.emit(Insn::Halt);
    Ok(compiler.code.finish(names))
}

/// One column of the result.
struct OutputColumn<'sql> {
    name: String,
    value: ColumnValue<'sql>,
}

enum ColumnValue<'sql> {
    Expr(&'sql Expr),
    /// A column that `*` stands for.
    Column(ColumnRef),
}

impl<'a> Compiler<'a> {
    /// Compiles a query, and returns the names of its columns.
    ///
    /// The program has this shape. The parts for `LIMIT` and `OFFSET` are only there if needed.
    /// `on_row` chooses the instruction for each row, which is usually `ResultRow`.
    ///
    /// ```text
    ///         calculate LIMIT and OFFSET
    ///         Rewind         jump to `end` if the table is empty
    /// top:    WHERE          jump to `next` if it is not true
    ///         SkipRow        jump to `next` for the first rows
    ///         read columns
    ///         on_row
    ///         CountRow       jump to `end` after the last row
    /// next:   Next           jump to `top` if there is another row
    /// end:
    /// ```
    fn select(
        &mut self,
        select: &'a Select,
        table: Option<&'a Table>,
        on_row: impl FnOnce(Reg, usize) -> Insn,
    ) -> Result<Vec<String>> {
        let next = self.code.label();
        let end = self.code.label();

        // There is no table yet, so a column in one of these is an error.
        let limit = match &select.limit {
            None => None,
            Some(limit) => {
                let counter = self.integer(limit)?;
                self.code.emit(Insn::JumpIf {
                    reg: counter,
                    truth: false,
                    or_null: false,
                    target: end.address(),
                });
                Some(counter)
            }
        };
        let offset = match &select.offset {
            None => None,
            Some(offset) => Some(self.integer(offset)?),
        };

        let top = self.code.label();
        let cursor = match (select.from.first(), table) {
            (Some(from), Some(table)) => {
                let cursor = self.code.cursor();
                let root = table.root;
                self.code.emit(Insn::OpenRead { cursor, root });
                self.code.emit(Insn::Rewind {
                    cursor,
                    if_empty: end.address(),
                });
                self.scope = Some(Scope {
                    table,
                    name: from.alias.as_ref().unwrap_or(&from.name),
                    row: Row::Cursor(cursor),
                });
                Some(cursor)
            }
            _ => None,
        };
        self.code.place(top);

        let columns = self.result_columns(&select.columns)?;
        if let Some(filter) = &select.filter {
            self.jump_if(filter, false, true, next)?;
        }
        if let Some(counter) = offset {
            self.code.emit(Insn::SkipRow {
                counter,
                target: next.address(),
            });
        }
        let start = self.code.registers(columns.len());
        for (i, column) in columns.iter().enumerate() {
            match &column.value {
                ColumnValue::Expr(expr) => self.value_into(expr, start + i)?,
                ColumnValue::Column(column) => self.column_into(*column, start + i),
            }
        }
        self.code.emit(on_row(start, columns.len()));
        if let Some(counter) = limit {
            self.code.emit(Insn::CountRow {
                counter,
                if_done: end.address(),
            });
        }

        self.code.place(next);
        if let Some(cursor) = cursor {
            self.code.emit(Insn::Next {
                cursor,
                if_more: top.address(),
            });
        }
        self.code.place(end);
        self.scope = None;
        Ok(columns.into_iter().map(|column| column.name).collect())
    }

    /// Calculates an integer into a new register, or stops with an error.
    fn integer(&mut self, expr: &Expr) -> Result<usize> {
        let reg = self.value(expr)?;
        self.code.emit(Insn::MustBeInt { reg });
        Ok(reg)
    }

    /// Replaces `*` by the columns of the table.
    fn result_columns<'sql>(
        &self,
        columns: &'sql [ResultColumn],
    ) -> Result<Vec<OutputColumn<'sql>>> {
        let mut output = Vec::new();
        for column in columns {
            match column {
                ResultColumn::Expr { expr, alias } => output.push(OutputColumn {
                    name: match alias {
                        Some(alias) => alias.clone(),
                        None => self.column_name(expr)?,
                    },
                    value: ColumnValue::Expr(expr),
                }),
                ResultColumn::AllColumns => {
                    let scope = self
                        .scope
                        .ok_or_else(|| Error::Invalid("no tables specified".to_owned()))?;
                    self.all_columns(scope.table, &mut output)?;
                }
                ResultColumn::TableColumns(name) => match self.scope {
                    Some(scope) if scope.name.eq_ignore_ascii_case(name) => {
                        self.all_columns(scope.table, &mut output)?;
                    }
                    _ => return Err(Error::NoSuchTable(name.clone())),
                },
            }
        }
        Ok(output)
    }

    fn all_columns(&self, table: &Table, output: &mut Vec<OutputColumn<'_>>) -> Result<()> {
        for column in &table.columns {
            output.push(OutputColumn {
                name: column.name.clone(),
                value: ColumnValue::Column(self.resolve(None, &column.name)?),
            });
        }
        Ok(())
    }

    /// Returns the name of a result column without `AS`.
    ///
    /// A column keeps the name from its table. SQLite uses the text of the query for all other
    /// expressions. We no longer have this text, so we print the tree.
    fn column_name(&self, expr: &Expr) -> Result<String> {
        let (Expr::Column { table, name }, Some(scope)) = (expr, self.scope) else {
            return Ok(expr.to_string());
        };
        let column = match self.resolve(table.as_deref(), name)? {
            ColumnRef::Stored(column) => Some(column),
            ColumnRef::Rowid => scope.table.rowid_column,
        };
        Ok(column
            .map_or("rowid", |column| &scope.table.columns[column].name)
            .to_owned())
    }
}
