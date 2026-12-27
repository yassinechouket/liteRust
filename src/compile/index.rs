//! What the compiler knows about an index.

use std::rc::Rc;

use super::table::{ColumnRef, Table, parse_definition};
use crate::format::page::PageNo;
use crate::schema::{ObjectKind, Schema, SchemaObject};
use crate::sql::ast::{ColumnConstraint, CreateTable, IndexedColumn, Statement, TableConstraint};
use crate::value::{Collation, KeyColumn, KeyOrder};
use crate::vdbe::Reg;
use crate::{Error, Result};

/// An index of a table.
#[derive(Debug)]
pub(super) struct Index {
    pub(super) name: String,
    pub(super) root: PageNo,
    pub(super) is_unique: bool,
    /// The columns in the order of the key. After them, each entry has the rowid.
    pub(super) columns: Vec<IndexColumn>,
    /// How many entries have the same first value on average, the same first two values, and
    /// so on. It is empty before the first `ANALYZE`.
    pub(super) matches: Vec<f64>,
}

/// One column of an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IndexColumn {
    pub(super) column: ColumnRef,
    pub(super) collation: Collation,
    pub(super) descending: bool,
}

impl IndexColumn {
    pub(super) fn order(&self) -> KeyColumn {
        KeyColumn {
            collation: self.collation,
            descending: self.descending,
        }
    }
}

impl Index {
    /// Reads all indexes of a table. The newest one comes first, as in SQLite.
    pub(super) fn all_of<'a>(
        schema: &'a Schema,
        table: &'a Table,
    ) -> impl Iterator<Item = Result<Self>> + 'a {
        let objects = schema.objects.iter().rev();
        objects
            .filter(|object| {
                object.kind == ObjectKind::Index
                    && object.table_name.eq_ignore_ascii_case(&table.name)
            })
            .map(|object| Self::new(schema, object, table))
    }

    fn new(schema: &Schema, object: &SchemaObject, table: &Table) -> Result<Self> {
        let root = object.root.ok_or(Error::Corrupt("an index has no tree"))?;
        let (is_unique, mut columns) = if let Some(sql) = &object.sql {
            let Statement::CreateIndex(create) = parse_definition(sql)? else {
                return Err(Error::Corrupt("an index has another kind of definition"));
            };
            (create.unique, key_columns(table, &create.columns)?)
        } else {
            // The index belongs to a constraint. Its name ends with the number of the constraint.
            let number = object.name.rsplit('_').next().unwrap_or_default();
            let number = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            let columns = number.and_then(|number| table.unique_keys.get(number));
            let columns = columns.ok_or(Error::Corrupt("an index has no definition"))?;
            (true, columns.clone())
        };
        for column in &mut columns {
            column.descending &= schema.has_descending;
        }
        let mut statistics = schema.statistics.iter();
        let counted = statistics.find(|counted| {
            let index = counted.index.as_deref();
            index.is_some_and(|index| index.eq_ignore_ascii_case(&object.name))
        });
        let matches = counted.map(|counted| counted.counts.iter().skip(1).copied().collect());
        Ok(Self {
            name: object.name.clone(),
            root,
            is_unique,
            columns,
            matches: matches.unwrap_or_default(),
        })
    }

    pub(super) fn order(&self) -> Rc<KeyOrder> {
        order_of(&self.columns)
    }

    /// Returns the place of a column in the entries, or `None` if the index does not have it.
    pub(super) fn position(&self, column: ColumnRef) -> Option<usize> {
        let found = self.columns.iter().position(|key| key.column == column);
        found.or((column == ColumnRef::Rowid).then_some(self.columns.len()))
    }

    /// Returns the registers for the entry of a row whose columns start at `first`.
    pub(super) fn entry(&self, rowid: Reg, first: Reg) -> Vec<Reg> {
        entry_of(&self.columns, rowid, first)
    }

    /// Returns the message for two rows with the same key.
    pub(super) fn conflict(&self, table: &Table) -> String {
        conflict_of(&self.columns, table)
    }
}

/// Returns the order of the entries in the tree at `root`, or `None` if it is a table.
pub(crate) fn key_order(schema: &Schema, root: PageNo) -> Result<Option<Rc<KeyOrder>>> {
    let mut objects = schema.objects.iter();
    let object = objects.find(|object| object.root == Some(root));
    let object = object.ok_or(Error::Corrupt("a change belongs to no table"))?;
    if object.kind == ObjectKind::Table {
        return Ok(None);
    }
    let table = Table::without_indexes(schema, &object.table_name)?;
    Ok(Some(Index::new(schema, object, &table)?.order()))
}

pub(super) fn order_of(columns: &[IndexColumn]) -> Rc<KeyOrder> {
    Rc::new(KeyOrder {
        columns: columns.iter().map(IndexColumn::order).collect(),
    })
}

pub(super) fn entry_of(columns: &[IndexColumn], rowid: Reg, first: Reg) -> Vec<Reg> {
    let columns = columns.iter().map(|key| match key.column {
        ColumnRef::Rowid => rowid,
        ColumnRef::Stored(column) => first + column,
    });
    columns.chain([rowid]).collect()
}

pub(super) fn conflict_of(columns: &[IndexColumn], table: &Table) -> String {
    let names = columns.iter().map(|key| {
        let name = table.name_of(key.column);
        format!("{}.{name}", table.name)
    });
    let names: Vec<String> = names.collect();
    format!("UNIQUE constraint failed: {}", names.join(", "))
}

/// Finds the columns of a key. Without `COLLATE`, the rule of the column counts.
pub(super) fn key_columns(table: &Table, columns: &[IndexedColumn]) -> Result<Vec<IndexColumn>> {
    let find = |indexed: &IndexedColumn| {
        // An index cannot use the names that every table has for its rowid.
        let column = table
            .column(&indexed.name)
            .ok_or_else(|| Error::NoSuchColumn(indexed.name.clone()))?;
        let collation = match &indexed.collation {
            Some(name) => Collation::from_name(name)?,
            None => table.columns[column].collation,
        };
        Ok(IndexColumn {
            column: table.reference(column),
            collation,
            descending: indexed.descending,
        })
    };
    columns.iter().map(find).collect()
}

/// Returns the keys of all `UNIQUE` and `PRIMARY KEY` constraints that need an index.
///
/// SQLite creates the indexes in this order. It skips a key that it already has, even if the
/// direction is different.
pub(super) fn unique_keys(create: &CreateTable, table: &Table) -> Result<Vec<Vec<IndexColumn>>> {
    let mut constraints = Vec::new();
    for column in &create.columns {
        for constraint in &column.constraints {
            let descending = match constraint {
                ColumnConstraint::Unique => false,
                ColumnConstraint::PrimaryKey { descending, .. } if table.rowid_column.is_none() => {
                    *descending
                }
                _ => continue,
            };
            constraints.push(vec![IndexedColumn {
                name: column.name.clone(),
                collation: None,
                descending,
            }]);
        }
    }
    for constraint in &create.constraints {
        match constraint {
            TableConstraint::Unique(columns) => constraints.push(columns.clone()),
            TableConstraint::PrimaryKey { columns, .. } if table.rowid_column.is_none() => {
                constraints.push(columns.clone());
            }
            _ => {}
        }
    }

    let mut keys: Vec<Vec<IndexColumn>> = Vec::new();
    for columns in constraints {
        let key = key_columns(table, &columns)?;
        let is_same = |other: &Vec<IndexColumn>| {
            let mut pairs = other.iter().zip(&key);
            other.len() == key.len()
                && pairs.all(|(a, b)| (a.column, a.collation) == (b.column, b.collation))
        };
        if !keys.iter().any(is_same) {
            keys.push(key);
        }
    }
    Ok(keys)
}
