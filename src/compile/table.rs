//! What the compiler knows about a table.

use crate::format::page::PageNo;
use crate::schema::{OLD_SCHEMA_TABLE, ObjectKind, SCHEMA_TABLE, SchemaObject};
use crate::sql;
use crate::sql::ast::{
    ColumnConstraint, ColumnDef, CreateTable, Expr, Statement, TableConstraint, UnaryOp,
};
use crate::value::{Affinity, Collation, StrictType};
use crate::{Error, Result, Value};

/// The definition of `sqlite_schema`. SQLite has the same text in its code, because no
/// `CREATE TABLE` for it is in the file.
const SCHEMA_TABLE_SQL: &str = "CREATE TABLE sqlite_schema \
    (type TEXT, name TEXT, tbl_name TEXT, rootpage INT, sql TEXT)";

/// The names that every table has for its rowid.
const ROWID_NAMES: [&str; 3] = ["rowid", "_rowid_", "oid"];

/// What a name means in a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ColumnRef {
    Rowid,
    /// The number of the column in the table.
    Stored(usize),
}

/// A table that a statement reads or changes.
#[derive(Debug)]
pub(super) struct Table {
    /// The name from the definition.
    pub(super) name: String,
    pub(super) root: PageNo,
    pub(super) columns: Vec<Column>,
    /// The `INTEGER PRIMARY KEY` column. The key of the tree holds its value.
    pub(super) rowid_column: Option<usize>,
    /// The conditions after `CHECK`, which every row must fulfill.
    pub(super) checks: Vec<Expr>,
    pub(super) is_autoincrement: bool,
}

/// A column of a table.
#[derive(Debug)]
pub(super) struct Column {
    pub(super) name: String,
    pub(super) affinity: Affinity,
    pub(super) collation: Collation,
    /// The value for rows from before an `ALTER TABLE ... ADD COLUMN`.
    pub(super) default: Value,
    /// The value after `DEFAULT`, which a new row gets if the statement gives none.
    pub(super) default_expr: Option<Expr>,
    pub(super) is_not_null: bool,
    /// The type of a column in a `STRICT` table.
    pub(super) strict_type: Option<StrictType>,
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

    /// Finds a table whose rows a statement changes.
    pub(super) fn find_to_change(schema: &[SchemaObject], name: &str) -> Result<Self> {
        if schema
            .iter()
            .any(|object| object.kind == ObjectKind::View && object.name.eq_ignore_ascii_case(name))
        {
            let message = format!("cannot modify {name} because it is a view");
            return Err(Error::Invalid(message));
        }
        let table = Self::find(schema, name)?;
        if table.root == PageNo::FIRST {
            let message = format!("table {OLD_SCHEMA_TABLE} may not be modified");
            return Err(Error::Invalid(message));
        }
        for object in schema {
            if object.table_name.eq_ignore_ascii_case(name) {
                match object.kind {
                    ObjectKind::Index => {
                        return Err(Error::Unsupported("changing a table that has an index"));
                    }
                    ObjectKind::Trigger => {
                        return Err(Error::Unsupported("changing a table that has a trigger"));
                    }
                    ObjectKind::Table | ObjectKind::View => {}
                }
            }
        }
        Ok(table)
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

    pub(super) fn new(root: PageNo, create: &CreateTable) -> Result<Self> {
        if create.without_rowid {
            return Err(Error::Unsupported("the table is WITHOUT ROWID"));
        }
        let columns: Result<_> = create
            .columns
            .iter()
            .map(|column| Column::new(column, create.strict))
            .collect();
        let mut checks = Vec::new();
        let mut is_autoincrement = false;
        for constraint in create.columns.iter().flat_map(|column| &column.constraints) {
            match constraint {
                ColumnConstraint::Check(check) => checks.push(check.clone()),
                ColumnConstraint::PrimaryKey { autoincrement, .. } => {
                    is_autoincrement |= autoincrement;
                }
                _ => {}
            }
        }
        for constraint in &create.constraints {
            match constraint {
                TableConstraint::Check(check) => checks.push(check.clone()),
                TableConstraint::PrimaryKey { autoincrement, .. } => {
                    is_autoincrement |= autoincrement;
                }
                TableConstraint::Unique(_) => {}
            }
        }
        Ok(Self {
            name: create.name.clone(),
            root,
            columns: columns?,
            rowid_column: rowid_column(create),
            checks,
            is_autoincrement,
        })
    }

    /// Finds out what a name means. A column with the name `rowid` hides the real rowid.
    pub(super) fn resolve(&self, name: &str) -> Option<ColumnRef> {
        match self.column(name) {
            Some(column) if self.rowid_column == Some(column) => Some(ColumnRef::Rowid),
            Some(column) => Some(ColumnRef::Stored(column)),
            None => ROWID_NAMES
                .iter()
                .any(|known| known.eq_ignore_ascii_case(name))
                .then_some(ColumnRef::Rowid),
        }
    }

    fn column(&self, name: &str) -> Option<usize> {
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
///
/// Types with more words, such as `"INTEGER" TEXT`, only have an [`Affinity`].
pub(super) fn type_name(column: &ColumnDef) -> Option<&str> {
    let name = column.type_name.as_deref()?;
    let quotes = [('"', '"'), ('\'', '\''), ('`', '`'), ('[', ']')];
    let unquoted = quotes
        .iter()
        .find_map(|(open, close)| name.strip_prefix(*open)?.strip_suffix(*close));
    Some(unquoted.unwrap_or(name))
}

impl Column {
    fn new(column: &ColumnDef, is_strict: bool) -> Result<Self> {
        let strict_type = type_name(column)
            .filter(|_| is_strict)
            .and_then(StrictType::from_name);
        let affinity = match &column.type_name {
            Some(name) if strict_type != Some(StrictType::Any) => Affinity::of_type(name),
            _ => Affinity::Blob,
        };
        let mut collation = Collation::Binary;
        let mut default = Value::Null;
        let mut default_expr = None;
        let mut is_not_null = false;
        for constraint in &column.constraints {
            match constraint {
                ColumnConstraint::Collate(name) => collation = Collation::from_name(name)?,
                ColumnConstraint::Default(expr) => {
                    default = fixed_value(expr)?.with_affinity(affinity);
                    default_expr = Some(expr.clone());
                }
                ColumnConstraint::NotNull => is_not_null = true,
                _ => {}
            }
        }
        Ok(Self {
            name: column.name.clone(),
            affinity,
            collation,
            default,
            default_expr,
            is_not_null,
            strict_type,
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
