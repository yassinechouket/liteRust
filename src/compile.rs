//! Turns a syntax tree into a program for the machine.
//!
//! The compiler walks over the tree once and emits instructions on the way. A jump often goes
//! to an instruction that does not exist yet. The jump then gets a label, and the label gets its
//! address later.

mod builder;
mod expression;
mod table;

use builder::Builder;
use table::Table;

use crate::schema::SchemaObject;
use crate::sql::ast::{ExplainMode, Expr, ResultColumn, Select, Statement};
use crate::vdbe::{Insn, Program};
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
        Statement::Explain {
            mode: ExplainMode::Bytecode,
            statement,
        } => Ok(compile(statement, schema)?.explain()),
        Statement::Explain {
            mode: ExplainMode::QueryPlan,
            ..
        } => Err(Error::Unsupported("EXPLAIN QUERY PLAN")),
        _ => Err(Error::Unsupported("statements that change the database")),
    }
}

/// The state while one `SELECT` is compiled.
struct Compiler<'sql> {
    code: Builder,
    /// The table after `FROM`.
    table: Option<Table>,
    /// The name of the table in this query, which can be an alias.
    table_name: &'sql str,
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

/// Compiles a query.
///
/// The program has this shape. The parts for `LIMIT` and `OFFSET` are only there if needed.
///
/// ```text
///         calculate LIMIT and OFFSET
///         Rewind         jump to `end` if the table is empty
/// top:    WHERE          jump to `next` if it is not true
///         SkipRow        jump to `next` for the first rows
///         read columns
///         ResultRow
///         CountRow       jump to `end` after the last row
/// next:   Next           jump to `top` if there is another row
/// end:    Halt
/// ```
fn select_program(select: &Select, schema: &[SchemaObject]) -> Result<Program> {
    check_supported(select)?;
    let mut compiler = Compiler {
        code: Builder::default(),
        table: None,
        table_name: "",
    };
    let next = compiler.code.label();
    let end = compiler.code.label();

    // There is no table yet, so a column in one of these is an error.
    let limit = match &select.limit {
        None => None,
        Some(limit) => {
            let counter = compiler.integer(limit)?;
            compiler.code.emit(Insn::JumpIf {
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
        Some(offset) => Some(compiler.integer(offset)?),
    };

    let top = compiler.code.label();
    if let Some(from) = select.from.first() {
        let table = Table::find(schema, &from.name)?;
        compiler.code.emit(Insn::OpenRead {
            cursor: 0,
            root: table.root,
        });
        compiler.code.emit(Insn::Rewind {
            cursor: 0,
            if_empty: end.address(),
        });
        compiler.table = Some(table);
        compiler.table_name = from.alias.as_ref().unwrap_or(&from.name);
    }
    compiler.code.place(top);

    let columns = compiler.result_columns(&select.columns)?;
    if let Some(filter) = &select.filter {
        compiler.jump_if(filter, false, true, next)?;
    }
    if let Some(counter) = offset {
        compiler.code.emit(Insn::SkipRow {
            counter,
            target: next.address(),
        });
    }
    let start = compiler.code.registers(columns.len());
    for (i, column) in columns.iter().enumerate() {
        match &column.value {
            ColumnValue::Expr(expr) => compiler.value_into(expr, start + i)?,
            ColumnValue::Column(column) => compiler.column_into(*column, start + i),
        }
    }
    compiler.code.emit(Insn::ResultRow {
        start,
        count: columns.len(),
    });
    if let Some(counter) = limit {
        compiler.code.emit(Insn::CountRow {
            counter,
            if_done: end.address(),
        });
    }

    compiler.code.place(next);
    if compiler.table.is_some() {
        compiler.code.emit(Insn::Next {
            cursor: 0,
            if_more: top.address(),
        });
    }
    compiler.code.place(end);
    compiler.code.emit(Insn::Halt);
    let names = columns.into_iter().map(|column| column.name).collect();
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
    Column(expression::ColumnRef),
}

impl Compiler<'_> {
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
                    let table = self
                        .table
                        .as_ref()
                        .ok_or_else(|| Error::Invalid("no tables specified".to_owned()))?;
                    self.all_columns(table, &mut output)?;
                }
                ResultColumn::TableColumns(name) => match &self.table {
                    Some(table) if self.table_name.eq_ignore_ascii_case(name) => {
                        self.all_columns(table, &mut output)?;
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
        let (Expr::Column { table, name }, Some(source)) = (expr, &self.table) else {
            return Ok(expr.to_string());
        };
        let column = match self.resolve(table.as_deref(), name)? {
            expression::ColumnRef::Stored(column) => Some(column),
            expression::ColumnRef::Rowid => source.rowid_column,
        };
        Ok(column
            .map_or("rowid", |column| &source.columns[column].name)
            .to_owned())
    }
}
