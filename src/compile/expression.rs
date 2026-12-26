//! Code for expressions.
//!
//! There are two ways to compile an expression. [`Compiler::value`] stores the result in a
//! register. [`Compiler::jump_if`] stores nothing and jumps, which is shorter for conditions.

use super::aggregate::{self, is_aggregate};
use super::builder::{Builder, Label};
use super::table::{ColumnRef, Table};
use super::{Compiler, Row, Scope, TableColumn};
use crate::sql::ast::{Arguments, BinaryOp, Expr, LikeOp, UnaryOp};
use crate::value::{Affinity, Collation};
use crate::vdbe::{Arithmetic, CompareOp, Comparison, Function, Insn, PatternKind, Reg};
use crate::{Error, Result, Value};

/// An operator between two operands, sorted by the code that it needs.
pub(super) enum Operator {
    Arithmetic(Arithmetic),
    Compare(CompareOp),
    And,
    Or,
}

impl From<BinaryOp> for Operator {
    fn from(op: BinaryOp) -> Self {
        match op {
            BinaryOp::Or => Self::Or,
            BinaryOp::And => Self::And,
            BinaryOp::Equal => Self::Compare(CompareOp::Equal),
            BinaryOp::NotEqual => Self::Compare(CompareOp::NotEqual),
            BinaryOp::Is => Self::Compare(CompareOp::Is),
            BinaryOp::IsNot => Self::Compare(CompareOp::IsNot),
            BinaryOp::Less => Self::Compare(CompareOp::Less),
            BinaryOp::LessOrEqual => Self::Compare(CompareOp::LessOrEqual),
            BinaryOp::Greater => Self::Compare(CompareOp::Greater),
            BinaryOp::GreaterOrEqual => Self::Compare(CompareOp::GreaterOrEqual),
            BinaryOp::BitAnd => Self::Arithmetic(Arithmetic::BitAnd),
            BinaryOp::BitOr => Self::Arithmetic(Arithmetic::BitOr),
            BinaryOp::ShiftLeft => Self::Arithmetic(Arithmetic::ShiftLeft),
            BinaryOp::ShiftRight => Self::Arithmetic(Arithmetic::ShiftRight),
            BinaryOp::Add => Self::Arithmetic(Arithmetic::Add),
            BinaryOp::Subtract => Self::Arithmetic(Arithmetic::Subtract),
            BinaryOp::Multiply => Self::Arithmetic(Arithmetic::Multiply),
            BinaryOp::Divide => Self::Arithmetic(Arithmetic::Divide),
            BinaryOp::Remainder => Self::Arithmetic(Arithmetic::Remainder),
            BinaryOp::Concat => Self::Arithmetic(Arithmetic::Concat),
        }
    }
}

impl Operator {
    /// Returns the comparison, or `None` for an operator of another kind.
    pub(super) fn comparison(op: BinaryOp) -> Option<CompareOp> {
        match Self::from(op) {
            Self::Compare(op) => Some(op),
            _ => None,
        }
    }
}

/// Jumps.
impl Compiler<'_> {
    /// Jumps if the condition is equal to `truth`. If it is NULL, `or_null` decides.
    pub(super) fn jump_if(
        &mut self,
        condition: &Expr,
        truth: bool,
        or_null: bool,
        target: Label,
    ) -> Result<()> {
        match condition {
            Expr::Unary {
                op: UnaryOp::Not,
                operand,
            } => self.jump_if(operand, !truth, or_null, target),
            Expr::Binary { op, left, right } => match Operator::from(*op) {
                Operator::And => self.jump_if_both(left, right, true, (truth, or_null), target),
                Operator::Or => self.jump_if_both(left, right, false, (truth, or_null), target),
                Operator::Compare(op) if truth_operand(op, right).is_none() => {
                    let op = if truth { op } else { op.negate() };
                    let comparison = self.comparison(op, left, right)?;
                    self.code.emit(Insn::JumpIfCompare {
                        comparison,
                        or_null,
                        target: target.address(),
                    });
                    Ok(())
                }
                _ => self.jump_if_value(condition, truth, or_null, target),
            },
            _ => self.jump_if_value(condition, truth, or_null, target),
        }
    }

    /// Calculates the value first and then tests it.
    fn jump_if_value(
        &mut self,
        condition: &Expr,
        truth: bool,
        or_null: bool,
        target: Label,
    ) -> Result<()> {
        let reg = self.value(condition)?;
        self.code.emit(Insn::JumpIf {
            reg,
            truth,
            or_null,
            target: target.address(),
        });
        Ok(())
    }

    /// Jumps for `AND` if `is_and` is true, and for `OR` if not.
    ///
    /// Both have a value that decides alone: one false is enough for `AND`, and one true is
    /// enough for `OR`. If we wait for this value, each side can jump. If we wait for the
    /// other value, the left side can only skip the right side.
    fn jump_if_both(
        &mut self,
        left: &Expr,
        right: &Expr,
        is_and: bool,
        (truth, or_null): (bool, bool),
        target: Label,
    ) -> Result<()> {
        let decides = !is_and;
        if truth == decides {
            self.jump_if(left, truth, or_null, target)?;
            return self.jump_if(right, truth, or_null, target);
        }
        let skip = self.code.label();
        self.jump_if(left, decides, !or_null, skip)?;
        self.jump_if(right, truth, or_null, target)?;
        self.code.place(skip);
        Ok(())
    }
}

/// Values.
impl Compiler<'_> {
    /// Calculates the value into a new register.
    pub(super) fn value(&mut self, expr: &Expr) -> Result<Reg> {
        let dest = self.code.register();
        self.value_into(expr, dest)?;
        Ok(dest)
    }

    /// Finds unknown names in an expression that the program never calculates.
    pub(super) fn check_names(&self, expr: &Expr) -> Result<()> {
        let mut unused = Compiler {
            code: Builder::default(),
            scopes: self.scopes.clone(),
            sorted_columns: self.sorted_columns.clone(),
            aggregates: self.aggregates.clone(),
        };
        unused.value(expr).map(|_| ())
    }

    /// Calculates the value into the register `dest`.
    pub(super) fn value_into(&mut self, expr: &Expr, dest: Reg) -> Result<()> {
        match expr {
            Expr::Literal(value) => self.code.load(value.clone(), dest),
            Expr::Boolean(truth) => self.code.load(i64::from(*truth), dest),
            Expr::Column { table, name } => {
                let column = self.resolve(table.as_deref(), name)?;
                self.column_into(column, dest);
            }
            Expr::Unary { op, operand } => self.unary_into(*op, operand, dest)?,
            Expr::Binary { op, left, right } => self.binary_into(*op, left, right, dest)?,
            Expr::Like {
                op,
                value,
                pattern,
                escape,
            } => self.like_into(*op, value, pattern, escape.as_deref(), dest)?,
            Expr::Between { value, low, high } => self.between_into(value, low, high, dest)?,
            Expr::In { value, list } => self.in_into(value, list, dest)?,
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => self.case_into(operand.as_deref(), branches, otherwise.as_deref(), dest)?,
            Expr::Cast { value, type_name } => {
                self.value_into(value, dest)?;
                let affinity = Affinity::of_type(type_name);
                self.code.emit(Insn::Cast {
                    reg: dest,
                    affinity,
                });
            }
            // This only matters for a comparison, which looks for it.
            Expr::Collate { value, .. } => self.value_into(value, dest)?,
            Expr::Call { name, args } if is_aggregate(name, args) => {
                self.aggregate_into(expr, name, args, dest)?;
            }
            Expr::Call { name, args } => self.call_into(name, args, dest)?,
        }
        Ok(())
    }

    /// Copies the result of an aggregate function for the current group.
    fn aggregate_into(
        &mut self,
        call: &Expr,
        name: &str,
        args: &Arguments,
        dest: Reg,
    ) -> Result<()> {
        let mut known = self.aggregates.iter();
        if let Some(&(_, from)) = known.find(|(known, _)| known == call) {
            self.code.emit(Insn::Copy { from, dest });
            return Ok(());
        }
        // There is no group here, for example in `WHERE`, or inside of another aggregate function.
        aggregate::find(name, args)?;
        let message = format!("misuse of aggregate function {name}()");
        Err(Error::Invalid(message))
    }

    /// Reads a column of a current row.
    pub(super) fn column_into(&mut self, source: TableColumn, dest: Reg) {
        let TableColumn { table, column } = source;
        let scope = self.scopes[table];
        let affinity = scope.table.affinity_of(column);
        let cursor = match scope.row {
            Row::Nowhere => panic!("there is no row to read"),
            Row::Cursor(cursor) => cursor,
            Row::Sorted { cursor } => {
                let mut columns = self.sorted_columns.iter();
                let column = columns.position(|known| *known == source);
                // The value was already converted before the sort.
                return self.code.emit(Insn::Column {
                    cursor,
                    column: column.expect("the sorter has all used columns"),
                    default: Value::Null,
                    dest,
                });
            }
            Row::Entry { cursor, index } => {
                let column = index.position(column);
                self.code.emit(Insn::Column {
                    cursor,
                    column: column.expect("a covering index has all columns"),
                    default: Value::Null,
                    dest,
                });
                if affinity == Affinity::Real {
                    self.code.emit(Insn::RealAffinity { reg: dest });
                }
                return;
            }
            Row::Registers { rowid, first } => {
                let from = match column {
                    ColumnRef::Rowid => rowid,
                    ColumnRef::Stored(column) => first + column,
                };
                return self.code.emit(Insn::Copy { from, dest });
            }
        };
        let ColumnRef::Stored(column) = column else {
            return self.code.emit(Insn::Rowid { cursor, dest });
        };
        let default = scope.table.columns[column].default.clone();
        self.code.emit(Insn::Column {
            cursor,
            column,
            default,
            dest,
        });
        if affinity == Affinity::Real {
            self.code.emit(Insn::RealAffinity { reg: dest });
        }
    }

    fn unary_into(&mut self, op: UnaryOp, operand: &Expr, dest: Reg) -> Result<()> {
        match (op, operand) {
            (UnaryOp::Plus, _) => return self.value_into(operand, dest),
            (UnaryOp::Negate, Expr::Literal(Value::Integer(n))) if *n != i64::MIN => {
                self.code.load(-n, dest);
            }
            // This also keeps the sign of -0.0.
            (UnaryOp::Negate, Expr::Literal(Value::Real(x))) => {
                self.code.load(Value::Real(-x), dest);
            }
            (UnaryOp::Negate, _) => {
                // -x is the same as 0 - x, so the machine needs no instruction for it.
                let left = self.code.register();
                self.code.load(0, left);
                let right = self.value(operand)?;
                self.code.emit(Insn::Arithmetic {
                    op: Arithmetic::Subtract,
                    left,
                    right,
                    dest,
                });
            }
            (UnaryOp::BitNot, _) => {
                let from = self.value(operand)?;
                self.code.emit(Insn::BitNot { from, dest });
            }
            (UnaryOp::Not, _) => {
                let from = self.value(operand)?;
                self.code.emit(Insn::Not { from, dest });
            }
        }
        Ok(())
    }

    fn binary_into(&mut self, op: BinaryOp, left: &Expr, right: &Expr, dest: Reg) -> Result<()> {
        match Operator::from(op) {
            Operator::Arithmetic(op) => {
                let left = self.value(left)?;
                let right = self.value(right)?;
                self.code.emit(Insn::Arithmetic {
                    op,
                    left,
                    right,
                    dest,
                });
            }
            Operator::Compare(op) => {
                if let Some(truth) = truth_operand(op, right) {
                    let from = self.value(left)?;
                    self.code.emit(Insn::IsTruth { from, truth, dest });
                    if op == CompareOp::IsNot {
                        self.code.emit(Insn::Not { from: dest, dest });
                    }
                } else {
                    let comparison = self.comparison(op, left, right)?;
                    self.code.emit(Insn::Compare { comparison, dest });
                }
            }
            Operator::And | Operator::Or => {
                let is_and = matches!(op, BinaryOp::And);
                let end = self.code.label();
                let left = self.value(left)?;
                // Skip the right side if the left side decides alone.
                self.code.load(i64::from(!is_and), dest);
                self.code.emit(Insn::JumpIf {
                    reg: left,
                    truth: !is_and,
                    or_null: false,
                    target: end.address(),
                });
                let right = self.value(right)?;
                self.code.emit(if is_and {
                    Insn::And { left, right, dest }
                } else {
                    Insn::Or { left, right, dest }
                });
                self.code.place(end);
            }
        }
        Ok(())
    }

    fn like_into(
        &mut self,
        op: LikeOp,
        value: &Expr,
        pattern: &Expr,
        escape: Option<&Expr>,
        dest: Reg,
    ) -> Result<()> {
        let kind = match op {
            LikeOp::Like => PatternKind::Like,
            LikeOp::Glob => PatternKind::Glob,
        };
        let value = self.value(value)?;
        let pattern = self.value(pattern)?;
        let escape = escape.map(|escape| self.value(escape)).transpose()?;
        self.code.emit(Insn::Like {
            kind,
            value,
            pattern,
            escape,
            dest,
        });
        Ok(())
    }

    /// `value >= low AND value <= high`, but `value` is calculated only once.
    fn between_into(&mut self, value: &Expr, low: &Expr, high: &Expr, dest: Reg) -> Result<()> {
        let value_reg = self.value(value)?;
        let mut sides = [0; 2];
        let ops = [CompareOp::GreaterOrEqual, CompareOp::LessOrEqual];
        for ((side, limit), op) in sides.iter_mut().zip([low, high]).zip(ops) {
            let right = self.value(limit)?;
            let comparison = self.comparison_of(op, (value, value_reg), (limit, right))?;
            *side = self.code.register();
            self.code.emit(Insn::Compare {
                comparison,
                dest: *side,
            });
        }
        let [left, right] = sides;
        self.code.emit(Insn::And { left, right, dest });
        Ok(())
    }

    /// `value = a OR value = b OR ...`, which also gives the right answer for NULL.
    ///
    /// Only the affinity and the collation of `value` count, and not those of the list.
    fn in_into(&mut self, value: &Expr, list: &[Expr], dest: Reg) -> Result<()> {
        let left = self.value(value)?;
        let affinity = self.affinity(value)?.unwrap_or(Affinity::Blob);
        let collation = self.collation(value)?.unwrap_or(Collation::Binary);
        let end = self.code.label();
        self.code.load(0, dest);
        for entry in list {
            let right = self.value(entry)?;
            let is_equal = self.code.register();
            let comparison = Comparison {
                op: CompareOp::Equal,
                left,
                right,
                affinity,
                collation,
            };
            self.code.emit(Insn::Compare {
                comparison,
                dest: is_equal,
            });
            self.code.emit(Insn::Or {
                left: dest,
                right: is_equal,
                dest,
            });
            self.code.emit(Insn::JumpIf {
                reg: dest,
                truth: true,
                or_null: false,
                target: end.address(),
            });
        }
        self.code.place(end);
        Ok(())
    }

    fn case_into(
        &mut self,
        operand: Option<&Expr>,
        branches: &[(Expr, Expr)],
        otherwise: Option<&Expr>,
        dest: Reg,
    ) -> Result<()> {
        let operand = match operand {
            Some(operand) => Some((operand, self.value(operand)?)),
            None => None,
        };
        let end = self.code.label();
        for (when, then) in branches {
            let next = self.code.label();
            match operand {
                None => self.jump_if(when, false, true, next)?,
                Some(operand) => {
                    let right = self.value(when)?;
                    let comparison =
                        self.comparison_of(CompareOp::NotEqual, operand, (when, right))?;
                    self.code.emit(Insn::JumpIfCompare {
                        comparison,
                        or_null: true,
                        target: next.address(),
                    });
                }
            }
            self.value_into(then, dest)?;
            self.code.emit(Insn::Goto {
                target: end.address(),
            });
            self.code.place(next);
        }
        match otherwise {
            Some(otherwise) => self.value_into(otherwise, dest)?,
            None => self.code.load(Value::Null, dest),
        }
        self.code.place(end);
        Ok(())
    }

    fn call_into(&mut self, name: &str, args: &Arguments, dest: Reg) -> Result<()> {
        let lower_name = name.to_ascii_lowercase();
        let lower_name = lower_name.as_str();
        let args = match args {
            Arguments::List { values, .. } => values.as_slice(),
            Arguments::Star => &[],
        };
        let wrong_count = || Err(wrong_arg_count(name));
        match lower_name {
            "coalesce" | "if" | "iif" if args.len() < 2 => wrong_count(),
            "ifnull" if args.len() != 2 => wrong_count(),
            "coalesce" | "ifnull" => self.first_not_null_into(args, dest),
            "if" | "iif" => {
                // `iif(a, b, c)` is `CASE WHEN a THEN b ELSE c END`.
                let (pairs, rest) = args.as_chunks::<2>();
                let branches: Vec<_> = pairs
                    .iter()
                    .map(|[when, then]| (when.clone(), then.clone()))
                    .collect();
                self.case_into(None, &branches, rest.first(), dest)
            }
            _ => {
                let function = Function::find(lower_name)
                    .ok_or_else(|| Error::NoSuchFunction(name.to_owned()))?;
                if !function.arg_count.contains(&args.len()) {
                    return wrong_count();
                }
                let start = self.code.registers(args.len());
                let mut collation = None;
                for (i, arg) in args.iter().enumerate() {
                    self.value_into(arg, start + i)?;
                    if collation.is_none() {
                        collation = self.collation(arg)?;
                    }
                }
                self.code.emit(Insn::Call {
                    function,
                    collation: collation.unwrap_or(Collation::Binary),
                    start,
                    count: args.len(),
                    dest,
                });
                Ok(())
            }
        }
    }

    fn first_not_null_into(&mut self, args: &[Expr], dest: Reg) -> Result<()> {
        let end = self.code.label();
        for (i, arg) in args.iter().enumerate() {
            self.value_into(arg, dest)?;
            if i + 1 < args.len() {
                self.code.emit(Insn::JumpIfNotNull {
                    reg: dest,
                    target: end.address(),
                });
            }
        }
        self.code.place(end);
        Ok(())
    }
}

/// How to compare.
impl Compiler<'_> {
    fn comparison(&mut self, op: CompareOp, left: &Expr, right: &Expr) -> Result<Comparison> {
        let left = (left, self.value(left)?);
        let right = (right, self.value(right)?);
        self.comparison_of(op, left, right)
    }

    /// Chooses the affinity and the collation for two values that are already in registers.
    fn comparison_of(
        &self,
        op: CompareOp,
        (left, left_reg): (&Expr, Reg),
        (right, right_reg): (&Expr, Reg),
    ) -> Result<Comparison> {
        let (affinity, collation) = self.comparison_rules(left, right)?;
        Ok(Comparison {
            op,
            left: left_reg,
            right: right_reg,
            affinity,
            collation,
        })
    }

    /// Chooses the affinity and the collation for a comparison.
    pub(super) fn comparison_rules(
        &self,
        left: &Expr,
        right: &Expr,
    ) -> Result<(Affinity, Collation)> {
        let affinity = match (self.affinity(left)?, self.affinity(right)?) {
            (Some(left), Some(right)) if left.is_numeric() || right.is_numeric() => {
                Affinity::Numeric
            }
            (Some(_), Some(_)) | (None, None) => Affinity::Blob,
            (Some(affinity), None) | (None, Some(affinity)) => affinity,
        };
        // `COLLATE` in the query is stronger than the collation of a column.
        let collation = if !has_collate(left) && has_collate(right) {
            self.collation(right)?
        } else {
            match self.collation(left)? {
                None => self.collation(right)?,
                found => found,
            }
        };
        Ok((affinity, collation.unwrap_or(Collation::Binary)))
    }

    /// Returns the affinity of an expression. Only columns and casts have one.
    fn affinity(&self, expr: &Expr) -> Result<Option<Affinity>> {
        Ok(match expr {
            Expr::Column { table, name } => {
                let TableColumn { table, column } = self.resolve(table.as_deref(), name)?;
                Some(self.scopes[table].table.affinity_of(column))
            }
            Expr::Cast { type_name, .. } => Some(Affinity::of_type(type_name)),
            Expr::Collate { value, .. } => self.affinity(value)?,
            _ => None,
        })
    }

    /// Returns the rule for comparing this value as a text, if it has one.
    pub(super) fn collation(&self, expr: &Expr) -> Result<Option<Collation>> {
        match expr {
            Expr::Collate { collation, .. } => Collation::from_name(collation).map(Some),
            Expr::Column { table, name } => {
                let TableColumn { table, column } = self.resolve(table.as_deref(), name)?;
                Ok(match column {
                    ColumnRef::Stored(column) => {
                        Some(self.scopes[table].table.columns[column].collation)
                    }
                    ColumnRef::Rowid => None,
                })
            }
            Expr::Cast { value, .. }
            | Expr::Unary {
                op: UnaryOp::Plus,
                operand: value,
            } => self.collation(value),
            // `COLLATE` also counts if it is somewhere inside.
            _ => match children(expr).into_iter().find(|child| has_collate(child)) {
                Some(child) => self.collation(child),
                None => Ok(None),
            },
        }
    }

    /// Adds all columns that an expression reads. Unknown names are an error later.
    pub(super) fn used_columns(&self, expr: &Expr, used: &mut Vec<TableColumn>) {
        if let Expr::Column { table, name } = expr {
            let column = self.resolve(table.as_deref(), name).ok();
            used.extend(column.filter(|column| !used.contains(column)));
        }
        for child in children(expr) {
            self.used_columns(child, used);
        }
    }

    /// Finds the column with this name.
    pub(super) fn resolve(&self, table_name: Option<&str>, name: &str) -> Result<TableColumn> {
        let is_right_table = |scope: &Scope<'_>| {
            table_name.is_none_or(|table| table.eq_ignore_ascii_case(scope.name))
        };
        let find = |find_in: fn(&Table, &str) -> Option<ColumnRef>| {
            let scopes = self.scopes.iter().enumerate();
            let mut found = scopes
                .filter(|(_, scope)| is_right_table(scope))
                .filter_map(|(table, scope)| {
                    let column = find_in(scope.table, name)?;
                    Some(TableColumn { table, column })
                });
            (found.next(), found.next())
        };
        let full_name = || match table_name {
            Some(table) => format!("{table}.{name}"),
            None => name.to_owned(),
        };
        // A column of any table hides the rowids of all tables.
        for find_in in [Table::named_column, Table::resolve] {
            match find(find_in) {
                (None, _) => {}
                (Some(column), None) => return Ok(column),
                (Some(_), Some(_)) => {
                    let message = format!("ambiguous column name: {}", full_name());
                    return Err(Error::Invalid(message));
                }
            }
        }
        Err(Error::NoSuchColumn(full_name()))
    }
}

pub(super) fn wrong_arg_count(name: &str) -> Error {
    Error::Invalid(format!("wrong number of arguments to function {name}()"))
}

/// Returns the truth value in `x IS TRUE`, which is not a normal comparison: 5 is not equal to
/// 1, but `5 IS TRUE`.
pub(super) fn truth_operand(op: CompareOp, right: &Expr) -> Option<bool> {
    match right {
        Expr::Boolean(truth) if matches!(op, CompareOp::Is | CompareOp::IsNot) => Some(*truth),
        Expr::Collate { value, .. } => truth_operand(op, value),
        _ => None,
    }
}

pub(super) fn has_column(expr: &Expr) -> bool {
    matches!(expr, Expr::Column { .. }) || children(expr).into_iter().any(has_column)
}

/// Returns true if the calculation of the value can end with an error.
///
/// Most functions never fail. A blob can fail as soon as something uses it as a text, and every
/// column can have a blob.
pub(super) fn can_fail(expr: &Expr) -> bool {
    const SAFE: [&str; 7] = [
        "length", "lower", "ltrim", "rtrim", "trim", "typeof", "upper",
    ];
    let is_unsafe = match expr {
        Expr::Call { name, .. } => {
            !SAFE.iter().any(|safe| safe.eq_ignore_ascii_case(name)) || has_column(expr)
        }
        Expr::Binary {
            op: BinaryOp::Concat,
            ..
        }
        | Expr::Cast { .. } => has_column(expr),
        Expr::Like { .. } => true,
        _ => false,
    };
    is_unsafe
        || children(expr)
            .into_iter()
            .any(|child| matches!(child, Expr::Literal(Value::Blob(_))) || can_fail(child))
}

/// Returns true if `COLLATE` is anywhere in the expression.
fn has_collate(expr: &Expr) -> bool {
    matches!(expr, Expr::Collate { .. }) || children(expr).into_iter().any(has_collate)
}

/// Returns the expressions directly inside another one, so that they can change.
pub(super) fn children_mut(expr: &mut Expr) -> Vec<&mut Expr> {
    match expr {
        Expr::Literal(_) | Expr::Boolean(_) | Expr::Column { .. } => Vec::new(),
        Expr::Unary { operand: value, .. }
        | Expr::Cast { value, .. }
        | Expr::Collate { value, .. } => vec![value],
        Expr::Binary { left, right, .. } => vec![left, right],
        Expr::Like {
            value,
            pattern,
            escape,
            ..
        } => {
            let mut children: Vec<&mut Expr> = vec![pattern, value];
            children.extend(escape.as_deref_mut());
            children
        }
        Expr::Between { value, low, high } => vec![value, low, high],
        Expr::In { value, list } => [&mut **value].into_iter().chain(list).collect(),
        Expr::Case {
            operand,
            branches,
            otherwise,
        } => {
            let branches = branches.iter_mut().flat_map(|(when, then)| [when, then]);
            let operand = operand.as_deref_mut().into_iter();
            operand
                .chain(branches)
                .chain(otherwise.as_deref_mut())
                .collect()
        }
        Expr::Call { args, .. } => match args {
            Arguments::Star => Vec::new(),
            Arguments::List { values, .. } => values.iter_mut().collect(),
        },
    }
}

/// Returns the expressions directly inside another one.
pub(super) fn children(expr: &Expr) -> Vec<&Expr> {
    match expr {
        Expr::Literal(_) | Expr::Boolean(_) | Expr::Column { .. } => Vec::new(),
        Expr::Unary { operand, .. } => vec![operand],
        Expr::Binary { left, right, .. } => vec![left, right],
        Expr::Like {
            value,
            pattern,
            escape,
            ..
        } => {
            // For SQLite, this is the call `like(pattern, value, escape)`.
            let mut children: Vec<&Expr> = vec![pattern, value];
            children.extend(escape.as_deref());
            children
        }
        Expr::Between { value, low, high } => vec![value, low, high],
        Expr::In { value, list } => [&**value].into_iter().chain(list).collect(),
        Expr::Case {
            operand,
            branches,
            otherwise,
        } => {
            let branches = branches.iter().flat_map(|(when, then)| [when, then]);
            let operand = operand.as_deref().into_iter();
            operand
                .chain(branches)
                .chain(otherwise.as_deref())
                .collect()
        }
        Expr::Cast { value, .. } | Expr::Collate { value, .. } => vec![value],
        Expr::Call { args, .. } => match args {
            Arguments::Star => Vec::new(),
            Arguments::List { values, .. } => values.iter().collect(),
        },
    }
}
