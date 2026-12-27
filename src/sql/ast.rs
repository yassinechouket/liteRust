//! The syntax tree, which holds the meaning of a statement without its spelling.
//!
//! Different texts can give the same tree. For example, `a NOT LIKE b` becomes
//! `NOT (a LIKE b)`, and `a ISNULL` becomes `a IS NULL`. The later layers then have fewer
//! cases. Print a tree to see it as SQL with all parentheses.

use crate::Value;

/// One complete command.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// Reads rows.
    Select(Box<Select>),
    /// Adds rows.
    Insert(Insert),
    /// Changes rows.
    Update(Update),
    /// Deletes rows.
    Delete(Delete),
    /// Creates a table.
    CreateTable(CreateTable),
    /// Creates an index.
    CreateIndex(CreateIndex),
    /// Deletes a table with its rows.
    DropTable {
        /// The name of the table.
        name: String,
        /// `IF EXISTS`: a missing table is not an error.
        if_exists: bool,
    },
    /// Deletes an index.
    DropIndex {
        /// The name of the index.
        name: String,
        /// `IF EXISTS`: a missing index is not an error.
        if_exists: bool,
    },
    /// `ANALYZE`: counts the rows and the different keys of every index, for the planner.
    Analyze,
    /// Starts a transaction.
    Begin(TransactionMode),
    /// Saves the changes of a transaction. `END` means the same.
    Commit,
    /// Forgets the changes of a transaction.
    Rollback,
    /// Shows how a statement would run.
    Explain {
        /// What to show.
        mode: ExplainMode,
        /// The statement, which does not run.
        statement: Box<Statement>,
    },
}

impl Statement {
    /// Returns true if the statement only reads and gives rows.
    pub fn is_query(&self) -> bool {
        matches!(self, Self::Select(_) | Self::Explain { .. })
    }

    /// Returns true if the statement changes the rows of one table, and not the schema.
    pub(crate) fn changes_rows(&self) -> bool {
        matches!(self, Self::Insert(_) | Self::Update(_) | Self::Delete(_))
    }
}

/// What `EXPLAIN` shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExplainMode {
    /// The bytecode.
    Bytecode,
    /// `EXPLAIN QUERY PLAN`: the tables and indexes that a query uses.
    QueryPlan,
}

/// When a transaction takes its locks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionMode {
    /// At the first read or write. This is the default.
    Deferred,
    /// It becomes the only writer at once.
    Immediate,
    /// It also stops new readers, except with a write-ahead log.
    Exclusive,
    /// It can run next to other writers. Only Turso and a branch of SQLite have this.
    Concurrent,
}

/// `SELECT columns FROM tables WHERE ...`
#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    /// `DISTINCT`: equal rows appear only once.
    pub distinct: bool,
    /// What each row of the result has.
    pub columns: Vec<ResultColumn>,
    /// The tables. Without a table, the result has one row.
    pub from: Vec<FromTable>,
    /// `WHERE`: the condition for each row.
    pub filter: Option<Expr>,
    /// `GROUP BY`
    pub group_by: Vec<Expr>,
    /// `HAVING`: the condition for each group.
    pub having: Option<Expr>,
    /// `ORDER BY`
    pub order_by: Vec<OrderBy>,
    /// `LIMIT`: the largest number of rows.
    pub limit: Option<Expr>,
    /// `OFFSET`: how many rows to skip. It exists only together with a limit.
    pub offset: Option<Expr>,
}

/// One entry between `SELECT` and `FROM`.
#[derive(Debug, Clone, PartialEq)]
pub enum ResultColumn {
    /// `*`
    AllColumns,
    /// `table.*`
    TableColumns(String),
    /// An expression, with its name in the result.
    Expr {
        /// The value.
        expr: Expr,
        /// The name after `AS`.
        alias: Option<String>,
    },
}

/// One table after `FROM`.
#[derive(Debug, Clone, PartialEq)]
pub struct FromTable {
    /// The name in the database.
    pub name: String,
    /// The name in this query.
    pub alias: Option<String>,
    /// `CROSS JOIN`: the loops over the tables before this one stay outside of its own loop.
    ///
    /// The result is the same as for `JOIN`. SQLite uses the word to let people fix the order.
    pub is_cross: bool,
    /// The condition that joins the table with those before it.
    pub on: Option<Expr>,
}

/// One entry of `ORDER BY`.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderBy {
    /// The value that decides the order.
    pub expr: Expr,
    /// `DESC`: the largest value comes first.
    pub descending: bool,
    /// `NULLS FIRST` is true, and `NULLS LAST` is false. By default, NULL is the smallest value.
    pub nulls_first: Option<bool>,
}

/// `INSERT INTO table(columns) VALUES ...`
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    /// What to do if a row breaks a rule.
    pub on_conflict: Option<OnConflict>,
    /// The name of the table.
    pub table: String,
    /// The columns that get a value. If there are none, all of them do.
    pub columns: Vec<String>,
    /// The new rows.
    pub source: InsertSource,
}

/// Where the rows of an `INSERT` come from.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (...), (...)`
    Values(Vec<Vec<Expr>>),
    /// The result of a query.
    Select(Box<Select>),
    /// `DEFAULT VALUES`: one row.
    DefaultValues,
}

/// What to do if a row breaks a rule, such as `UNIQUE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConflict {
    /// Undo the statement. This is the default.
    Abort,
    /// Stop, but keep the rows that are already changed.
    Fail,
    /// Skip the row.
    Ignore,
    /// Delete the older row.
    Replace,
    /// Undo the whole transaction.
    Rollback,
}

/// `UPDATE table SET column = value WHERE ...`
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    /// What to do if a row breaks a rule.
    pub on_conflict: Option<OnConflict>,
    /// The name of the table.
    pub table: String,
    /// The columns with their new values.
    pub changes: Vec<(String, Expr)>,
    /// The condition for each row.
    pub filter: Option<Expr>,
}

/// `DELETE FROM table WHERE ...`
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    /// The name of the table.
    pub table: String,
    /// The condition for each row.
    pub filter: Option<Expr>,
}

/// `CREATE TABLE name(columns, constraints)`
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTable {
    /// `IF NOT EXISTS`: an existing table is not an error.
    pub if_not_exists: bool,
    /// The name of the table.
    pub name: String,
    /// The columns. There is at least one.
    pub columns: Vec<ColumnDef>,
    /// The rules for more than one column.
    pub constraints: Vec<TableConstraint>,
    /// `WITHOUT ROWID`: the table is stored as an index.
    pub without_rowid: bool,
    /// `STRICT`: values must have the type of their column.
    pub strict: bool,
    /// The statement as it was written, without `IF NOT EXISTS`.
    ///
    /// The database stores this text, and reads the columns from it later. It is a text in
    /// the tree, so two trees with the same meaning can differ here.
    pub text: String,
}

/// One column of a new table.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// The name of the column.
    pub name: String,
    /// The type, as it was written, such as `VARCHAR(20)`. SQLite accepts any words.
    pub type_name: Option<String>,
    /// The rules for this column.
    pub constraints: Vec<ColumnConstraint>,
}

/// A rule for one column.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnConstraint {
    /// `PRIMARY KEY`
    PrimaryKey {
        /// `DESC`. It also stops an `INTEGER` column from being the rowid.
        descending: bool,
        /// `AUTOINCREMENT`: never use a rowid again.
        autoincrement: bool,
    },
    /// `NOT NULL`
    NotNull,
    /// `UNIQUE`
    Unique,
    /// `CHECK (condition)`
    Check(Expr),
    /// `DEFAULT value`
    Default(Expr),
    /// `COLLATE name`: how to compare texts.
    Collate(String),
}

/// A rule for a whole table.
#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    /// `PRIMARY KEY (columns)`
    PrimaryKey {
        /// The columns, in the order of the key.
        columns: Vec<IndexedColumn>,
        /// `AUTOINCREMENT`: never use a rowid again.
        autoincrement: bool,
    },
    /// `UNIQUE (columns)`
    Unique(Vec<IndexedColumn>),
    /// `CHECK (condition)`
    Check(Expr),
}

/// `CREATE INDEX name ON table(columns)`
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    /// `UNIQUE`: two rows cannot have the same values.
    pub unique: bool,
    /// `IF NOT EXISTS`: an existing index is not an error.
    pub if_not_exists: bool,
    /// The name of the index.
    pub name: String,
    /// The table that it belongs to.
    pub table: String,
    /// The columns, in the order of the key.
    pub columns: Vec<IndexedColumn>,
    /// The statement as it was written, without `IF NOT EXISTS`, as for [`CreateTable`].
    pub text: String,
}

/// One column of an index or a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedColumn {
    /// The name of the column.
    pub name: String,
    /// `COLLATE name`: how to compare texts.
    pub collation: Option<String>,
    /// `DESC`: the largest value comes first.
    pub descending: bool,
}

/// Something that has a value.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// A fixed value.
    Literal(Value),
    /// `TRUE` or `FALSE`. These are 1 and 0, except that `5 IS TRUE` is also true.
    ///
    /// A table can have a column with this name, and SQLite then uses the column. The parser
    /// does not know the tables, so it always chooses the value.
    Boolean(bool),
    /// `column` or `table.column`
    Column {
        /// The table or its alias.
        table: Option<String>,
        /// The name of the column.
        name: String,
    },
    /// An operator with one operand.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The value after it.
        operand: Box<Expr>,
    },
    /// An operator between two operands.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// The value before it.
        left: Box<Expr>,
        /// The value after it.
        right: Box<Expr>,
    },
    /// `value LIKE pattern ESCAPE escape`
    Like {
        /// How to compare.
        op: LikeOp,
        /// The text to look at.
        value: Box<Expr>,
        /// The pattern.
        pattern: Box<Expr>,
        /// The character that turns off the meaning of the next one.
        escape: Option<Box<Expr>>,
    },
    /// `value BETWEEN low AND high`
    Between {
        /// The value to test.
        value: Box<Expr>,
        /// The smallest allowed value.
        low: Box<Expr>,
        /// The largest allowed value.
        high: Box<Expr>,
    },
    /// `value IN (list)`
    In {
        /// The value to find.
        value: Box<Expr>,
        /// Where to look for it. SQLite accepts an empty list.
        list: Vec<Expr>,
    },
    /// `CASE operand WHEN ... THEN ... ELSE ... END`
    Case {
        /// The value to compare with each `WHEN`. Without it, each `WHEN` is a condition.
        operand: Option<Box<Expr>>,
        /// The pairs of `WHEN` and `THEN`. There is at least one.
        branches: Vec<(Expr, Expr)>,
        /// The value after `ELSE`. Without it, the result is NULL.
        otherwise: Option<Box<Expr>>,
    },
    /// `CAST(value AS type)`
    Cast {
        /// The value to convert.
        value: Box<Expr>,
        /// The type, as it was written.
        type_name: String,
    },
    /// `value COLLATE name`: how to compare this text.
    Collate {
        /// The text.
        value: Box<Expr>,
        /// The name of the rule, such as `NOCASE`.
        collation: String,
    },
    /// `name(arguments)`
    Call {
        /// The name of the function.
        name: String,
        /// The arguments.
        args: Arguments,
    },
}

/// The arguments of a function.
#[derive(Debug, Clone, PartialEq)]
pub enum Arguments {
    /// `count(*)`
    Star,
    /// A list, which can be empty.
    List {
        /// `count(DISTINCT x)`: equal values count only once.
        distinct: bool,
        /// The values.
        values: Vec<Expr>,
    },
}

/// An operator with one operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-x`
    Negate,
    /// `+x`, which does nothing to the value.
    Plus,
    /// `~x`, which changes every bit.
    BitNot,
    /// `NOT x`
    Not,
}

/// An operator between two operands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    /// `OR`
    Or,
    /// `AND`
    And,
    /// `=` or `==`
    Equal,
    /// `<>` or `!=`
    NotEqual,
    /// `IS`, which is like `=`, but `NULL IS NULL` is true.
    Is,
    /// `IS NOT`
    IsNot,
    /// `<`
    Less,
    /// `<=`
    LessOrEqual,
    /// `>`
    Greater,
    /// `>=`
    GreaterOrEqual,
    /// `&`
    BitAnd,
    /// `|`
    BitOr,
    /// `<<`
    ShiftLeft,
    /// `>>`
    ShiftRight,
    /// `+`
    Add,
    /// `-`
    Subtract,
    /// `*`
    Multiply,
    /// `/`
    Divide,
    /// `%`
    Remainder,
    /// `||`, which joins two texts.
    Concat,
}

/// How to compare a text with a pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LikeOp {
    /// `%` and `_` are special, and upper and lower case are the same.
    Like,
    /// `*`, `?`, and `[...]` are special.
    Glob,
}
