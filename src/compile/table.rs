//! What the compiler knows about a table.

use crate::format::page::PageNo;
use crate::schema::{OLD_SCHEMA_TABLE, ObjectKind, SCHEMA_TABLE, SchemaObject};
use crate::sql;
use crate::sql::ast::{
    ColumnConstraint, ColumnDef, CreateTable, Expr, Statement, TableConstraint, UnaryOp,
};
use crate::value::{Affinity, Collation};
use crate::{Error, Result, Value};

/// The definition of `sqlite_schema`. SQLite has the same text in its code, because no
/// `CREATE TABLE` for it is in the file.
const SCHEMA_TABLE_SQL: &str = "CREATE TABLE sqlite_schema \
    (type TEXT, name TEXT, tbl_name TEXT, rootpage INT, sql TEXT)";

/// A table that a query can read.
#[derive(Debug)]
pub(super) struct Table {
    pub(super) root: PageNo,
    pub(super) columns: Vec<Column>,
    /// The `INTEGER PRIMARY KEY` column. The key of the tree holds its value.
    pub(super) rowid_column: Option<usize>,
}

/// A column of a table.
#[derive(Debug)]
pub(super) struct Column {
    pub(super) name: String,
    pub(super) affinity: Affinity,
    pub(super) collation: Collation,
    /// The value for rows from before an `ALTER TABLE ... ADD COLUMN`.
    pub(super) default: Value,
}

impl Table {
    /// Finds a table by its name, and reads its columns from its `CREATE TABLE` text.
    pub(super) fn find(schema: &[SchemaObject], name: &str) -> Result<Self> {
        let is_name = |known: &str| known.eq_ignore_ascii_case(name);
        if is_name(SCHEMA_TABLE) || is_name(OLD_SCHEMA_TABLE) {
            return Self::parse(PageNo::FIRST, SCHEMA_TABLE_SQL);
        }
        let object = schema
            .iter()
            .find(|object| {
                matches!(object.kind, ObjectKind::Table | ObjectKind::View) && is_name(&object.name)
            })
            .ok_or_else(|| Error::NoSuchTable(name.to_owned()))?;
        if object.kind == ObjectKind::View {
            return Err(Error::Unsupported("views"));
        }
        let root = object
            .root
            .ok_or(Error::Unsupported("the table is virtual"))?;
        let sql = object
            .sql
            .as_deref()
            .ok_or(Error::Corrupt("a table has no CREATE TABLE text"))?;
        Self::parse(root, sql)
    }

    fn parse(root: PageNo, sql: &str) -> Result<Self> {
        // The place of a syntax error would point into this text, and not into the query.
        const UNREADABLE: Error =
            Error::Unsupported("the CREATE TABLE text of the table has a part that we cannot read");

        let statements = sql::parse(sql).map_err(|error| match error {
            Error::Syntax { .. } => UNREADABLE,
            other => other,
        })?;
        match statements.as_slice() {
            [Statement::CreateTable(create)] => Self::new(root, create),
            _ => Err(UNREADABLE),
        }
    }

    fn new(root: PageNo, create: &CreateTable) -> Result<Self> {
        if create.without_rowid {
            return Err(Error::Unsupported("the table is WITHOUT ROWID"));
        }
        let columns: Result<_> = create
            .columns
            .iter()
            .map(|column| Column::new(column, create.strict))
            .collect();
        Ok(Self {
            root,
            columns: columns?,
            rowid_column: rowid_column(create),
        })
    }

    pub(super) fn column(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
    }
}

/// Finds the column that is another name for the rowid.
///
/// Its type must be `INTEGER`, and not `INT`. The key must have only this column.
fn rowid_column(create: &CreateTable) -> Option<usize> {
    let has_right_type = |column: &ColumnDef| {
        type_name(column).is_some_and(|name| name.eq_ignore_ascii_case("INTEGER"))
    };
    let in_column = create.columns.iter().position(|column| {
        // `INTEGER PRIMARY KEY DESC` is a normal column. This was a mistake in an old version of
        // SQLite, and a correction would change the meaning of existing files.
        has_right_type(column)
            && column.constraints.iter().any(|constraint| {
                matches!(
                    constraint,
                    ColumnConstraint::PrimaryKey {
                        descending: false,
                        ..
                    }
                )
            })
    });
    let in_table = || {
        create.constraints.iter().find_map(|constraint| {
            let TableConstraint::PrimaryKey { columns, .. } = constraint else {
                return None;
            };
            let [key] = columns.as_slice() else {
                return None;
            };
            create.columns.iter().position(|column| {
                column.name.eq_ignore_ascii_case(&key.name) && has_right_type(column)
            })
        })
    };
    in_column.or_else(in_table)
}

/// Returns the type of a column without quotes, so `"INTEGER"` is the same type as `INTEGER`.
fn type_name(column: &ColumnDef) -> Option<&str> {
    let name = column.type_name.as_deref()?;
    let quotes = [('"', '"'), ('\'', '\''), ('`', '`'), ('[', ']')];
    let unquoted = quotes
        .iter()
        .find_map(|(open, close)| name.strip_prefix(*open)?.strip_suffix(*close))
        .filter(|name| !name.contains(['"', '\'', '`', '[']));
    Some(unquoted.unwrap_or(name))
}

impl Column {
    fn new(column: &ColumnDef, is_strict: bool) -> Result<Self> {
        let affinity = match type_name(column) {
            None => Affinity::Blob,
            Some(name) if is_strict && name.eq_ignore_ascii_case("ANY") => Affinity::Blob,
            Some(name) => Affinity::of_type(name),
        };
        let mut collation = Collation::Binary;
        let mut default = Value::Null;
        for constraint in &column.constraints {
            match constraint {
                ColumnConstraint::Collate(name) => collation = Collation::from_name(name)?,
                ColumnConstraint::Default(expr) => {
                    default = fixed_value(expr)?.with_affinity(affinity);
                }
                _ => {}
            }
        }
        Ok(Self {
            name: column.name.clone(),
            affinity,
            collation,
            default,
        })
    }
}

/// Calculates the simple kinds of `DEFAULT` values.
///
/// For all others the result is NULL, and nobody ever sees it: `ADD COLUMN` does not accept
/// them, so no row can be without such a column.
fn fixed_value(expr: &Expr) -> Result<Value> {
    Ok(match expr {
        Expr::Literal(value) => value.clone(),
        Expr::Boolean(truth) => Value::Integer(i64::from(*truth)),
        Expr::Unary {
            op: UnaryOp::Plus,
            operand,
        } => fixed_value(operand)?,
        Expr::Unary {
            op: UnaryOp::Negate,
            operand,
        } => match fixed_value(operand)?.to_number() {
            Value::Integer(n) => n
                .checked_neg()
                .map_or_else(|| Value::Real(-Value::Integer(n).to_real()), Value::Integer),
            Value::Real(x) => Value::Real(-x),
            other => other,
        },
        Expr::Cast { value, type_name } => {
            fixed_value(value)?.cast(Affinity::of_type(type_name))?
        }
        _ => Value::Null,
    })
}
