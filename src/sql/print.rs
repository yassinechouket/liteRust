//! Writes a syntax tree as SQL, with parentheses around every operator.
//!
//! The text does not depend on the strength of operators, so it shows how the parser
//! understood the original. Parsing it again gives the same tree, unless the added
//! parentheses need more levels than the parser allows.

use std::fmt::{self, Display, Formatter};

use super::ast::{
    Arguments, BinaryOp, ColumnConstraint, ColumnDef, CreateIndex, CreateTable, Delete,
    ExplainMode, Expr, FromTable, IndexedColumn, Insert, InsertSource, LikeOp, OnConflict, OrderBy,
    ResultColumn, Select, Statement, TableConstraint, TransactionMode, UnaryOp, Update,
};
use super::{AMBIGUOUS, NOT_AN_ALIAS, RESERVED, contains};
use crate::Value;

/// Writes a name, with quotes only if it needs them.
///
/// Quotes around every name would hide mistakes: SQLite reads `"abc"` as a text if there is
/// no column `abc`. For liteRust, a name in double quotes is always a name.
struct Name<'a>(&'a str);

impl Display for Name<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let name = self.0;
        let is_word = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        let is_keyword = [&RESERVED[..], &NOT_AN_ALIAS, &AMBIGUOUS]
            .iter()
            .any(|words| contains(words, name));
        if is_word && !is_keyword {
            return f.write_str(name);
        }
        write!(f, "\"{}\"", name.replace('"', "\"\""))
    }
}

/// Writes items with a comma between them.
fn list(f: &mut Formatter<'_>, items: impl IntoIterator<Item = impl Display>) -> fmt::Result {
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            f.write_str(", ")?;
        }
        item.fmt(f)?;
    }
    Ok(())
}

/// Writes a part that exists only sometimes, with the keyword before it.
fn optional(f: &mut Formatter<'_>, keyword: &str, value: Option<impl Display>) -> fmt::Result {
    match value {
        Some(value) => write!(f, " {keyword} {value}"),
        None => Ok(()),
    }
}

/// Writes these words only if the condition is true.
fn flag(f: &mut Formatter<'_>, condition: bool, words: &str) -> fmt::Result {
    f.write_str(if condition { words } else { "" })
}

impl Display for Statement {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Select(select) => select.fmt(f),
            Self::Insert(insert) => insert.fmt(f),
            Self::Update(update) => update.fmt(f),
            Self::Delete(delete) => delete.fmt(f),
            Self::CreateTable(table) => table.fmt(f),
            Self::CreateIndex(index) => index.fmt(f),
            Self::DropTable { name, if_exists } => {
                f.write_str("DROP TABLE ")?;
                flag(f, *if_exists, "IF EXISTS ")?;
                Name(name).fmt(f)
            }
            Self::DropIndex { name, if_exists } => {
                f.write_str("DROP INDEX ")?;
                flag(f, *if_exists, "IF EXISTS ")?;
                Name(name).fmt(f)
            }
            Self::Analyze => f.write_str("ANALYZE"),
            Self::Begin(mode) => f.write_str(match mode {
                TransactionMode::Deferred => "BEGIN",
                TransactionMode::Immediate => "BEGIN IMMEDIATE",
                TransactionMode::Exclusive => "BEGIN EXCLUSIVE",
                TransactionMode::Concurrent => "BEGIN CONCURRENT",
            }),
            Self::Commit => f.write_str("COMMIT"),
            Self::Rollback => f.write_str("ROLLBACK"),
            Self::Explain { mode, statement } => match mode {
                ExplainMode::Bytecode => write!(f, "EXPLAIN {statement}"),
                ExplainMode::QueryPlan => write!(f, "EXPLAIN QUERY PLAN {statement}"),
            },
        }
    }
}

impl Display for Select {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("SELECT ")?;
        flag(f, self.distinct, "DISTINCT ")?;
        list(f, &self.columns)?;
        for (i, table) in self.from.iter().enumerate() {
            f.write_str(match i {
                0 => " FROM ",
                _ if table.is_cross => " CROSS JOIN ",
                _ => " JOIN ",
            })?;
            table.fmt(f)?;
        }
        optional(f, "WHERE", self.filter.as_ref())?;
        if !self.group_by.is_empty() {
            f.write_str(" GROUP BY ")?;
            list(f, &self.group_by)?;
        }
        optional(f, "HAVING", self.having.as_ref())?;
        if !self.order_by.is_empty() {
            f.write_str(" ORDER BY ")?;
            list(f, &self.order_by)?;
        }
        optional(f, "LIMIT", self.limit.as_ref())?;
        optional(f, "OFFSET", self.offset.as_ref())
    }
}

impl Display for ResultColumn {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllColumns => f.write_str("*"),
            Self::TableColumns(table) => write!(f, "{}.*", Name(table)),
            Self::Expr { expr, alias } => {
                expr.fmt(f)?;
                optional(f, "AS", alias.as_deref().map(Name))
            }
        }
    }
}

impl Display for FromTable {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Name(&self.name).fmt(f)?;
        optional(f, "AS", self.alias.as_deref().map(Name))?;
        optional(f, "ON", self.on.as_ref())
    }
}

impl Display for OrderBy {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.expr.fmt(f)?;
        flag(f, self.descending, " DESC")?;
        flag(f, self.nulls_first == Some(true), " NULLS FIRST")?;
        flag(f, self.nulls_first == Some(false), " NULLS LAST")
    }
}

impl Display for OnConflict {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Abort => "ABORT",
            Self::Fail => "FAIL",
            Self::Ignore => "IGNORE",
            Self::Replace => "REPLACE",
            Self::Rollback => "ROLLBACK",
        })
    }
}

impl Display for Insert {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("INSERT")?;
        optional(f, "OR", self.on_conflict)?;
        write!(f, " INTO {}", Name(&self.table))?;
        if !self.columns.is_empty() {
            f.write_str("(")?;
            list(f, self.columns.iter().map(|name| Name(name)))?;
            f.write_str(")")?;
        }
        match &self.source {
            InsertSource::DefaultValues => f.write_str(" DEFAULT VALUES"),
            InsertSource::Select(select) => write!(f, " {select}"),
            InsertSource::Values(rows) => {
                f.write_str(" VALUES ")?;
                for (i, row) in rows.iter().enumerate() {
                    f.write_str(if i == 0 { "(" } else { ", (" })?;
                    list(f, row)?;
                    f.write_str(")")?;
                }
                Ok(())
            }
        }
    }
}

impl Display for Update {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("UPDATE")?;
        optional(f, "OR", self.on_conflict)?;
        write!(f, " {} SET ", Name(&self.table))?;
        for (i, (column, value)) in self.changes.iter().enumerate() {
            f.write_str(if i == 0 { "" } else { ", " })?;
            write!(f, "{} = {value}", Name(column))?;
        }
        optional(f, "WHERE", self.filter.as_ref())
    }
}

impl Display for Delete {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "DELETE FROM {}", Name(&self.table))?;
        optional(f, "WHERE", self.filter.as_ref())
    }
}

impl Display for CreateTable {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("CREATE TABLE ")?;
        flag(f, self.if_not_exists, "IF NOT EXISTS ")?;
        write!(f, "{}(", Name(&self.name))?;
        list(f, &self.columns)?;
        for constraint in &self.constraints {
            write!(f, ", {constraint}")?;
        }
        f.write_str(")")?;
        flag(f, self.without_rowid, " WITHOUT ROWID")?;
        flag(f, self.without_rowid && self.strict, ",")?;
        flag(f, self.strict, " STRICT")
    }
}

impl Display for ColumnDef {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Name(&self.name).fmt(f)?;
        if let Some(type_name) = &self.type_name {
            write!(f, " {type_name}")?;
        }
        for constraint in &self.constraints {
            write!(f, " {constraint}")?;
        }
        Ok(())
    }
}

impl Display for ColumnConstraint {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrimaryKey {
                descending,
                autoincrement,
            } => {
                f.write_str("PRIMARY KEY")?;
                flag(f, *descending, " DESC")?;
                flag(f, *autoincrement, " AUTOINCREMENT")
            }
            Self::NotNull => f.write_str("NOT NULL"),
            Self::Unique => f.write_str("UNIQUE"),
            Self::Check(condition) => write!(f, "CHECK ({condition})"),
            Self::Default(value) => write!(f, "DEFAULT ({value})"),
            Self::Collate(collation) => write!(f, "COLLATE {}", Name(collation)),
        }
    }
}

impl Display for TableConstraint {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrimaryKey {
                columns,
                autoincrement,
            } => {
                f.write_str("PRIMARY KEY (")?;
                list(f, columns)?;
                flag(f, *autoincrement, " AUTOINCREMENT")?;
                f.write_str(")")
            }
            Self::Unique(columns) => {
                f.write_str("UNIQUE (")?;
                list(f, columns)?;
                f.write_str(")")
            }
            Self::Check(condition) => write!(f, "CHECK ({condition})"),
        }
    }
}

impl Display for CreateIndex {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("CREATE ")?;
        flag(f, self.unique, "UNIQUE ")?;
        f.write_str("INDEX ")?;
        flag(f, self.if_not_exists, "IF NOT EXISTS ")?;
        write!(f, "{} ON {}(", Name(&self.name), Name(&self.table))?;
        list(f, &self.columns)?;
        f.write_str(")")
    }
}

impl Display for IndexedColumn {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Name(&self.name).fmt(f)?;
        optional(f, "COLLATE", self.collation.as_deref().map(Name))?;
        flag(f, self.descending, " DESC")
    }
}

impl Display for Expr {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            // `--` would start a comment, so a number with a minus gets parentheses.
            Self::Literal(value @ Value::Integer(i64::MIN)) => write!(f, "({value})"),
            // Only a hexadecimal number gives another negative integer without an operator.
            Self::Literal(Value::Integer(n @ ..0)) => write!(f, "{n:#x}"),
            Self::Literal(value @ Value::Real(x)) if x.is_sign_negative() => {
                write!(f, "({value})")
            }
            Self::Literal(value) => value.fmt(f),
            Self::Boolean(value) => f.write_str(if *value { "TRUE" } else { "FALSE" }),
            Self::Column { table, name } => {
                if let Some(table) = table {
                    write!(f, "{}.", Name(table))?;
                }
                Name(name).fmt(f)
            }
            Self::Unary { op, operand } => write!(f, "({op}{operand})"),
            Self::Binary { op, left, right } => write!(f, "({left} {op} {right})"),
            Self::Like {
                op,
                value,
                pattern,
                escape,
            } => {
                let op = match op {
                    LikeOp::Like => "LIKE",
                    LikeOp::Glob => "GLOB",
                };
                write!(f, "({value} {op} {pattern}")?;
                optional(f, "ESCAPE", escape.as_ref())?;
                f.write_str(")")
            }
            Self::Between { value, low, high } => write!(f, "({value} BETWEEN {low} AND {high})"),
            Self::In { value, list: items } => {
                write!(f, "({value} IN (")?;
                list(f, items)?;
                f.write_str("))")
            }
            Self::Case {
                operand,
                branches,
                otherwise,
            } => {
                f.write_str("CASE")?;
                if let Some(operand) = operand {
                    write!(f, " {operand}")?;
                }
                for (when, then) in branches {
                    write!(f, " WHEN {when} THEN {then}")?;
                }
                optional(f, "ELSE", otherwise.as_ref())?;
                f.write_str(" END")
            }
            Self::Cast { value, type_name } => write!(f, "CAST({value} AS {type_name})"),
            Self::Collate { value, collation } => {
                write!(f, "({value} COLLATE {})", Name(collation))
            }
            Self::Call { name, args } => {
                write!(f, "{}(", Name(name))?;
                match args {
                    Arguments::Star => f.write_str("*")?,
                    Arguments::List { distinct, values } => {
                        flag(f, *distinct, "DISTINCT ")?;
                        list(f, values)?;
                    }
                }
                f.write_str(")")
            }
        }
    }
}

impl Display for UnaryOp {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Negate => "-",
            Self::Plus => "+",
            Self::BitNot => "~",
            Self::Not => "NOT ",
        })
    }
}

impl Display for BinaryOp {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Or => "OR",
            Self::And => "AND",
            Self::Equal => "=",
            Self::NotEqual => "<>",
            Self::Is => "IS",
            Self::IsNot => "IS NOT",
            Self::Less => "<",
            Self::LessOrEqual => "<=",
            Self::Greater => ">",
            Self::GreaterOrEqual => ">=",
            Self::BitAnd => "&",
            Self::BitOr => "|",
            Self::ShiftLeft => "<<",
            Self::ShiftRight => ">>",
            Self::Add => "+",
            Self::Subtract => "-",
            Self::Multiply => "*",
            Self::Divide => "/",
            Self::Remainder => "%",
            Self::Concat => "||",
        })
    }
}
